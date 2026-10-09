//! The part of `~/.config/lindos/settings.toml` (desktop settings written by
//! settings apps; see the shell's `desktop.rs`) that concerns the
//! compositor: `translucency`, which turns blur off when false. The file is
//! checked every second and changes apply straight away.

use std::{
    path::PathBuf,
    time::{Duration, SystemTime},
};

use smithay::reexports::calloop::{
    LoopHandle,
    timer::{TimeoutAction, Timer},
};
use tracing::{info, warn};

use crate::state::State;

fn path() -> Option<PathBuf> {
    crate::config::Config::default_path().map(|p| p.with_file_name("settings.toml"))
}

fn modified() -> Option<SystemTime> {
    std::fs::metadata(path()?).and_then(|m| m.modified()).ok()
}

/// `translucency` from the file; on when unset or unreadable.
pub fn translucency() -> bool {
    let Some(path) = path() else {
        return true;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return true;
    };
    match text.parse::<toml::Table>() {
        Ok(table) => table.get("translucency").and_then(toml::Value::as_bool).unwrap_or(true),
        Err(err) => {
            warn!("Invalid {}: {err}", path.display());
            true
        }
    }
}

pub fn watch(loop_handle: &LoopHandle<'static, State>) {
    let mut last = modified();
    let result =
        loop_handle.insert_source(Timer::from_duration(Duration::from_secs(1)), move |_, _, state| {
            let now = modified();
            if now != last {
                last = now;
                let translucency = translucency();
                if translucency != state.lindos.translucency {
                    info!(translucency, "Desktop settings changed");
                    state.lindos.translucency = translucency;
                    state.lindos.queue_redraw_all();
                }
            }
            TimeoutAction::ToDuration(Duration::from_secs(1))
        });
    if let Err(err) = result {
        warn!("Cannot watch the desktop settings: {err}");
    }
}
