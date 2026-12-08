//! Display settings from the settings app, and the state of the displays
//! for it to show.
//!
//! Candle Settings writes the layout to `~/.config/candle/displays.toml`,
//! in the format of `compositor.toml`'s `[[output]]` tables:
//!
//! ```toml
//! [[output]]
//! name = "HDMI-A-1"
//! mode = "2560x1440@59.951"
//! scale = 1.25
//! transform = "normal"
//! position = { x = 1920, y = 0 }
//! ```
//!
//! An entry there replaces `compositor.toml`'s entry for the same output.
//! The file is checked every second and changes apply straight away: a new
//! mode, or turning a display on or off, reconnects that display; scale,
//! rotation and position change in place.
//!
//! The other way, the compositor describes the connected displays, their
//! modes and current settings in `$XDG_RUNTIME_DIR/candle-outputs-<display>.json`
//! (`<display>` being `WAYLAND_DISPLAY`), rewritten whenever they change.

use std::{
    collections::BTreeSet,
    path::PathBuf,
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};
use smithay::{
    output::{Mode, Output, Scale},
    reexports::calloop::{
        LoopHandle,
        timer::{TimeoutAction, Timer},
    },
    utils::{Point, Transform},
};
use tracing::{info, warn};

use crate::{
    config::OutputConfig,
    state::{Candle, State},
};

fn path() -> Option<PathBuf> {
    crate::config::Config::default_path().map(|p| p.with_file_name("displays.toml"))
}

fn modified() -> Option<SystemTime> {
    std::fs::metadata(path()?).and_then(|m| m.modified()).ok()
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct File {
    #[serde(rename = "output")]
    outputs: Vec<OutputConfig>,
}

/// The outputs in displays.toml; none when it is missing or broken.
pub fn load() -> Vec<OutputConfig> {
    let Some(path) = path() else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    match toml::from_str::<File>(&text) {
        Ok(file) => file.outputs,
        Err(err) => {
            warn!("Invalid {}: {err}", path.display());
            Vec::new()
        }
    }
}

/// `compositor.toml`'s outputs with displays.toml's on top.
pub fn merged(from_file: &[OutputConfig], displays: Vec<OutputConfig>) -> Vec<OutputConfig> {
    let mut outputs: Vec<OutputConfig> =
        from_file.iter().filter(|o| !displays.iter().any(|d| d.name == o.name)).cloned().collect();
    outputs.extend(displays);
    outputs
}

pub fn watch(loop_handle: &LoopHandle<'static, State>) {
    let mut last = modified();
    let result =
        loop_handle.insert_source(Timer::from_duration(Duration::from_secs(1)), move |_, _, state| {
            let now = modified();
            if now != last {
                last = now;
                apply(state);
            }
            TimeoutAction::ToDuration(Duration::from_secs(1))
        });
    if let Err(err) = result {
        warn!("Cannot watch the display settings: {err}");
    }
}

fn apply(state: &mut State) {
    let outputs = merged(&state.candle.outputs_from_file, load());
    let old = std::mem::replace(&mut state.candle.config.outputs, outputs);
    let names: BTreeSet<String> =
        old.iter().chain(&state.candle.config.outputs).map(|o| o.name.clone()).collect();
    for name in names {
        let before = old.iter().find(|o| o.name == name);
        let after = state.candle.config.output(&name);
        if before == after {
            continue;
        }
        let enabled = |c: Option<&OutputConfig>| c.is_none_or(|c| c.enable);
        // A mode the display already runs needs no reconnecting (the
        // settings app writes the mode with every change, so the first
        // scale change would otherwise reconnect the display).
        let current = state.candle.space.outputs().find(|o| o.name() == name).and_then(|o| o.current_mode());
        let mode_changed = before.and_then(|c| c.mode) != after.and_then(|c| c.mode)
            && !after
                .and_then(|c| c.mode)
                .zip(current)
                .is_some_and(|(wanted, current)| wanted.matches(&current));
        let reconnect = enabled(before) != enabled(after) || mode_changed;
        info!(name, reconnect, "Display settings changed");
        if reconnect {
            // Without a configured position a reconnected display would
            // go after all the others; keep it where it was.
            let find = |candle: &Candle| candle.space.outputs().find(|o| o.name() == name).cloned();
            let before =
                find(&state.candle).and_then(|o| state.candle.space.output_geometry(&o)).map(|g| g.loc);
            state.backend.reconnect_output(&mut state.candle, &name);
            let configured = state.candle.config.output(&name).and_then(|c| c.position).is_some();
            if let (Some(position), Some(output), false) = (before, find(&state.candle), configured) {
                output.change_current_state(None, None, None, Some(position));
                state.candle.space.map_output(&output, position);
                state.candle.on_outputs_changed();
            }
        } else {
            let output = state.candle.space.outputs().find(|o| o.name() == name).cloned();
            if let Some(output) = output {
                state.candle.reconfigure_output(&output);
            }
        }
    }
    state.candle.outputs_status_dirty = true;
}

impl Candle {
    /// Apply the configured scale, rotation and position to a running output.
    pub fn reconfigure_output(&mut self, output: &Output) {
        let config = self.config.output(&output.name()).cloned();
        let transform = config.as_ref().map(|c| Transform::from(c.transform)).unwrap_or(Transform::Normal);
        let scale =
            config.as_ref().and_then(|c| c.scale).map(crate::utils::round_scale).unwrap_or_else(|| {
                let size = output.current_mode().map(|m| m.size).unwrap_or_default();
                crate::utils::guess_scale(size, output.physical_properties().size)
            });
        let position = config.as_ref().and_then(|c| c.position).map(|p| Point::from((p.x, p.y)));
        output.change_current_state(None, Some(transform), Some(Scale::Fractional(scale)), position);
        if let Some(position) = position {
            self.space.map_output(output, position);
        }
        self.on_outputs_changed();
    }
}

/// A display as the settings app sees it.
#[derive(Debug, Serialize)]
pub struct OutputInfo {
    pub name: String,
    pub make: String,
    pub model: String,
    pub serial: String,
    /// Physical size in millimetres, 0 when unknown.
    pub width_mm: i32,
    pub height_mm: i32,
    pub enabled: bool,
    pub modes: Vec<ModeInfo>,
    /// The rest describes the display while it is on.
    pub current_mode: Option<ModeInfo>,
    pub scale: f64,
    pub transform: &'static str,
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ModeInfo {
    pub width: i32,
    pub height: i32,
    /// Hz, three decimals: what `mode = "WxH@HZ"` takes.
    pub refresh: f64,
    pub preferred: bool,
}

impl ModeInfo {
    pub fn new(mode: Mode, preferred: bool) -> Self {
        Self {
            width: mode.size.w,
            height: mode.size.h,
            refresh: (mode.refresh as f64).round() / 1000.0,
            preferred,
        }
    }
}

impl OutputInfo {
    /// Everything known about an output that is on.
    pub fn from_output(output: &Output, candle: &Candle) -> Self {
        let props = output.physical_properties();
        let preferred = output.preferred_mode();
        let mut modes: Vec<ModeInfo> =
            output.modes().into_iter().map(|m| ModeInfo::new(m, Some(m) == preferred)).collect();
        if modes.is_empty()
            && let Some(mode) = output.current_mode()
        {
            modes.push(ModeInfo::new(mode, true));
        }
        let location = candle.space.output_geometry(output).map(|g| g.loc).unwrap_or_default();
        Self {
            name: output.name(),
            make: props.make,
            model: props.model,
            serial: props.serial_number,
            width_mm: props.size.w,
            height_mm: props.size.h,
            enabled: true,
            modes,
            current_mode: output.current_mode().map(|m| ModeInfo::new(m, Some(m) == preferred)),
            scale: output.current_scale().fractional_scale(),
            transform: transform_name(output.current_transform()),
            x: location.x,
            y: location.y,
        }
    }
}

fn transform_name(transform: Transform) -> &'static str {
    match transform {
        Transform::Normal => "normal",
        Transform::_90 => "90",
        Transform::_180 => "180",
        Transform::_270 => "270",
        Transform::Flipped => "flipped",
        Transform::Flipped90 => "flipped-90",
        Transform::Flipped180 => "flipped-180",
        Transform::Flipped270 => "flipped-270",
    }
}

#[derive(Serialize)]
struct Status<'a> {
    outputs: &'a [OutputInfo],
}

