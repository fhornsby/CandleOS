//! Wallpaper, drawn by swaybg for now.

use std::{
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
};

use tracing::{info, warn};

static DEFAULT: &[u8] = include_bytes!("../../resources/wallpapers/lindos-default.jpg");
const DEFAULT_NAME: &str = "lindos-default.jpg";

/// The running swaybg; it is stopped when this is dropped, and dies with
/// the shell if the shell crashes.
pub struct Wallpaper(Option<Child>);

impl Wallpaper {
    pub fn start(configured: Option<&PathBuf>, mode: &str) -> Self {
        let Some(image) = resolve(configured) else {
            return Self(None);
        };
        let mut cmd = Command::new("swaybg");
        cmd.args(["--output", "*", "--mode", mode, "--image"])
            .arg(&image)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        // SAFETY: prctl is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        match cmd.spawn() {
            Ok(child) => {
                info!(image = %image.display(), "Started swaybg");
                Self(Some(child))
            }
            Err(err) => {
                warn!("Cannot start swaybg ({err}); install it for a wallpaper");
                Self(None)
            }
        }
    }
}

impl Drop for Wallpaper {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn resolve(configured: Option<&PathBuf>) -> Option<PathBuf> {
    if let Some(path) = configured {
        if path.exists() {
            return Some(path.clone());
        }
        warn!(path = %path.display(), "Configured wallpaper does not exist; using the default");
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    if let Some(installed) = data_dirs
        .split(':')
        .map(|dir| PathBuf::from(dir).join("backgrounds/lindos").join(DEFAULT_NAME))
        .find(|p| p.exists())
    {
        return Some(installed);
    }
    // Not installed (e.g. running from the build tree): use the copy built
    // into the binary.
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?
        .join("lindos");
    let path = cache.join(DEFAULT_NAME);
    let up_to_date = std::fs::metadata(&path).is_ok_and(|m| m.len() == DEFAULT.len() as u64);
    if !up_to_date {
        let written = std::fs::create_dir_all(&cache).and_then(|()| std::fs::write(&path, DEFAULT));
        if let Err(err) = written {
            warn!("Cannot write {}: {err}", path.display());
            return None;
        }
    }
    Some(path)
}
