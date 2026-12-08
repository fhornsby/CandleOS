//! Light or dark title bars and menus, following the desktop colour scheme,
//! and whether to animate (the desktop's reduced-motion setting).
//!
//! The scheme comes from the settings portal (`org.freedesktop.appearance`
//! `color-scheme`), the same place GTK, Qt and Avalonia apps read it, so the
//! compositor's own drawing switches together with the apps. A thread waits
//! on the portal's `SettingChanged` signal and hands changes to the event
//! loop. Without a portal everything stays light.
//!
//! The portal is D-Bus activated, and the dialogs its backend opens need
//! the session's `WAYLAND_DISPLAY` (the GTK backend even fails for good
//! without it); so the thread first runs the commands that export it, and
//! waits for them.

use std::time::Duration;

use futures_util::StreamExt;
use smithay::reexports::calloop::{
    LoopHandle,
    channel::{self, Event},
};
use tracing::{debug, info, warn};
use zbus::{Connection, Proxy, zvariant::OwnedValue};

use crate::{state::State, utils::SpawnEnv};

const NAMESPACE: &str = "org.freedesktop.appearance";
const KEY: &str = "color-scheme";
const REDUCED_MOTION: &str = "reduced-motion";

enum Change {
    Dark(bool),
    ReducedMotion(bool),
}

pub fn watch(loop_handle: &LoopHandle<'static, State>, export: Vec<Vec<String>>, env: SpawnEnv) {
    let (sender, receiver) = channel::channel::<Change>();
    let inserted = loop_handle.insert_source(receiver, |event, _, state| match event {
        Event::Msg(Change::Dark(dark)) if dark != state.candle.dark => {
            info!(dark, "Colour scheme changed");
            state.candle.dark = dark;
            state.candle.queue_redraw_all();
        }
        Event::Msg(Change::ReducedMotion(reduced)) => {
            debug!(reduced, "Reduced motion");
            state.candle.animations.enabled = !reduced;
        }
        _ => {}
    });
    if let Err(err) = inserted {
        warn!("Cannot follow the colour scheme: {err}");
        return;
    }
    let spawned = std::thread::Builder::new().name("appearance".into()).spawn(move || {
        for command in &export {
            let Some((program, args)) = command.split_first() else { continue };
            let status = std::process::Command::new(program)
                .args(args)
                .envs(&env.vars)
                .stdin(std::process::Stdio::null())
                .status();
            if let Err(err) = status {
                debug!("{program}: {err}");
            }
        }
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(err) => {
                warn!("Cannot follow the colour scheme: {err}");
                return;
            }
        };
        // The portal may start after us (it is D-Bus activated and needs
        // the session environment), or restart; keep trying, slowly.
        let mut delay = Duration::from_secs(2);
        loop {
            match runtime.block_on(follow(&sender)) {
                Ok(()) => return, // The compositor is gone.
                Err(err) => debug!("Settings portal: {err}"),
            }
            std::thread::sleep(delay);
            delay = (delay * 2).min(Duration::from_secs(60));
        }
    });
    if let Err(err) = spawned {
        warn!("Cannot follow the colour scheme: {err}");
    }
}

/// Send the scheme now and on every change. Returns `Ok` once the
/// receiving side is gone, an error when the portal is unavailable.
async fn follow(sender: &channel::Sender<Change>) -> zbus::Result<()> {
    let connection = Connection::session().await?;
    let portal = Proxy::new(
        &connection,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    )
    .await?;
    let mut changes = portal.receive_signal("SettingChanged").await?;
    let value: OwnedValue = portal.call("ReadOne", &(NAMESPACE, KEY)).await?;
    if sender.send(Change::Dark(is_dark(&value))).is_err() {
        return Ok(());
    }
    // Older portals do not have it: animate.
    if let Ok(value) = portal.call::<_, _, OwnedValue>("ReadOne", &(NAMESPACE, REDUCED_MOTION)).await
        && sender.send(Change::ReducedMotion(is_one(&value))).is_err()
    {
        return Ok(());
    }
    while let Some(message) = changes.next().await {
        let Ok((namespace, key, value)) = message.body().deserialize::<(String, String, OwnedValue)>() else {
            continue;
        };
        if namespace != NAMESPACE {
            continue;
        }
        let change = match key.as_str() {
            KEY => Change::Dark(is_dark(&value)),
            REDUCED_MOTION => Change::ReducedMotion(is_one(&value)),
            _ => continue,
        };
        if sender.send(change).is_err() {
            return Ok(());
        }
    }
    Err(zbus::Error::Failure("the portal went away".into()))
}

/// 1 is "prefer dark", 2 "prefer light", 0 no preference (light here).
fn is_dark(value: &OwnedValue) -> bool {
    is_one(value)
}

/// Whether a `u` setting is 1 ("prefer dark", "reduced motion").
fn is_one(value: &OwnedValue) -> bool {
    // Some portals wrap the value in one more variant.
    let value = match &**value {
        zbus::zvariant::Value::Value(inner) => inner.as_ref(),
        other => other,
    };
    matches!(value, zbus::zvariant::Value::U32(1))
}
