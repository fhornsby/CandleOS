//! The compositor's own D-Bus service, `org.lindos.Compositor`, for the
//! Lindos portal: apps ask the portal for a screenshot
//! (`org.freedesktop.portal.Screenshot`) and the portal asks us. Only the
//! portal may call it, so apps cannot capture the screen behind its back.

use std::path::PathBuf;

use smithay::reexports::calloop::{
    LoopHandle,
    channel::{self, Event},
};
use tracing::{debug, warn};
use zbus::{Connection, fdo, message::Header, names::BusName};

use crate::state::State;

const NAME: &str = "org.lindos.Compositor";
const PATH: &str = "/org/lindos/Compositor";
/// The portal backend's bus name: the only caller allowed.
const PORTAL: &str = "org.freedesktop.impl.portal.desktop.lindos";

enum Request {
    Screenshot(std::sync::mpsc::Sender<Result<PathBuf, String>>),
}

pub fn serve(loop_handle: &LoopHandle<'static, State>) {
    let (sender, receiver) = channel::channel::<Request>();
    let inserted = loop_handle.insert_source(receiver, |event, _, state| {
        if let Event::Msg(Request::Screenshot(reply)) = event {
            crate::screenshot::take_for_portal(state, reply);
        }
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
            // Kept alive by the pending future below.
            let _connection = zbus::connection::Builder::session()?
                .name(NAME)?
                .serve_at(PATH, Service { sender })?
                .build()
                .await?;
            std::future::pending::<()>().await;
            Ok(())
        });
        if let Err(err) = served {
            // Another Lindos (nested, for testing) has the name, or no bus.
            debug!("Not serving {NAME}: {err}");
        }
    });
    if let Err(err) = spawned {
        warn!("Cannot serve {NAME}: {err}");
    }
}

struct Service {
    sender: channel::Sender<Request>,
}

#[zbus::interface(name = "org.lindos.Compositor1")]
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
            return Err(fdo::Error::AccessDenied("only the Lindos portal may take screenshots".into()));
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
}
