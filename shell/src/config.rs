//! `~/.config/lindos/shell.toml`. Every field is optional.

use std::path::PathBuf;

use serde::Deserialize;
use tracing::warn;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Config {
    /// Desktop file IDs (without `.desktop`) pinned to the taskbar and the
    /// start menu, in order. When unset, sensible defaults among the
    /// installed apps are used.
    pub pinned: Option<Vec<String>>,
    /// 24-hour clock in the taskbar.
    pub clock_24h: bool,
    /// Wallpaper image; defaults to the Lindos wallpaper. Drawn by swaybg.
    pub wallpaper: Option<PathBuf>,
    /// swaybg mode: fill, fit, stretch, center or tile.
    pub wallpaper_mode: String,
    /// Icon theme; defaults to the GTK theme, then Adwaita.
    pub icon_theme: Option<String>,
    /// Terminal used for apps with `Terminal=true`.
    pub terminal: Vec<String>,
    /// Opened by the Settings button of the start menu.
    pub settings_command: Vec<String>,
    /// Run for the power menu entries.
    pub lock_command: Vec<String>,
    pub sleep_command: Vec<String>,
    pub restart_command: Vec<String>,
    pub shutdown_command: Vec<String>,
    pub logout_command: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        let cmd = |parts: &[&str]| parts.iter().map(|s| s.to_string()).collect();
        Self {
            pinned: None,
            clock_24h: true,
            wallpaper: None,
            wallpaper_mode: "fill".to_owned(),
            icon_theme: None,
            terminal: cmd(&["xterm", "-e"]),
            settings_command: cmd(&["lindos-settings"]),
            lock_command: cmd(&["loginctl", "lock-session"]),
            sleep_command: cmd(&["systemctl", "suspend"]),
            restart_command: cmd(&["systemctl", "reboot"]),
            shutdown_command: cmd(&["systemctl", "poweroff"]),
            logout_command: cmd(&["loginctl", "terminate-session", "self"]),
        }
    }
}

impl Config {
    pub fn path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(base.join("lindos").join("shell.toml"))
    }

    pub fn load() -> Self {
        let Some(path) = Self::path() else {
            return Self::default();
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).unwrap_or_else(|err| {
                warn!("Invalid {}: {err}; using defaults", path.display());
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses() {
        let config: Config = toml::from_str(
            r#"
            pinned = ["firefox", "org.gnome.Nautilus"]
            clock-24h = false
            terminal = ["foot", "-e"]
            "#,
        )
        .unwrap();
        assert_eq!(config.pinned.unwrap().len(), 2);
        assert!(!config.clock_24h);
        assert_eq!(config.terminal, ["foot", "-e"]);
        assert_eq!(config.shutdown_command, ["systemctl", "poweroff"]);
    }

    #[test]
    fn example_parses() {
        let config: Config = toml::from_str(include_str!("../../resources/shell.example.toml")).unwrap();
        assert_eq!(config.wallpaper_mode, "fill");
        assert!(config.pinned.is_none());
    }
}
