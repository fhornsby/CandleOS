//! Screen sharing in the taskbar: while an app sees the screen (or a
//! window), a red "Stop sharing" pill shows next to the tray, and pressing
//! it ends all sharing.
//!
//! The compositor does the sharing (`compositor/src/screencast.rs`) and
//! says when it starts and stops over its D-Bus service.

use iced::{
    Subscription,
    futures::{SinkExt, StreamExt, channel::mpsc},
};
use tracing::{debug, warn};

const NAME: &str = "io.github.fhornsby.Candle.Compositor";
const PATH: &str = "/io/github/fhornsby/Candle/Compositor";
const INTERFACE: &str = "io.github.fhornsby.Candle.Compositor1";

async fn proxy() -> zbus::Result<zbus::Proxy<'static>> {
    let connection = zbus::Connection::session().await?;
    zbus::Proxy::new(&connection, NAME, PATH, INTERFACE).await
}

/// Whether anything is being shared, as it changes.
pub fn subscription() -> Subscription<bool> {
    Subscription::run(|| {
        iced::stream::channel(4, async |mut output: mpsc::Sender<bool>| {
            let result: zbus::Result<()> = async {
                let proxy = proxy().await?;
                let mut changes = proxy.receive_signal("SharingChanged").await?;
                let on: bool = proxy.call("IsSharing", &()).await?;
                let _ = output.send(on).await;
                while let Some(message) = changes.next().await {
                    if let Ok(on) = message.body().deserialize::<bool>() {
                        let _ = output.send(on).await;
                    }
                }
                Ok(())
            }
            .await;
            if let Err(err) = result {
                // An older compositor, or another one: no indicator.
                debug!("Not following screen sharing: {err}");
            }
        })
    })
}

/// End all screen sharing.
pub async fn stop() {
    let result: zbus::Result<()> = async { proxy().await?.call("StopSharing", &()).await }.await;
    if let Err(err) = result {
        warn!("Cannot stop screen sharing: {err}");
    }
}
