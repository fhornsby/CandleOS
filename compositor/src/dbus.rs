//! The compositor's own D-Bus service, `io.github.fhornsby.Oriel.Compositor`:
//!
//! * `Screenshot`, for the Oriel portal: apps ask the portal for a
//!   screenshot (`org.freedesktop.portal.Screenshot`) and the portal asks
//!   us. Only the portal may call it, so apps cannot capture the screen
//!   behind its back.
//! * `Screencast` and `StopScreencast`, for the portal too: an app asks to
//!   share the screen (`org.freedesktop.portal.ScreenCast`), we ask the user
//!   what to share and hand back a PipeWire stream of it. `IsSharing` and
//!   `SharingChanged` say whether anything is being shared (the taskbar
//!   shows it), `ScreencastStopped` says when one stream ends (for the
//!   portal), and `StopSharing` ends it all.
//! * `RequestBlur`, for apps whose toolkit has no Wayland blur protocol
//!   (Avalonia): the caller's windows get blur behind their translucent
//!   parts. It returns whether blur is on, and `BlurChanged` says when that
//!   changes (the Translucency setting), so apps can stay opaque without it.

use std::path::PathBuf;

use smithay::reexports::calloop::{
    LoopHandle,
    channel::{self, Event},
};
use tokio::sync::watch;
use tracing::{debug, info, warn};
use zbus::{Connection, fdo, message::Header, names::BusName, object_server::SignalEmitter};

use crate::state::State;

const NAME: &str = "io.github.fhornsby.Oriel.Compositor";
const PATH: &str = "/io/github/fhornsby/Oriel/Compositor";
/// The portal backend's bus name: the only caller allowed.
const PORTAL: &str = "org.freedesktop.impl.portal.desktop.oriel";

enum Request {
    Screenshot(std::sync::mpsc::Sender<Result<PathBuf, String>>),
    Screencast {
        app: String,
        types: u32,
        cursor: bool,
        reply: crate::screencast::Reply,
    },
    StopScreencast(u64),
    /// Every stream (the taskbar's Stop button, or the portal went away).
    StopSharing,
    /// Blur behind this process's windows.
    Blur(u32),
}

pub fn serve(
    loop_handle: &LoopHandle<'static, State>,
    blur: watch::Receiver<bool>,
    sharing: watch::Receiver<Vec<u64>>,
) {
    let (sender, receiver) = channel::channel::<Request>();
    let inserted = loop_handle.insert_source(receiver, |event, _, state| match event {
        Event::Msg(Request::Screenshot(reply)) => crate::screenshot::take_for_portal(state, reply),
        Event::Msg(Request::Screencast { app, types, cursor, reply }) => {
            crate::shell::share_picker::open(state, app, types, cursor, reply)
        }
        Event::Msg(Request::StopScreencast(id)) => crate::screencast::stop(state, id),
        Event::Msg(Request::StopSharing) => crate::screencast::stop_all(state),
        Event::Msg(Request::Blur(pid)) => {
            let oriel = &mut state.oriel;
            // Forget processes that have gone, so a reused pid starts clean.
            oriel.blur_pids.retain(|pid| std::path::Path::new(&format!("/proc/{pid}")).exists());
            if oriel.blur_pids.insert(pid) {
                info!(pid, "Blurring behind a process's windows");
                oriel.queue_redraw_all();
            }
        }
        Event::Closed => {}
    });
    if let Err(err) = inserted {
        warn!("Cannot serve {NAME}: {err}");
        return;
    }
    let spawned = std::thread::Builder::new().name("dbus".into()).spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(err) => {
                warn!("Cannot serve {NAME}: {err}");
                return;
            }
        };
        let served: zbus::Result<()> = runtime.block_on(async {
            let stop = sender.clone();
            let connection = zbus::connection::Builder::session()?
                .name(NAME)?
                .serve_at(PATH, Service { sender, blur: blur.clone(), sharing: sharing.clone() })?
                .build()
                .await?;
            // Tell the portal when a stream ends, and the taskbar when
            // sharing starts or stops.
            let emitter = SignalEmitter::new(&connection, PATH)?.into_owned();
            let mut sharing = sharing;
            tokio::spawn(async move {
                let mut running: Vec<u64> = Vec::new();
                while sharing.changed().await.is_ok() {
                    let now = sharing.borrow_and_update().clone();
                    for id in running.iter().filter(|id| !now.contains(id)) {
                        let _ = Service::screencast_stopped(&emitter, *id).await;
                    }
                    if running.is_empty() != now.is_empty() {
                        let _ = Service::sharing_changed(&emitter, !now.is_empty()).await;
                    }
                    running = now;
                }
            });
            // Streams outlive no portal: if it goes away, so do they.
            let dbus = fdo::DBusProxy::new(&connection).await?;
            let mut owners = dbus.receive_name_owner_changed_with_args(&[(0, PORTAL)]).await?;
            tokio::spawn(async move {
                use futures_util::StreamExt;
                while let Some(change) = owners.next().await {
                    if change.args().is_ok_and(|a| a.new_owner().is_none()) {
                        let _ = stop.send(Request::StopSharing);
                    }
                }
            });
            // Tell apps when blur turns on or off.
            let mut blur = blur;
            let emitter = SignalEmitter::new(&connection, PATH)?;
            while blur.changed().await.is_ok() {
                let on = *blur.borrow_and_update();
                Service::blur_changed(&emitter, on).await?;
            }
            std::future::pending::<()>().await;
            Ok(())
        });
        if let Err(err) = served {
            // Another Oriel (nested, for testing) has the name, or no bus.
            debug!("Not serving {NAME}: {err}");
        }
    });
    if let Err(err) = spawned {
        warn!("Cannot serve {NAME}: {err}");
    }
}

