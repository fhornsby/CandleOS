//! The parts of `~/.config/candle/settings.toml` (desktop settings written by
//! settings apps; see the shell's `desktop.rs`) that concern the compositor.
//! The file is checked every second and changes apply straight away:
//!
//! ```toml
//! translucency = true            # blur behind panels and windows
//! screen-off-minutes = 10        # idle time before the screens go off; 0: never
//! night-shift = false            # and the other night-shift-* keys, see night_shift.rs
//! keyboard-layout = "gb,us"      # XKB layouts, the first is used at start
//! keyboard-variant = ","         # one per layout, may be empty
//! repeat-delay = 600             # ms before a held key repeats
//! repeat-rate = 25               # repeats per second
//! touchpad-tap = true            # tap to click
//! touchpad-natural-scroll = true # content follows the fingers
//! touchpad-speed = 0.0           # -1 (slow) to 1 (fast)
//! touchpad-disable-while-typing = true
//! mouse-natural-scroll = false
//! mouse-speed = 0.0              # -1 to 1
//! mouse-acceleration = true      # false: flat, no acceleration
//! left-handed = false            # swap the buttons of mice and touchpads
//! ```
//!
//! Input keys go over the `[input]` section of `compositor.toml`; keys that
//! are not set leave it alone.

use std::{
    path::PathBuf,
    time::{Duration, SystemTime},
};

use smithay::reexports::calloop::{
    LoopHandle,
    timer::{TimeoutAction, Timer},
};
use tracing::{info, warn};

use crate::{
    config::{AccelProfile, InputConfig},
    state::State,
};

fn path() -> Option<PathBuf> {
    crate::config::Config::default_path().map(|p| p.with_file_name("settings.toml"))
}

fn modified() -> Option<SystemTime> {
    std::fs::metadata(path()?).and_then(|m| m.modified()).ok()
}

/// The file's contents; empty when it is missing or broken.
fn read() -> toml::Table {
    let Some(path) = path() else {
        return toml::Table::new();
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return toml::Table::new();
    };
    text.parse::<toml::Table>().unwrap_or_else(|err| {
        warn!("Invalid {}: {err}", path.display());
        toml::Table::new()
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct DesktopSettings {
    pub translucency: bool,
    pub screen_off_after: Option<std::time::Duration>,
    pub night_shift: crate::night_shift::NightShift,
    table: toml::Table,
}

impl DesktopSettings {
    pub fn load() -> Self {
        Self::from_table(read())
    }

    fn from_table(table: toml::Table) -> Self {
        let translucency = table.get("translucency").and_then(toml::Value::as_bool).unwrap_or(true);
        let screen_off_after = crate::screen_power::from_minutes(
            table
                .get("screen-off-minutes")
                .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|m| m as f64))),
        );
        let night_shift = crate::night_shift::NightShift::from_table(&table);
        Self { translucency, screen_off_after, night_shift, table }
    }

    fn bool(&self, key: &str) -> Option<bool> {
        self.table.get(key)?.as_bool()
    }

    fn int(&self, key: &str) -> Option<i32> {
        self.table.get(key)?.as_integer().and_then(|v| i32::try_from(v).ok())
    }

    fn float(&self, key: &str) -> Option<f64> {
        let value = self.table.get(key)?;
        value.as_float().or_else(|| value.as_integer().map(|v| v as f64)).map(|v| v.clamp(-1.0, 1.0))
    }

    fn string(&self, key: &str) -> Option<String> {
        self.table.get(key)?.as_str().map(str::to_owned)
    }

    /// `compositor.toml`'s input settings with these on top.
    pub fn input(&self, base: &InputConfig) -> InputConfig {
        let mut input = base.clone();
        let keyboard = &mut input.keyboard;
        if let Some(layout) = self.string("keyboard-layout").filter(|l| !l.trim().is_empty()) {
            keyboard.layout = layout;
            keyboard.variant = self.string("keyboard-variant").unwrap_or_default();
        }
        // Several layouts: Super+Space switches, as on Windows and GNOME,
        // unless the options already name a way.
        let options = keyboard.options.clone().unwrap_or_default();
        if keyboard.layout.contains(',') && !options.contains("grp:") {
            let toggle = "grp:win_space_toggle";
            keyboard.options =
                Some(if options.is_empty() { toggle.to_owned() } else { format!("{options},{toggle}") });
        }
        if let Some(delay) = self.int("repeat-delay") {
            keyboard.repeat_delay = delay.clamp(100, 2000);
        }
        if let Some(rate) = self.int("repeat-rate") {
            keyboard.repeat_rate = rate.clamp(1, 100);
        }
        let touchpad = &mut input.touchpad;
        set(&mut touchpad.tap, self.bool("touchpad-tap"));
        set(&mut touchpad.natural_scroll, self.bool("touchpad-natural-scroll"));
        set(&mut touchpad.accel_speed, self.float("touchpad-speed"));
        set(&mut touchpad.disable_while_typing, self.bool("touchpad-disable-while-typing"));
        let mouse = &mut input.mouse;
        set(&mut mouse.natural_scroll, self.bool("mouse-natural-scroll"));
        set(&mut mouse.accel_speed, self.float("mouse-speed"));
        if let Some(acceleration) = self.bool("mouse-acceleration") {
            mouse.accel_profile =
                Some(if acceleration { AccelProfile::Adaptive } else { AccelProfile::Flat });
        }
        if let Some(left_handed) = self.bool("left-handed") {
            input.touchpad.left_handed = left_handed;
            input.mouse.left_handed = left_handed;
        }
        input
    }
}

