//! Play/pause, next and previous for media keys, through MPRIS: the D-Bus
//! interface music and video players (and browsers) implement.

use tracing::debug;
use zbus::{Connection, Proxy};

const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";

/// Call `method` ("PlayPause", "Next", "Previous", "Stop") on the player
/// that is playing, or else the first one there is.
pub async fn control(method: &'static str) {
    if let Err(err) = try_control(method).await {
        debug!("MPRIS {method}: {err}");
    }
}

async fn try_control(method: &str) -> zbus::Result<()> {
    let connection = Connection::session().await?;
    let bus = zbus::fdo::DBusProxy::new(&connection).await?;
    let mut players = Vec::new();
    for name in bus.list_names().await? {
        if name.as_str().starts_with(PREFIX) {
            players.push(Proxy::new(&connection, name.to_string(), PATH, PLAYER).await?);
        }
    }
    let mut chosen = None;
    for player in &players {
        let status: String = player.get_property("PlaybackStatus").await.unwrap_or_default();
        if status == "Playing" {
            chosen = Some(player);
            break;
        }
    }
    let Some(player) = chosen.or(players.first()) else {
        return Ok(());
    };
    player.call_method(method, &()).await?;
    Ok(())
}