struct Service {
    sender: channel::Sender<Request>,
    blur: watch::Receiver<bool>,
    sharing: watch::Receiver<Vec<u64>>,
}

/// Whether the caller is the Oriel portal.
async fn is_portal(header: &Header<'_>, connection: &Connection) -> fdo::Result<()> {
    let caller = header.sender().map(|s| s.to_string());
    let portal = fdo::DBusProxy::new(connection)
        .await?
        .get_name_owner(BusName::try_from(PORTAL).map_err(|e| fdo::Error::Failed(e.to_string()))?)
        .await
        .ok()
        .map(|owner| owner.to_string());
    if caller.is_none() || caller != portal {
        return Err(fdo::Error::AccessDenied("only the Oriel portal may do this".into()));
    }
    Ok(())
}

#[zbus::interface(name = "io.github.fhornsby.Oriel.Compositor1")]
impl Service {
    /// Capture the screen under the pointer; returns the PNG's path.
    async fn screenshot(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> fdo::Result<String> {
        is_portal(&header, connection).await?;
        let (reply, result) = std::sync::mpsc::channel();
        self.sender
            .send(Request::Screenshot(reply))
            .map_err(|_| fdo::Error::Failed("compositor gone".into()))?;
        // The capture is quick; the encoding runs on its own thread.
        let result = tokio::task::spawn_blocking(move || result.recv())
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(|_| fdo::Error::Failed("no screenshot".into()))?;
        result.map(|path| path.to_string_lossy().into_owned()).map_err(fdo::Error::Failed)
    }

    /// Ask the user what to share with `app` (an app id, or empty), of the
    /// kinds in `types` (1: screens, 2: windows), with the pointer drawn in
    /// when `cursor`. Returns the stream's id (for `StopScreencast`), its
    /// PipeWire node, its size and what kind of source it is; fails with
    /// `Cancelled` when the user says no.
    async fn screencast(
        &self,
        app: String,
        types: u32,
        cursor: bool,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> fdo::Result<(u64, u32, i32, i32, u32)> {
        is_portal(&header, connection).await?;
        let (reply, result) = std::sync::mpsc::channel();
        self.sender
            .send(Request::Screencast { app, types, cursor, reply })
            .map_err(|_| fdo::Error::Failed("compositor gone".into()))?;
        // The user takes their time; wait off the async runtime.
        let result = tokio::task::spawn_blocking(move || result.recv())
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(|_| fdo::Error::Failed("no answer".into()))?;
        match result {
            Ok(s) => Ok((s.id, s.node_id, s.size.0, s.size.1, s.source_type)),
            Err(reason) if reason == "cancelled" => Err(fdo::Error::Failed("Cancelled".into())),
            Err(reason) => Err(fdo::Error::Failed(reason)),
        }
    }

    /// End a stream `Screencast` started.
    async fn stop_screencast(
        &self,
        id: u64,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> fdo::Result<()> {
        is_portal(&header, connection).await?;
        self.sender
            .send(Request::StopScreencast(id))
            .map_err(|_| fdo::Error::Failed("compositor gone".into()))
    }

    /// End all screen sharing (the taskbar's Stop button).
    async fn stop_sharing(&self) -> fdo::Result<()> {
        self.sender.send(Request::StopSharing).map_err(|_| fdo::Error::Failed("compositor gone".into()))
    }

    /// Whether anything is being shared.
    async fn is_sharing(&self) -> bool {
        !self.sharing.borrow().is_empty()
    }

    /// A stream ended (stopped from the taskbar, its window closed, …).
    #[zbus(signal)]
    async fn screencast_stopped(emitter: &SignalEmitter<'_>, id: u64) -> zbus::Result<()>;

    /// Sharing started or stopped.
    #[zbus(signal)]
    async fn sharing_changed(emitter: &SignalEmitter<'_>, on: bool) -> zbus::Result<()>;

    /// Blur behind the caller's windows where they are translucent (more
    /// than a fifth opaque, so faint shadows stay sharp). Returns whether
    /// blur is on now.
    async fn request_blur(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> fdo::Result<bool> {
        let sender = header.sender().ok_or_else(|| fdo::Error::Failed("no sender".into()))?;
        let pid = fdo::DBusProxy::new(connection)
            .await?
            .get_connection_unix_process_id(BusName::from(sender.to_owned()))
            .await?;
        self.sender.send(Request::Blur(pid)).map_err(|_| fdo::Error::Failed("compositor gone".into()))?;
        Ok(*self.blur.borrow())
    }

    /// Blur turned on or off (the Translucency setting).
    #[zbus(signal)]
    async fn blur_changed(emitter: &SignalEmitter<'_>, on: bool) -> zbus::Result<()>;
}