fn set<T>(target: &mut T, value: Option<T>) {
    if let Some(value) = value {
        *target = value;
    }
}

pub fn watch(loop_handle: &LoopHandle<'static, State>) {
    let mut last = modified();
    let result =
        loop_handle.insert_source(Timer::from_duration(Duration::from_secs(1)), move |_, _, state| {
            let now = modified();
            if now != last {
                last = now;
                apply(state, DesktopSettings::load());
            }
            TimeoutAction::ToDuration(Duration::from_secs(1))
        });
    if let Err(err) = result {
        warn!("Cannot watch the desktop settings: {err}");
    }
}

fn apply(state: &mut State, settings: DesktopSettings) {
    let candle = &mut state.candle;
    if settings.translucency != candle.translucency {
        info!(translucency = settings.translucency, "Desktop settings changed");
        candle.translucency = settings.translucency;
        candle.blur_watch.send_replace(candle.blur_enabled());
        candle.blur_protocol_state.blur_enabled_changed(candle.blur_enabled());
        candle.queue_redraw_all();
    }

    if settings.night_shift != candle.night_shift {
        info!(night_shift = ?settings.night_shift, "Night Shift settings changed");
        candle.night_shift = settings.night_shift.clone();
        crate::night_shift::update(state);
    }
    let candle = &mut state.candle;
    if settings.screen_off_after != candle.screen_off_after {
        info!(after = ?settings.screen_off_after, "Screen off time changed");
        candle.screen_off_after = settings.screen_off_after;
    }

    let input = settings.input(&candle.input_from_file);
    let old = std::mem::replace(&mut candle.config.input, input.clone());
    let keyboard = candle.keyboard.clone();
    let layout = |k: &crate::config::KeyboardConfig| {
        (k.rules.clone(), k.model.clone(), k.layout.clone(), k.variant.clone(), k.options.clone())
    };
    if layout(&old.keyboard) != layout(&input.keyboard) {
        info!(layout = input.keyboard.layout, variant = input.keyboard.variant, "Keyboard layout changed");
        if let Err(err) = keyboard.set_xkb_config(state, input.keyboard.xkb_config()) {
            warn!("Invalid keyboard layout: {err:?}");
        }
    }
    if (old.keyboard.repeat_rate, old.keyboard.repeat_delay)
        != (input.keyboard.repeat_rate, input.keyboard.repeat_delay)
    {
        keyboard.change_repeat_info(input.keyboard.repeat_rate, input.keyboard.repeat_delay);
    }
    let config = state.candle.config.clone();
    state.backend.configure_input_devices(&config);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_overlay() {
        let table: toml::Table = "keyboard-layout = \"gb\"\ntouchpad-tap = false\nmouse-speed = 2\n\
                                  mouse-acceleration = false\nleft-handed = true\nrepeat-rate = 40\n"
            .parse()
            .unwrap();
        let settings = DesktopSettings::from_table(table);
        let base = InputConfig::default();
        let input = settings.input(&base);
        assert_eq!(input.keyboard.layout, "gb");
        assert_eq!(input.keyboard.repeat_rate, 40);
        assert_eq!(input.keyboard.repeat_delay, base.keyboard.repeat_delay);
        assert!(!input.touchpad.tap);
        assert_eq!(input.touchpad.natural_scroll, base.touchpad.natural_scroll);
        assert_eq!(input.mouse.accel_speed, 1.0);
        assert_eq!(input.mouse.accel_profile, Some(AccelProfile::Flat));
        assert!(input.mouse.left_handed && input.touchpad.left_handed);
        assert!(settings.translucency);
        assert_eq!(input.keyboard.options, None);

        let table: toml::Table = "keyboard-layout = \"gb,de\"".parse().unwrap();
        let input = DesktopSettings::from_table(table).input(&base);
        assert_eq!(input.keyboard.options.as_deref(), Some("grp:win_space_toggle"));
    }
}
