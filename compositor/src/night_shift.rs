//! Night Shift: warmer screen colours in the evening, through the
//! displays' gamma tables.
//!
//! Desktop settings (`settings.toml`):
//!
//! ```toml
//! night-shift = true
//! night-shift-schedule = "sunset"   # or "custom"
//! night-shift-from = 20.0           # custom start, hours (20.5 is 20:30)
//! night-shift-to = 7.0              # custom end
//! night-shift-temperature = 3400    # kelvin; 6500 is neutral
//! ```
//!
//! "sunset" runs from sunset to sunrise where the timezone's main city is
//! (from the tz database's own coordinates, so no location service is
//! asked), falling back to 20:00–07:00. Changes fade in and out over half
//! an hour.

use std::time::Duration;

use smithay::reexports::calloop::{
    LoopHandle,
    timer::{TimeoutAction, Timer},
};
use tracing::{debug, info, warn};

use crate::state::State;

pub const NEUTRAL: u32 = 6500;
const FADE_HOURS: f64 = 0.5;
const CHECK_EVERY: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq)]
pub struct NightShift {
    pub enabled: bool,
    pub sunset: bool,
    pub from: f64,
    pub to: f64,
    pub temperature: u32,
}

impl Default for NightShift {
    fn default() -> Self {
        Self { enabled: false, sunset: true, from: 20.0, to: 7.0, temperature: 3400 }
    }
}

impl NightShift {
    pub fn from_table(table: &toml::Table) -> Self {
        let float = |key: &str| {
            let value = table.get(key)?;
            value.as_float().or_else(|| value.as_integer().map(|v| v as f64))
        };
        let defaults = Self::default();
        Self {
            enabled: table.get("night-shift").and_then(toml::Value::as_bool).unwrap_or(false),
            sunset: table.get("night-shift-schedule").and_then(toml::Value::as_str) != Some("custom"),
            from: float("night-shift-from").map(|h| h.rem_euclid(24.0)).unwrap_or(defaults.from),
            to: float("night-shift-to").map(|h| h.rem_euclid(24.0)).unwrap_or(defaults.to),
            temperature: float("night-shift-temperature")
                .map(|k| k.clamp(1000.0, NEUTRAL as f64) as u32)
                .unwrap_or(defaults.temperature),
        }
    }

    /// The colour temperature for now.
    pub fn current_temperature(&self) -> u32 {
        if !self.enabled {
            return NEUTRAL;
        }
        let (now, day, offset) = local_now();
        let (start, end) = if self.sunset {
            timezone_location()
                .and_then(|(lat, lon)| sun_times(lat, lon, day, offset))
                .map(|(sunrise, sunset)| (sunset, sunrise))
                .unwrap_or((20.0, 7.0))
        } else {
            (self.from, self.to)
        };
        let strength = night_strength(now, start, end);
        (NEUTRAL as f64 - strength * (NEUTRAL - self.temperature) as f64).round() as u32
    }
}

/// 0 by day, 1 at night, in between while fading.
fn night_strength(now: f64, start: f64, end: f64) -> f64 {
    // Hours since the night started and until it ends, on a 24h circle.
    let length = (end - start).rem_euclid(24.0);
    let since = (now - start).rem_euclid(24.0);
    if since >= length {
        return 0.0;
    }
    let until = length - since;
    (since / FADE_HOURS).min(until / FADE_HOURS).min(1.0)
}

/// Local time in hours, day of the year, and the UTC offset in hours.
fn local_now() -> (f64, u32, f64) {
    // SAFETY: time and localtime_r only write to the given struct.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        let hours = tm.tm_hour as f64 + tm.tm_min as f64 / 60.0 + tm.tm_sec as f64 / 3600.0;
        (hours, tm.tm_yday as u32 + 1, tm.tm_gmtoff as f64 / 3600.0)
    }
}

/// Latitude and longitude of the local timezone's main city.
fn timezone_location() -> Option<(f64, f64)> {
    let name = std::env::var("TZ")
        .ok()
        .map(|tz| tz.trim_start_matches(':').to_owned())
        .filter(|tz| tz.contains('/'))
        // Debian's /etc/timezone, then FreeBSD's tzsetup(8) record, for an
        // /etc/localtime that is a copy rather than a link.
        .or_else(|| {
            ["/etc/timezone", "/var/db/zoneinfo"]
                .iter()
                .find_map(|path| Some(std::fs::read_to_string(path).ok()?.trim().to_owned()))
                .filter(|name| !name.is_empty())
        })
        .or_else(|| {
            let target = std::fs::read_link("/etc/localtime").ok()?;
            let target = target.to_string_lossy();
            Some(target.split("zoneinfo/").nth(1)?.to_owned())
        })?;
    ["/usr/share/zoneinfo/zone1970.tab", "/usr/share/zoneinfo/zone.tab"].iter().find_map(|path| {
        let table = std::fs::read_to_string(path).ok()?;
        table.lines().filter(|l| !l.starts_with('#')).find_map(|line| {
            let mut columns = line.split('\t');
            let (_, coordinates, zone) = (columns.next()?, columns.next()?, columns.next()?);
            (zone == name).then(|| parse_coordinates(coordinates)).flatten()
        })
    })
}

