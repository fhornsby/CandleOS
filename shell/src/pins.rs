//! The apps pinned to the taskbar, in order: what the user set up with
//! "Pin to taskbar" and by dragging. Kept in
//! `~/.config/candle/taskbar.toml`, separate from `shell.toml` so the shell
//! can rewrite it without touching the user's own config file.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tracing::warn;

#[derive(Debug, Default, Serialize, Deserialize)]
struct TaskbarFile {
    /// Desktop file IDs, left to right.
    pinned: Vec<String>,
}

fn path() -> Option<PathBuf> {
    crate::config::Config::path().map(|p| p.with_file_name("taskbar.toml"))
}

/// The saved pins, if the user has changed them since installing.
pub fn load() -> Option<Vec<String>> {
    let path = path()?;
    let text = std::fs::read_to_string(&path).ok()?;
    match toml::from_str::<TaskbarFile>(&text) {
        Ok(file) => Some(file.pinned),
        Err(err) => {
            warn!("Invalid {}: {err}", path.display());
            None
        }
    }
}

pub fn save(pinned: &[String]) {
    let Some(path) = path() else {
        return;
    };
    let file = TaskbarFile { pinned: pinned.to_vec() };
    let result = toml::to_string(&file).map_err(|e| e.to_string()).and_then(|text| {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let text = format!("# The taskbar's pinned apps; Candle rewrites this file.\n{text}");
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
    });
    if let Err(err) = result {
        warn!("Cannot save {}: {err}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::TaskbarFile;

    #[test]
    fn round_trip() {
        let file = TaskbarFile { pinned: vec!["firefox".into(), "io.github.fhornsby.Candle.Files".into()] };
        let text = toml::to_string(&file).unwrap();
        let back: TaskbarFile = toml::from_str(&text).unwrap();
        assert_eq!(back.pinned, file.pinned);
    }
}
