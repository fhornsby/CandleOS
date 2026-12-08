//! Screenshots for apps, taken by the compositor (which only lets this
//! portal ask). Saved to Pictures/Screenshots like the Print key's.

use tracing::{info, warn};
use zbus::{Connection, interface, zvariant::ObjectPath};

use crate::request::{FAILED, Options, Results, SUCCESS, file_uri, value};

pub struct Screenshot;

#[interface(name = "org.freedesktop.impl.portal.Screenshot")]
impl Screenshot {
    async fn screenshot(
        &self,
        _handle: ObjectPath<'_>,
        app_id: &str,
        _parent_window: &str,
        _options: Options,
        #[zbus(connection)] connection: &Connection,
    ) -> (u32, Results) {
        info!(app_id, "Screenshot");
        let reply = connection
            .call_method(
                Some("io.github.fhornsby.Candle.Compositor"),
                "/io/github/fhornsby/Candle/Compositor",
                Some("io.github.fhornsby.Candle.Compositor1"),
                "Screenshot",
                &(),
            )
            .await
            .and_then(|message| message.body().deserialize::<String>());
        match reply {
            Ok(path) => (SUCCESS, Results::from([("uri".to_owned(), value(file_uri(&path)))])),
            Err(err) => {
                warn!("Screenshot failed: {err}");
                (FAILED, Results::new())
            }
        }
    }

    /// Picking a colour from the screen is not supported yet.
    async fn pick_color(
        &self,
        _handle: ObjectPath<'_>,
        _app_id: &str,
        _parent_window: &str,
        _options: Options,
    ) -> (u32, Results) {
        (FAILED, Results::new())
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        2
    }
}
