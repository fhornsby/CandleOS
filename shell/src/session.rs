//! Session duties XFCE splits over xfce4-session and xfce4-power-manager:
//! XDG autostart, locking on idle and before sleep, suspending on idle.
//!
//! - Idle times come from the compositor through `ext-idle-notify-v1`, which
//!   honours idle inhibitors (video players, presentations).
//! - logind's `Lock` signal (`loginctl lock-session`) and `PrepareForSleep`
//!   start the locker; a delay inhibitor holds suspend until it is up.
//! - The locker is `lindos-shell lock`, a separate process (see `lock.rs`).

use std::{
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use freedesktop_desktop_entry::DesktopEntry;
use iced::{
    Subscription,
    futures::{SinkExt, StreamExt, channel::mpsc},
};
use tracing::{debug, info, warn};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry, wl_seat::WlSeat},
};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1::{self, ExtIdleNotificationV1},
    ext_idle_notifier_v1::ExtIdleNotifierV1,
};
use zbus::zvariant::{OwnedFd, OwnedObjectPath};

#[derive(Debug, Clone, Copy)]
pub enum Event {
    /// The screen is being locked (idle, `loginctl lock-session`, sleep).
    Locking,
    /// Idle long enough to suspend.
    Suspend,
}

// ---------------------------------------------------------------- locking

static LOCKER_RUNNING: AtomicBool = AtomicBool::new(false);
static LOCKER_SPAWN: Mutex<()> = Mutex::new(());

/// Start the locker unless it is already running.
pub fn lock() {
    let _guard = LOCKER_SPAWN.lock().unwrap_or_else(|e| e.into_inner());
    if LOCKER_RUNNING.load(Ordering::Acquire) {
        return;
    }
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("lindos-shell"));
    let mut command = Command::new(exe);
    command.arg("lock").stdin(Stdio::null());
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    match command.spawn() {
        Ok(mut child) => {
            info!("Locking the screen");
            LOCKER_RUNNING.store(true, Ordering::Release);
            let _ = std::thread::Builder::new().name("locker".into()).spawn(move || {
                let status = child.wait();
                LOCKER_RUNNING.store(false, Ordering::Release);
                debug!(?status, "Locker exited");
            });
        }
        Err(err) => warn!("Cannot start the locker: {err}"),
    }
}

// ---------------------------------------------------------------- idle

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IdleConfig {
    /// Minutes; 0 disables.
    pub lock_after: u32,
    pub suspend_after: u32,
}

#[derive(Debug, Clone, Copy)]
enum IdleKind {
    Lock,
    Suspend,
}

struct IdleState {
    tx: mpsc::UnboundedSender<Event>,
}

/// Idle notifications from the compositor.
pub fn idle(config: IdleConfig) -> Subscription<Event> {
    Subscription::run_with(config, |config| {
        let config = *config;
        iced::stream::channel(4, async move |mut output: mpsc::Sender<Event>| {
            let (tx, mut rx) = mpsc::unbounded();
            let spawned = std::thread::Builder::new().name("idle".into()).spawn(move || {
                if let Err(err) = run_idle(config, tx) {
                    warn!("Idle handling unavailable: {err}");
                }
            });
            if spawned.is_err() {
                return;
            }
            while let Some(event) = rx.next().await {
                if output.send(event).await.is_err() {
                    break;
                }
            }
        })
    })
}