/// ISO 6709 as the tz database writes it: `+513030-0000731` (±DDMM[SS]±DDDMM[SS]).
fn parse_coordinates(s: &str) -> Option<(f64, f64)> {
    let split = s[1..].find(['+', '-'])? + 1;
    let (lat, lon) = s.split_at(split);
    let degrees = |part: &str, width: usize| -> Option<f64> {
        let sign = if part.starts_with('-') { -1.0 } else { 1.0 };
        let digits = &part[1..];
        let d: f64 = digits.get(..width)?.parse().ok()?;
        let m: f64 = digits.get(width..width + 2)?.parse().ok()?;
        let s: f64 = digits.get(width + 2..width + 4).and_then(|s| s.parse().ok()).unwrap_or(0.0);
        Some(sign * (d + m / 60.0 + s / 3600.0))
    };
    Some((degrees(lat, 2)?, degrees(lon, 3)?))
}

/// Sunrise and sunset in local hours (NOAA's approximation); `None` during
/// polar day or night.
fn sun_times(lat: f64, lon: f64, day: u32, utc_offset: f64) -> Option<(f64, f64)> {
    use std::f64::consts::PI;
    let gamma = 2.0 * PI / 365.0 * (day as f64 - 1.0);
    let eqtime = 229.18
        * (0.000075 + 0.001868 * gamma.cos()
            - 0.032077 * gamma.sin()
            - 0.014615 * (2.0 * gamma).cos()
            - 0.040849 * (2.0 * gamma).sin());
    let decl = 0.006918 - 0.399912 * gamma.cos() + 0.070257 * gamma.sin() - 0.006758 * (2.0 * gamma).cos()
        + 0.000907 * (2.0 * gamma).sin()
        - 0.002697 * (3.0 * gamma).cos()
        + 0.00148 * (3.0 * gamma).sin();
    let lat = lat.to_radians();
    let cos_ha = 90.833f64.to_radians().cos() / (lat.cos() * decl.cos()) - lat.tan() * decl.tan();
    if !(-1.0..=1.0).contains(&cos_ha) {
        return None;
    }
    let ha = cos_ha.acos().to_degrees();
    let sunrise = (720.0 - 4.0 * (lon + ha) - eqtime) / 60.0 + utc_offset;
    let sunset = (720.0 - 4.0 * (lon - ha) - eqtime) / 60.0 + utc_offset;
    Some((sunrise.rem_euclid(24.0), sunset.rem_euclid(24.0)))
}

/// Red, green and blue multipliers for a colour temperature, relative to
/// 6500 K (Tanner Helland's fit of the black-body colours).
pub fn white_point(kelvin: u32) -> (f64, f64, f64) {
    fn rgb(kelvin: f64) -> (f64, f64, f64) {
        let t = kelvin / 100.0;
        let r = if t <= 66.0 { 255.0 } else { 329.698727446 * (t - 60.0).powf(-0.1332047592) };
        let g = if t <= 66.0 {
            99.4708025861 * t.ln() - 161.1195681661
        } else {
            288.1221695283 * (t - 60.0).powf(-0.0755148492)
        };
        let b = if t >= 66.0 {
            255.0
        } else if t <= 19.0 {
            0.0
        } else {
            138.5177312231 * (t - 10.0).ln() - 305.0447927307
        };
        (r.clamp(0.0, 255.0), g.clamp(0.0, 255.0), b.clamp(0.0, 255.0))
    }
    let (r, g, b) = rgb(kelvin as f64);
    let (r0, g0, b0) = rgb(NEUTRAL as f64);
    ((r / r0).min(1.0), (g / g0).min(1.0), (b / b0).min(1.0))
}

pub fn watch(loop_handle: &LoopHandle<'static, State>) {
    let result = loop_handle.insert_source(Timer::immediate(), |_, _, state| {
        update(state);
        TimeoutAction::ToDuration(CHECK_EVERY)
    });
    if let Err(err) = result {
        warn!("Night Shift unavailable: {err}");
    }
}

/// Set the gamma for the current temperature. Re-applied every time, as
/// reconnected displays start out neutral.
pub fn update(state: &mut State) {
    let temperature = state.candle.night_shift.current_temperature();
    if temperature != state.candle.night_shift_applied {
        info!(temperature, "Night Shift");
        state.candle.night_shift_applied = temperature;
    }
    if temperature != NEUTRAL || state.candle.night_shift_was_on {
        debug!(temperature, "Setting gamma");
        state.backend.set_color_temperature(temperature);
        state.candle.night_shift_was_on = temperature != NEUTRAL;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule() {
        // 20:00 to 07:00.
        assert_eq!(night_strength(12.0, 20.0, 7.0), 0.0);
        assert_eq!(night_strength(23.0, 20.0, 7.0), 1.0);
        assert_eq!(night_strength(3.0, 20.0, 7.0), 1.0);
        assert!((night_strength(20.25, 20.0, 7.0) - 0.5).abs() < 1e-9);
        assert!((night_strength(6.75, 20.0, 7.0) - 0.5).abs() < 1e-9);
        // A daytime window works too.
        assert_eq!(night_strength(13.0, 12.0, 14.0), 1.0);
    }

    #[test]
    fn london() {
        let (lat, lon) = parse_coordinates("+513030-0000731").unwrap();
        assert!((lat - 51.508).abs() < 0.01 && (lon + 0.125).abs() < 0.01);
        // Midsummer: sunrise around 04:43, sunset around 21:21 (BST).
        let (rise, set) = sun_times(lat, lon, 172, 1.0).unwrap();
        assert!((rise - 4.72).abs() < 0.1, "{rise}");
        assert!((set - 21.35).abs() < 0.1, "{set}");
    }

    #[test]
    fn colours() {
        assert_eq!(white_point(NEUTRAL), (1.0, 1.0, 1.0));
        let (r, g, b) = white_point(3400);
        assert!(r == 1.0 && g < 1.0 && b < g);
    }
}
