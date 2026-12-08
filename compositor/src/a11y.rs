//! The keyboard side of screen reading: `org.freedesktop.a11y.KeyboardMonitor`.
//!
//! On Wayland a screen reader cannot see the keyboard by itself, so it asks
//! the compositor, as Orca does with GNOME's Mutter and KDE's KWin. The
//! interface (Mutter's `data/dbus-interfaces/org.freedesktop.a11y.xml`)
//! lives on the session bus as `org.freedesktop.a11y.Manager` at
//! `/org/freedesktop/a11y/Manager`:
//!
//! * `WatchKeyboard`: send the screen reader a copy of every key (to echo
//!   what is typed); the keys still reach the apps.
//! * `GrabKeyboard`: send it every key and keep them from the apps (Orca's
//!   "learn mode").
//! * `SetKeyGrabs(modifiers, keystrokes)`: the screen reader's own keys.
//!   Its modifiers (Insert, Caps Lock), and anything typed while one is
//!   held, go only to it; so do the listed keystrokes. Tapping a modifier
//!   twice quickly sends the second tap to the apps as usual (so Caps Lock
//!   still toggles).
//!
//! Every key the screen reader gets arrives as a `KeyEvent` signal sent to
//! it alone. Like Mutter, only Orca may ask: the caller must own
//! `org.gnome.Orca.KeyboardMonitor`. Anyone else could otherwise log every
//! key typed, passwords included.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use futures_util::StreamExt;
use smithay::reexports::calloop::{
    LoopHandle,
    channel::{self, Event},
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use zbus::{
    Connection, fdo,
    message::Header,
    names::{BusName, UniqueName},
    object_server::SignalEmitter,
};

use crate::state::State;

const NAME: &str = "org.freedesktop.a11y.Manager";
const PATH: &str = "/org/freedesktop/a11y/Manager";
/// The name Orca owns while it monitors the keyboard: the only caller allowed.
const ORCA: &str = "org.gnome.Orca.KeyboardMonitor";

/// A key, as the screen reader is told about it.
#[derive(Debug, Clone, Copy)]
pub struct KeyEvent {
    pub released: bool,
    /// XKB modifier mask (depressed, latched and locked).
    pub state: u32,
    pub keysym: u32,
    /// The character the key types, or 0.
    pub unichar: u32,
    /// The XKB keycode.
    pub keycode: u16,
}

#[derive(Debug, Default)]
struct Client {
    watch_all: bool,
    grab_all: bool,
    /// Keysyms of its modifiers (Insert, Caps Lock).
    modifiers: Vec<u32>,
    /// (keysym, modifier mask) of its other keystrokes.
    keystrokes: Vec<(u32, u32)>,
}

/// The screen readers watching or grabbing keys, kept on the main thread.
#[derive(Default)]
pub struct KeyboardMonitor {
    /// By unique bus name.
    clients: HashMap<String, Client>,
    /// Keys whose press went to a screen reader (keycode → keysym): their
    /// release goes there too, and a held modifier grabs the keys typed
    /// with it.
    grabbed: HashMap<u32, u32>,
    /// Second taps of a modifier, let through to the apps with their release.
    passed: HashSet<u32>,
    /// A modifier tapped on its own, and when it was let go.
    last_tap: Option<(u32, Instant)>,
    /// Whether another key was typed while a grabbed modifier was held.
    combined: bool,
    /// Where `KeyEvent` signals go out.
    events: Option<mpsc::UnboundedSender<(String, KeyEvent)>>,
}

impl KeyboardMonitor {
    fn all_modifiers(&self) -> impl Iterator<Item = u32> + '_ {
        self.clients.values().flat_map(|c| c.modifiers.iter().copied())
    }

    fn grabs(&self, client: &Client, keysym: u32, state: u32) -> bool {
        client.grab_all
            || client.modifiers.iter().any(|&m| m == keysym || self.grabbed.values().any(|&held| held == m))
            || client.keystrokes.contains(&(keysym, state))
    }

    /// A key went down or up: tell the screen readers that want it, and
    /// return whether it is theirs alone (the apps must not see it).
    pub fn key(&mut self, event: KeyEvent, repeat_delay: Duration) -> bool {
        if self.clients.is_empty() {
            return false;
        }
        if let Some(events) = &self.events {
            for (name, client) in &self.clients {
                if client.watch_all || self.grabs(client, event.keysym, event.state) {
                    let _ = events.send((name.clone(), event));
                }
            }
        }

        let keycode = u32::from(event.keycode);
        let is_modifier = self.all_modifiers().any(|m| m == event.keysym);
        if event.released {
            if self.passed.remove(&keycode) {
                return false;
            }
            let Some(keysym) = self.grabbed.remove(&keycode) else {
                return false;
            };
            if is_modifier || self.all_modifiers().any(|m| m == keysym) {
                // Tapped on its own: a second tap soon goes to the apps.
                self.last_tap = (!self.combined).then(|| (keysym, Instant::now()));
                self.combined = false;
            }
            return true;
        }

        if is_modifier
            && self
                .last_tap
                .take()
                .is_some_and(|(keysym, at)| keysym == event.keysym && at.elapsed() < repeat_delay)
        {
            self.passed.insert(keycode);
            return false;
        }
        if !is_modifier {
            self.last_tap = None;
            if self.grabbed.values().any(|held| self.all_modifiers().any(|m| m == *held)) {
                self.combined = true;
            }
        }
        let grabbed = self.grabbed.contains_key(&keycode)
            || self.clients.values().any(|client| self.grabs(client, event.keysym, event.state));
        if grabbed {
            self.grabbed.insert(keycode, event.keysym);
        }
        grabbed
    }

    fn client(&mut self, name: String) -> &mut Client {
        self.clients.entry(name).or_default()
    }

    fn forget(&mut self, name: &str) {
        if self.clients.remove(name).is_some() {
            info!(name, "Screen reader stopped monitoring the keyboard");
            if self.clients.is_empty() {
                self.grabbed.clear();
                self.passed.clear();
                self.last_tap = None;
            }
        }
    }
}

