//! Desktop settings that settings apps change: `~/.config/candle/settings.toml`.
//!
//! The hand-written config files (`shell.toml`, `compositor.toml`) are the
//! user's; this one is written by tools such as Candle Settings, and wins
//! over them. Candle watches it and applies changes straight away:
//!
//! ```toml
//! wallpaper = "/home/me/Pictures/beach.jpg"
//! wallpaper-mode = "fill"   # fill, fit, stretch or center
//! translucency = true       # blur and see-through panels
//! ```
//!
//! Unknown keys are ignored, so tools can share the file.

use std::{
    path::PathBuf,
    time::{Duration, SystemTime},
};

use iced::{
    Subscription,
    futures::{SinkExt, channel::mpsc},
};
use serde::Deserialize;
use tracing::warn;

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct DesktopSettings {
    pub wallpaper: Option<PathBuf>,
    pub wallpaper_mode: Option<String>,
    pub translucency: Option<bool>,
}

impl DesktopSettings {
    pub fn translucent(&self) -> bool {
        self.translucency.unwrap_or(true)
    }
}

pub fn path() -> Option<PathBuf> {
    crate::config::Config::path().map(|p| p.with_file_name("settings.toml"))
}

pub fn load() -> DesktopSettings {
    let Some(path) = path() else {
        return DesktopSettings::default();
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).unwrap_or_else(|err| {
            warn!("Invalid {}: {err}", path.display());
            DesktopSettings::default()
        }),
        Err(_) => DesktopSettings::default(),
    }
}

fn modified() -> Option<SystemTime> {
    std::fs::metadata(path()?).and_then(|m| m.modified()).ok()
}

/// The settings each time the file changes (checked every second).
pub fn subscription() -> Subscription<DesktopSettings> {
    Subscription::run(|| {
        iced::stream::channel(4, async |mut output: mpsc::Sender<DesktopSettings>| {
            let mut last = modified();
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let now = modified();
                if now != last {
                    last = now;
                    if output.send(load()).await.is_err() {
                        break;
                    }
                }
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::DesktopSettings;

    #[test]
    fn parses() {
        let s: DesktopSettings = toml::from_str(
            "wallpaper = \"/a/b.jpg\"\nwallpaper-mode = \"fit\"\ntranslucency = false\nother-tool = 3\n",
        )
        .unwrap();
        assert_eq!(s.wallpaper.as_deref(), Some(std::path::Path::new("/a/b.jpg")));
        assert_eq!(s.wallpaper_mode.as_deref(), Some("fit"));
        assert!(!s.translucent());
        assert!(DesktopSettings::default().translucent());
    }
}
