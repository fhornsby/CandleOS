//! The compositor's own D-Bus service, `io.github.fhornsby.Oriel.Compositor`:
//!
//! * `Screenshot`, for the Oriel portal: apps ask the portal for a
//!   screenshot (`org.freedesktop.portal.Screenshot`) and the portal asks
//!   us. Only the portal may call it, so apps cannot capture the screen
//!   behind its back.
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
    /// Blur behind this process's windows.
    Blur(u32),
}

pub fn serve(loop_handle: &LoopHandle<'static, State>, blur: watch::Receiver<bool>) {
    let (sender, receiver) = channel::channel::<Request>();
    let inserted = loop_handle.insert_source(receiver, |event, _, state| match event {
        Event::Msg(Request::Screenshot(reply)) => crate::screenshot::take_for_portal(state, reply),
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
            let connection = zbus::connection::Builder::session()?
                .name(NAME)?
                .serve_at(PATH, Service { sender, blur: blur.clone() })?
                .build()
                .await?;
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
}

#[zbus::interface(name = "io.github.fhornsby.Oriel.Compositor1")]
impl Service {
    /// Capture the screen under the pointer; returns the PNG's path.
    async fn screenshot(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> fdo::Result<String> {
        let caller = header.sender().map(|s| s.to_string());
        let portal = fdo::DBusProxy::new(connection)
            .await?
            .get_name_owner(BusName::try_from(PORTAL).map_err(|e| fdo::Error::Failed(e.to_string()))?)
            .await
            .ok()
            .map(|owner| owner.to_string());
        if caller.is_none() || caller != portal {
            return Err(fdo::Error::AccessDenied("only the Oriel portal may take screenshots".into()));
        }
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