enum Request {
    Watch(String, bool),
    Grab(String, bool),
    SetKeyGrabs(String, Vec<u32>, Vec<(u32, u32)>),
    /// The client left the bus.
    Gone(String),
}

pub fn serve(loop_handle: &LoopHandle<'static, State>) {
    let (sender, receiver) = channel::channel::<Request>();
    let (events, mut outgoing) = mpsc::unbounded_channel::<(String, KeyEvent)>();
    let inserted = loop_handle.insert_source(receiver, |event, _, state| {
        let monitor = &mut state.candle.a11y_keyboard;
        match event {
            Event::Msg(Request::Watch(name, on)) => {
                info!(name, on, "Screen reader watches the keyboard");
                monitor.client(name).watch_all = on;
            }
            Event::Msg(Request::Grab(name, on)) => {
                info!(name, on, "Screen reader grabs the keyboard");
                monitor.client(name).grab_all = on;
            }
            Event::Msg(Request::SetKeyGrabs(name, modifiers, keystrokes)) => {
                debug!(name, ?modifiers, keystrokes = keystrokes.len(), "Screen reader keys");
                let client = monitor.client(name);
                client.modifiers = modifiers;
                client.keystrokes = keystrokes;
            }
            Event::Msg(Request::Gone(name)) => monitor.forget(&name),
            Event::Closed => {}
        }
    });
    if let Err(err) = inserted {
        warn!("Cannot serve {NAME}: {err}");
        return;
    }

    let spawned = std::thread::Builder::new().name("a11y".into()).spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(err) => {
                warn!("Cannot serve {NAME}: {err}");
                return;
            }
        };
        let served: zbus::Result<()> = runtime.block_on(async {
            let connection = zbus::connection::Builder::session()?
                .name(NAME)?
                .serve_at(PATH, Monitor { sender: sender.clone() })?
                .build()
                .await?;

            // Forget clients that leave the bus (Orca quit or crashed).
            let dbus = fdo::DBusProxy::new(&connection).await?;
            let mut owners = dbus.receive_name_owner_changed().await?;
            let gone = sender.clone();
            tokio::spawn(async move {
                while let Some(change) = owners.next().await {
                    if let Ok(args) = change.args()
                        && args.new_owner().is_none()
                        && args.name().starts_with(':')
                    {
                        let _ = gone.send(Request::Gone(args.name().to_string()));
                    }
                }
            });

            // Keys go out to each screen reader alone.
            while let Some((destination, key)) = outgoing.recv().await {
                let Ok(destination) = UniqueName::try_from(destination) else { continue };
                let emitter =
                    SignalEmitter::new(&connection, PATH)?.set_destination(BusName::Unique(destination));
                let sent = Monitor::key_event(
                    &emitter,
                    key.released,
                    key.state,
                    key.keysym,
                    key.unichar,
                    key.keycode,
                );
                if let Err(err) = sent.await {
                    debug!("Cannot send a KeyEvent: {err}");
                }
            }
            Ok(())
        });
        if let Err(err) = served {
            // Another Candle (nested, for testing) has the name, or no bus.
            debug!("Not serving {NAME}: {err}");
        }
    });
    match spawned {
        Ok(_) => {
            loop_handle.insert_idle(move |state| state.candle.a11y_keyboard.events = Some(events));
        }
        Err(err) => warn!("Cannot serve {NAME}: {err}"),
    }
}

struct Monitor {
    sender: channel::Sender<Request>,
}