fn status_path(candle: &Candle) -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let display = candle.spawn_env.vars.get("WAYLAND_DISPLAY")?.to_string_lossy().into_owned();
    let display = display.rsplit('/').next().unwrap_or_default().to_owned();
    Some(PathBuf::from(runtime).join(format!("candle-outputs-{display}.json")))
}

/// Rewrite the status file if the displays changed.
pub fn write_status_if_dirty(state: &mut State) {
    if !state.candle.outputs_status_dirty {
        return;
    }
    state.candle.outputs_status_dirty = false;
    let Some(path) = status_path(&state.candle) else {
        return;
    };
    let mut outputs = state.backend.output_infos(&state.candle);
    outputs.sort_by(|a, b| a.name.cmp(&b.name));
    let result = serde_json::to_vec_pretty(&Status { outputs: &outputs })
        .map_err(std::io::Error::other)
        .and_then(|json| {
            let temp = path.with_extension("json.tmp");
            std::fs::write(&temp, json)?;
            std::fs::rename(&temp, &path)
        });
    if let Err(err) = result {
        warn!("Cannot write {}: {err}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays_go_over_the_config() {
        let file: File = toml::from_str(
            "[[output]]\nname = \"HDMI-A-1\"\nscale = 2.0\n[[output]]\nname = \"DP-1\"\nenable = false\n",
        )
        .unwrap();
        let config: crate::config::Config =
            toml::from_str("[[output]]\nname = \"HDMI-A-1\"\nscale = 1.0\n[[output]]\nname = \"eDP-1\"\n")
                .unwrap();
        let outputs = merged(&config.outputs, file.outputs);
        assert_eq!(outputs.len(), 3);
        assert_eq!(outputs.iter().find(|o| o.name == "HDMI-A-1").unwrap().scale, Some(2.0));
        assert!(!outputs.iter().find(|o| o.name == "DP-1").unwrap().enable);
    }
}
