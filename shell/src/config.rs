//! `~/.config/candle/shell.toml`. Every field is optional.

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
    /// Wallpaper image; defaults to the Candle wallpaper.
    pub wallpaper: Option<PathBuf>,
    /// fill (crop to cover), fit (letterbox), stretch or center.
    pub wallpaper_mode: String,
    /// Icon theme; defaults to the GTK theme, then Adwaita.
    pub icon_theme: Option<String>,
    /// Terminal used for apps with `Terminal=true`.
    pub terminal: Vec<String>,
    /// Opened by the Settings button of the start menu.
    pub settings_command: Vec<String>,
    /// Run for the power menu entries. An empty lock command uses the
    /// built-in lock screen.
    pub lock_command: Vec<String>,
    pub sleep_command: Vec<String>,
    pub restart_command: Vec<String>,
    pub shutdown_command: Vec<String>,
    pub logout_command: Vec<String>,
    /// Start the XDG autostart entries at login.
    pub autostart: bool,
    /// Lock after this many idle minutes; 0 never.
    pub idle_lock_minutes: u32,
    /// Suspend after this many idle minutes; 0 never.
    pub idle_suspend_minutes: u32,
    /// Lock the screen before the machine sleeps.
    pub lock_before_sleep: bool,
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
            terminal: default_terminal(),
            settings_command: vec![first_on_path(&[
                "candle-settings",
                "candle-settings",
                "gnome-control-center",
                "systemsettings",
            ])],
            lock_command: Vec::new(),
            sleep_command: cmd(POWER_COMMANDS[0]),
            restart_command: cmd(POWER_COMMANDS[1]),
            shutdown_command: cmd(POWER_COMMANDS[2]),
            logout_command: logout_command(),
            autostart: true,
            idle_lock_minutes: 10,
            idle_suspend_minutes: 0,
            lock_before_sleep: true,
        }
    }
}

/// Sleep, restart and shut down.
#[cfg(not(target_os = "freebsd"))]
const POWER_COMMANDS: [&[&str]; 3] =
    [&["systemctl", "suspend"], &["systemctl", "reboot"], &["systemctl", "poweroff"]];

/// FreeBSD has no systemd: its own tools, which members of the `operator`
/// group may run.
#[cfg(target_os = "freebsd")]
const POWER_COMMANDS: [&[&str]; 3] = [&["zzz"], &["shutdown", "-r", "now"], &["shutdown", "-p", "now"]];

#[cfg(not(target_os = "freebsd"))]
fn logout_command() -> Vec<String> {
    ["loginctl", "terminate-session", "self"].map(String::from).to_vec()
}

/// Without logind, log out by ending the compositor, which started the
/// shell (candle-session then exits, and the console or display manager
/// takes over).
#[cfg(target_os = "freebsd")]
fn logout_command() -> Vec<String> {
    vec!["kill".to_owned(), "-TERM".to_owned(), std::os::unix::process::parent_id().to_string()]
}

/// The default terminal, in the order the compositor's `terminal` key
/// binding uses: the system's choice (xdg-terminal-exec, which takes the
/// command as is; x-terminal-emulator), then ones we know; all but the
/// first take `-e command`.
fn default_terminal() -> Vec<String> {
    let terminal = first_on_path(&[
        "xdg-terminal-exec",
        "x-terminal-emulator",
        "candle-terminal",
        "alacritty",
        "foot",
        "xterm",
    ]);
    if terminal == "xdg-terminal-exec" { vec![terminal] } else { vec![terminal, "-e".to_owned()] }
}

/// The first of these commands that is installed, else the first.
fn first_on_path(names: &[&str]) -> String {
    let path = std::env::var_os("PATH").unwrap_or_default();
    names
        .iter()
        .find(|name| std::env::split_paths(&path).any(|dir| dir.join(name).is_file()))
        .unwrap_or(&names[0])
        .to_string()
}

impl Config {
    pub fn path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(base.join("candle").join("shell.toml"))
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
        assert_eq!(config.shutdown_command, POWER_COMMANDS[2]);
    }

    #[test]
    fn example_parses() {
        let config: Config = toml::from_str(include_str!("../../resources/shell.example.toml")).unwrap();
        assert_eq!(config.wallpaper_mode, "fill");
        assert!(config.pinned.is_none());
    }
}