fn run_idle(config: IdleConfig, tx: mpsc::UnboundedSender<Event>) -> anyhow::Result<()> {
    if config.lock_after == 0 && config.suspend_after == 0 {
        return Ok(());
    }
    let connection = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<IdleState>(&connection)?;
    let qh = queue.handle();
    let notifier: ExtIdleNotifierV1 = globals.bind(&qh, 1..=1, ())?;
    let seat: WlSeat = globals.bind(&qh, 1..=1, ())?;
    let minutes = |m: u32| m.saturating_mul(60_000);
    if config.lock_after > 0 {
        notifier.get_idle_notification(minutes(config.lock_after), &seat, &qh, IdleKind::Lock);
    }
    if config.suspend_after > 0 {
        notifier.get_idle_notification(minutes(config.suspend_after), &seat, &qh, IdleKind::Suspend);
    }
    let mut state = IdleState { tx };
    loop {
        queue.blocking_dispatch(&mut state)?;
        if state.tx.is_closed() {
            return Ok(());
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for IdleState {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for IdleState {
    fn event(
        _: &mut Self,
        _: &WlSeat,
        _: wayland_client::protocol::wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtIdleNotifierV1, ()> for IdleState {
    fn event(
        _: &mut Self,
        _: &ExtIdleNotifierV1,
        _: <ExtIdleNotifierV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtIdleNotificationV1, IdleKind> for IdleState {
    fn event(
        state: &mut Self,
        _: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        kind: &IdleKind,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_idle_notification_v1::Event::Idled = event {
            debug!(?kind, "Idle");
            match kind {
                IdleKind::Lock => {
                    lock();
                    let _ = state.tx.unbounded_send(Event::Locking);
                }
                IdleKind::Suspend => {
                    let _ = state.tx.unbounded_send(Event::Suspend);
                }
            }
        }
    }
}

// ---------------------------------------------------------------- logind

/// Lock on `loginctl lock-session` and, if `lock_before_sleep`, before the
/// machine sleeps.
pub fn logind(lock_before_sleep: bool) -> Subscription<Event> {
    Subscription::run_with(lock_before_sleep, |lock_before_sleep| {
        let lock_before_sleep = *lock_before_sleep;
        iced::stream::channel(4, async move |mut output: mpsc::Sender<Event>| {
            if let Err(err) = watch_logind(lock_before_sleep, &mut output).await {
                warn!("logind unavailable: {err}");
            }
        })
    })
}

async fn watch_logind(lock_before_sleep: bool, output: &mut mpsc::Sender<Event>) -> zbus::Result<()> {
    let connection = zbus::Connection::system().await?;
    let manager = zbus::Proxy::new(
        &connection,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await?;
    let id = std::env::var("XDG_SESSION_ID").unwrap_or_else(|_| "auto".into());
    let path: OwnedObjectPath = manager.call("GetSession", &(id.as_str())).await?;
    let session =
        zbus::Proxy::new(&connection, "org.freedesktop.login1", path, "org.freedesktop.login1.Session")
            .await?;
    let mut locks = session.receive_signal("Lock").await?;
    let mut sleeps = manager.receive_signal("PrepareForSleep").await?;
    let mut inhibitor = if lock_before_sleep { inhibit(&manager).await } else { None };
    info!("Watching logind");

    loop {
        tokio::select! {
            Some(_) = locks.next() => {
                lock();
                let _ = output.send(Event::Locking).await;
            }
            Some(message) = sleeps.next() => {
                let starting: bool = message.body().deserialize().unwrap_or(false);
                if starting && lock_before_sleep {
                    lock();
                    let _ = output.send(Event::Locking).await;
                    // Hold the suspend until the lock screen is up, so the
                    // desktop never flashes on resume.
                    wait_locked(&session).await;
                    inhibitor = None;
                } else if !starting && lock_before_sleep && inhibitor.is_none() {
                    inhibitor = inhibit(&manager).await;
                }
            }
            else => break,
        }
    }
    drop(inhibitor);
    Ok(())
}

/// A delay inhibitor for sleep: logind waits (up to its InhibitDelayMaxSec)
/// until the returned descriptor is closed.
async fn inhibit(manager: &zbus::Proxy<'_>) -> Option<OwnedFd> {
    match manager.call("Inhibit", &("sleep", "Lindos", "Lock the screen before sleeping", "delay")).await {
        Ok(fd) => Some(fd),
        Err(err) => {
            warn!("Cannot delay sleep for locking: {err}");
            None
        }
    }
}

/// Wait until the locker reports the session locked (`LockedHint`), at
/// most two seconds.
async fn wait_locked(session: &zbus::Proxy<'_>) {
    for _ in 0..40 {
        if session.get_property::<bool>("LockedHint").await.unwrap_or(false) {
            // One more frame for the lock surface to reach the screen.
            tokio::time::sleep(Duration::from_millis(100)).await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Suspend through logind.
pub async fn suspend() {
    let result = async {
        let connection = zbus::Connection::system().await?;
        connection
            .call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "Suspend",
                &(false),
            )
            .await?;
        zbus::Result::Ok(())
    }
    .await;
    if let Err(err) = result {
        warn!("Suspend failed: {err}");
    }
}

// ---------------------------------------------------------------- autostart

/// Run the XDG autostart entries, once per session (a restarted shell does
/// not start them again).
pub fn autostart(terminal: &[String]) {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
    if let Some(runtime) = runtime {
        let marker = runtime.join(format!("lindos-autostart-{}", display.replace('/', "_")));
        if std::fs::OpenOptions::new().write(true).create_new(true).open(&marker).is_err() {
            debug!("Autostart already ran in this session");
            return;
        }
    }
    for entry in autostart_entries() {
        let Ok(exec) = entry.parse_exec() else {
            continue;
        };
        if exec.is_empty() {
            continue;
        }
        let mut argv: Vec<String> = Vec::new();
        if entry.terminal() {
            argv.extend(terminal.iter().cloned());
        }
        argv.extend(exec);
        info!(entry = %entry.path.display(), "Autostart");
        crate::apps::spawn(&argv);
    }
}

/// Autostart entries that apply to Lindos, user entries overriding system
/// ones of the same file name.
fn autostart_entries() -> Vec<DesktopEntry> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home.map(|h| h.join(".config")));
    let config_dirs = std::env::var("XDG_CONFIG_DIRS").ok().filter(|d| !d.is_empty());
    let mut dirs: Vec<PathBuf> = config_home.into_iter().collect();
    dirs.extend(config_dirs.as_deref().unwrap_or("/etc/xdg").split(':').map(PathBuf::from));

    let locales = freedesktop_desktop_entry::get_languages_from_env();
    let mut seen = std::collections::HashSet::new();
    let mut entries = Vec::new();
    for dir in dirs {
        let Ok(read) = std::fs::read_dir(dir.join("autostart")) else {
            continue;
        };
        let mut files: Vec<PathBuf> = read
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "desktop"))
            .collect();
        files.sort();
        for path in files {
            let Some(name) = path.file_name().map(|n| n.to_owned()) else {
                continue;
            };
            // The first directory to provide a name wins, even if that entry
            // is hidden: that is how users disable a system entry.
            if !seen.insert(name) {
                continue;
            }
            match DesktopEntry::from_path(&path, Some(&locales)) {
                Ok(entry) if applies(&entry) => entries.push(entry),
                Ok(_) => debug!(entry = %path.display(), "Autostart entry skipped"),
                Err(err) => warn!(entry = %path.display(), "Invalid autostart entry: {err}"),
            }
        }
    }
    entries
}

fn applies(entry: &DesktopEntry) -> bool {
    if entry.hidden() || entry.type_().is_some_and(|t| t != "Application") {
        return false;
    }
    let ours = |list: Option<Vec<&str>>| list.map(|l| l.iter().any(|d| d.eq_ignore_ascii_case("Lindos")));
    if ours(entry.only_show_in()) == Some(false) || ours(entry.not_show_in()) == Some(true) {
        return false;
    }
    if entry.desktop_entry("X-GNOME-Autostart-enabled").is_some_and(|v| v.trim() == "false") {
        return false;
    }
    if let Some(try_exec) = entry.try_exec()
        && !executable_exists(try_exec)
    {
        return false;
    }
    true
}

fn executable_exists(program: &str) -> bool {
    if program.contains('/') {
        return std::path::Path::new(program).is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

#[cfg(test)]
mod tests {
    use freedesktop_desktop_entry::DesktopEntry;

    use super::applies;

    fn entry(body: &str) -> DesktopEntry {
        let text = format!("[Desktop Entry]\nType=Application\nName=Test\nExec=true\n{body}");
        DesktopEntry::from_str("/tmp/test.desktop", &text, None::<&[&str]>).unwrap()
    }

    #[test]
    fn autostart_conditions() {
        assert!(applies(&entry("")));
        assert!(!applies(&entry("Hidden=true")));
        assert!(!applies(&entry("OnlyShowIn=GNOME;KDE;")));
        assert!(applies(&entry("OnlyShowIn=XFCE;Lindos;")));
        assert!(!applies(&entry("NotShowIn=Lindos;")));
        assert!(!applies(&entry("X-GNOME-Autostart-enabled=false")));
        assert!(!applies(&entry("TryExec=/nonexistent/program")));
        assert!(applies(&entry("TryExec=sh")));
    }
}