impl Monitor {
    /// The caller's unique name, if it is Orca.
    async fn allowed(header: &Header<'_>, connection: &Connection) -> fdo::Result<String> {
        let caller = header.sender().ok_or_else(|| fdo::Error::AccessDenied("no sender".into()))?;
        let orca = fdo::DBusProxy::new(connection)
            .await?
            .get_name_owner(BusName::try_from(ORCA).map_err(|e| fdo::Error::Failed(e.to_string()))?)
            .await
            .ok();
        if orca.as_ref().map(|o| o.as_str()) != Some(caller.as_str()) {
            return Err(fdo::Error::AccessDenied(format!(
                "only the screen reader ({ORCA}) may monitor the keyboard"
            )));
        }
        Ok(caller.to_string())
    }

    fn send(&self, request: Request) -> fdo::Result<()> {
        self.sender.send(request).map_err(|_| fdo::Error::Failed("compositor gone".into()))
    }
}

#[zbus::interface(name = "org.freedesktop.a11y.KeyboardMonitor")]
impl Monitor {
    async fn grab_keyboard(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> fdo::Result<()> {
        let name = Self::allowed(&header, connection).await?;
        self.send(Request::Grab(name, true))
    }

    async fn ungrab_keyboard(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> fdo::Result<()> {
        let name = Self::allowed(&header, connection).await?;
        self.send(Request::Grab(name, false))
    }

    async fn watch_keyboard(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> fdo::Result<()> {
        let name = Self::allowed(&header, connection).await?;
        self.send(Request::Watch(name, true))
    }

    async fn unwatch_keyboard(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> fdo::Result<()> {
        let name = Self::allowed(&header, connection).await?;
        self.send(Request::Watch(name, false))
    }

    async fn set_key_grabs(
        &self,
        modifiers: Vec<u32>,
        keystrokes: Vec<(u32, u32)>,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> fdo::Result<()> {
        let name = Self::allowed(&header, connection).await?;
        self.send(Request::SetKeyGrabs(name, modifiers, keystrokes))
    }

    #[zbus(signal)]
    async fn key_event(
        emitter: &SignalEmitter<'_>,
        released: bool,
        state: u32,
        keysym: u32,
        unichar: u32,
        keycode: u16,
    ) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    const INSERT: u32 = 0xff63;
    const H: u32 = 0x68;
    const A: u32 = 0x61;
    const DELAY: Duration = Duration::from_millis(500);

    fn key(keysym: u32, keycode: u16, released: bool) -> KeyEvent {
        KeyEvent { released, state: 0, keysym, unichar: 0, keycode }
    }

    fn orca() -> KeyboardMonitor {
        let mut monitor = KeyboardMonitor::default();
        let client = monitor.client(":1.5".into());
        client.modifiers = vec![INSERT];
        client.keystrokes = vec![(A, 4)];
        monitor
    }

    #[test]
    fn nothing_is_taken_without_a_screen_reader() {
        let mut monitor = KeyboardMonitor::default();
        assert!(!monitor.key(key(INSERT, 118, false), DELAY));
    }

    #[test]
    fn modifier_and_what_is_typed_with_it_go_to_the_screen_reader() {
        let mut monitor = orca();
        assert!(monitor.key(key(INSERT, 118, false), DELAY));
        assert!(monitor.key(key(H, 43, false), DELAY));
        assert!(monitor.key(key(H, 43, true), DELAY));
        assert!(monitor.key(key(INSERT, 118, true), DELAY));
        // Not held any more: h is the app's.
        assert!(!monitor.key(key(H, 43, false), DELAY));
        assert!(!monitor.key(key(H, 43, true), DELAY));
    }

    #[test]
    fn a_quick_second_tap_goes_to_the_apps() {
        let mut monitor = orca();
        assert!(monitor.key(key(INSERT, 118, false), DELAY));
        assert!(monitor.key(key(INSERT, 118, true), DELAY));
        assert!(!monitor.key(key(INSERT, 118, false), DELAY));
        assert!(!monitor.key(key(INSERT, 118, true), DELAY));
        // And the next one is the screen reader's again.
        assert!(monitor.key(key(INSERT, 118, false), DELAY));
    }

    #[test]
    fn keystrokes_match_their_modifiers() {
        let mut monitor = orca();
        let ctrl_a = KeyEvent { state: 4, ..key(A, 38, false) };
        assert!(monitor.key(ctrl_a, DELAY));
        assert!(monitor.key(KeyEvent { released: true, ..ctrl_a }, DELAY));
        assert!(!monitor.key(key(A, 38, false), DELAY));
    }

    #[test]
    fn a_grab_takes_everything_until_released() {
        let mut monitor = orca();
        monitor.client(":1.5".into()).grab_all = true;
        assert!(monitor.key(key(A, 38, false), DELAY));
        assert!(monitor.key(key(A, 38, true), DELAY));
        monitor.client(":1.5".into()).grab_all = false;
        assert!(!monitor.key(key(A, 38, false), DELAY));
    }

    #[test]
    fn a_departed_screen_reader_takes_nothing() {
        let mut monitor = orca();
        monitor.forget(":1.5");
        assert!(!monitor.key(key(INSERT, 118, false), DELAY));
    }
}
