//! Installed applications: discovery from `.desktop` files, icons,
//! launching, search, and matching running windows to their app.

use std::{
    collections::HashSet,
    hash::{DefaultHasher, Hash, Hasher},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::LazyLock,
};

use freedesktop_desktop_entry::{self as fde, DesktopEntry};
use tracing::{debug, warn};

static LOCALES: LazyLock<Vec<String>> = LazyLock::new(fde::get_languages_from_env);

#[derive(Debug, Clone)]
pub struct App {
    /// Desktop file ID without the `.desktop` suffix.
    pub id: String,
    pub name: String,
    pub comment: String,
    pub keywords: Vec<String>,
    pub icon: Option<PathBuf>,
    pub exec: Vec<String>,
    pub terminal: bool,
    pub wm_class: Option<String>,
}

impl App {
    fn from_entry(entry: &DesktopEntry, icon_theme: &str) -> Option<Self> {
        if entry.no_display() || entry.hidden() || entry.type_() != Some("Application") {
            return None;
        }
        if let Some(only) = entry.only_show_in()
            && !only.iter().any(|d| d.eq_ignore_ascii_case("Candle"))
        {
            return None;
        }
        if entry.not_show_in().is_some_and(|not| not.iter().any(|d| d.eq_ignore_ascii_case("Candle"))) {
            return None;
        }
        let exec = entry.parse_exec().ok().filter(|e| !e.is_empty())?;
        let name = entry.name(&LOCALES)?.to_string();
        Some(Self {
            id: entry.id().to_string(),
            comment: entry.comment(&LOCALES).map(|c| c.to_string()).unwrap_or_default(),
            keywords: entry
                .keywords(&LOCALES)
                .map(|k| k.iter().map(|s| s.to_lowercase()).collect())
                .unwrap_or_default(),
            icon: entry.icon().and_then(|icon| find_icon(icon, icon_theme)),
            exec,
            terminal: entry.terminal(),
            wm_class: entry.startup_wm_class().map(str::to_owned),
            name,
        })
    }

    /// A launcher file (`.desktop`) somewhere else, e.g. on the desktop.
    pub fn from_file(path: &Path, icon_theme: &str) -> Option<Self> {
        let entry = DesktopEntry::from_path(path, Some(&LOCALES)).ok()?;
        Self::from_entry(&entry, icon_theme)
    }

    /// Start the app detached from the shell (own session, no stdio).
    pub fn launch(&self, terminal: &[String]) {
        let mut argv: Vec<String> = Vec::new();
        if self.terminal {
            argv.extend(terminal.iter().cloned());
        }
        argv.extend(self.exec.iter().cloned());
        spawn(&argv);
    }

    /// Whether a window with this Wayland app_id / X11 class belongs here.
    pub fn matches_window(&self, app_id: &str) -> bool {
        if app_id.is_empty() {
            return false;
        }
        let eq = |a: &str| a.eq_ignore_ascii_case(app_id);
        if eq(&self.id) || self.wm_class.as_deref().is_some_and(eq) {
            return true;
        }
        // Reverse-DNS IDs: "org.gnome.Nautilus" vs app_id "nautilus".
        if self.id.rsplit('.').next().is_some_and(eq) {
            return true;
        }
        // Debian-style "debian-xterm" vs X11 class "XTerm".
        if self.id.rsplit('-').next().is_some_and(eq) {
            return true;
        }
        let binary = self.exec.first().and_then(|e| e.rsplit('/').next()).unwrap_or_default();
        eq(binary)
    }

    /// Search score: higher is better, `None` means no match.
    pub fn score(&self, query: &str) -> Option<u32> {
        let name = self.name.to_lowercase();
        if name == query {
            Some(100)
        } else if name.starts_with(query) {
            Some(80)
        } else if name.split_whitespace().any(|w| w.starts_with(query)) {
            Some(60)
        } else if name.contains(query) {
            Some(40)
        } else if self.keywords.iter().any(|k| k.starts_with(query)) {
            Some(30)
        } else if self.comment.to_lowercase().contains(query) || self.id.to_lowercase().contains(query) {
            Some(10)
        } else {
            None
        }
    }
}

pub fn icon_theme(configured: Option<&str>) -> String {
    configured
        .map(str::to_owned)
        .or_else(freedesktop_icons::default_theme_gtk)
        .unwrap_or_else(|| "Adwaita".to_owned())
}

/// Resolve an icon name (or absolute path) from a desktop file.
pub fn find_icon(icon: &str, theme: &str) -> Option<PathBuf> {
    if icon.starts_with('/') {
        let path = PathBuf::from(icon);
        return path.exists().then_some(path);
    }
    freedesktop_icons::lookup(icon)
        .with_size(96)
        .with_theme(theme)
        .with_cache()
        .find()
        .or_else(|| freedesktop_icons::lookup(icon).with_size(48).with_cache().find())
        .filter(|p| p.extension().is_some_and(|e| e == "svg" || e == "png"))
}

/// All visible applications, sorted by name, without duplicate IDs.
pub fn discover(icon_theme: &str) -> Vec<App> {
    // Entries come in XDG data dir order, so the first entry with an ID
    // wins: ~/.local/share/applications overrides /usr/share/applications,
    // and a hidden override hides the system entry.
    let mut seen = HashSet::new();
    let mut apps: Vec<App> = fde::desktop_entries(&LOCALES)
        .iter()
        .filter(|entry| seen.insert(entry.id().to_owned()))
        .filter_map(|entry| App::from_entry(entry, icon_theme))
        .collect();
    apps.sort_by_key(|a| a.name.to_lowercase());
    debug!(count = apps.len(), "Discovered applications");
    apps
}

/// Changes whenever a desktop file is added, removed or edited in any of
/// the application directories, so the menu can follow installs.
pub fn fingerprint() -> u64 {
    let mut hasher = DefaultHasher::new();
    for dir in fde::default_paths() {
        hash_dir(&dir, &mut hasher, 0);
    }
    hasher.finish()
}

fn hash_dir(dir: &Path, hasher: &mut DefaultHasher, depth: u32) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        // Follows symlinks, which Debian uses for some entries.
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        path.hash(hasher);
        meta.len().hash(hasher);
        meta.modified().ok().hash(hasher);
        if meta.is_dir() && depth < 4 {
            hash_dir(&path, hasher, depth + 1);
        }
    }
}

/// Default pins when the user has not configured any: the first installed
/// app of each kind.
pub fn default_pins(apps: &[App]) -> Vec<String> {
    const KINDS: &[&[&str]] = &[
        &[
            "io.github.fhornsby.Candle.Files",
            "org.gnome.Nautilus",
            "org.kde.dolphin",
            "thunar",
            "nemo",
            "pcmanfm",
        ],
        &["firefox", "org.mozilla.firefox", "firefox-esr", "chromium", "google-chrome", "brave-browser"],
        &["libreoffice-writer", "org.gnome.TextEditor", "org.kde.kate", "gedit"],
        &["libreoffice-calc"],
        &["io.github.fhornsby.Candle.Settings", "candle-settings", "org.gnome.Settings", "systemsettings"],
        &[
            "io.github.fhornsby.Candle.Terminal",
            "org.gnome.Console",
            "org.gnome.Terminal",
            "org.kde.konsole",
            "foot",
            "kitty",
            "alacritty",
            "debian-xterm",
            "xterm",
        ],
    ];
    KINDS
        .iter()
        .filter_map(|ids| ids.iter().find(|id| apps.iter().any(|a| a.id == **id)))
        .map(|id| id.to_string())
        .collect()
}

/// Start a command detached from the shell.
pub fn spawn(argv: &[String]) {
    let Some((program, args)) = argv.split_first() else {
        return;
    };
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    match cmd.spawn() {
        Ok(mut child) => {
            let _ = std::thread::Builder::new().name("reaper".into()).spawn(move || child.wait());
        }
        Err(err) => warn!(?argv, "Failed to launch: {err}"),
    }
}

/// File managers to open folders with when none is the default, best first.
const FILE_MANAGERS: &[&str] =
    &["candle-files", "nautilus", "nemo", "thunar", "pcmanfm-qt", "pcmanfm", "dolphin"];

/// Open a folder or file with the default application.
///
/// For a folder with no default app, xdg-open falls back to the web
/// browser, which shows the folder as a page; open it in a file manager
/// instead. Runs on a thread, as asking xdg-mime takes a moment.
pub fn open_path(path: PathBuf) {
    std::thread::spawn(move || {
        let target = path.to_string_lossy().into_owned();
        if path.is_dir() && !has_default("inode/directory") {
            let search = std::env::var_os("PATH").unwrap_or_default();
            let manager = FILE_MANAGERS
                .iter()
                .find(|name| std::env::split_paths(&search).any(|dir| dir.join(name).is_file()));
            if let Some(manager) = manager {
                debug!(manager, "No default app for folders");
                spawn(&[(*manager).to_owned(), target]);
                return;
            }
        }
        spawn(&["xdg-open".to_owned(), target]);
    });
}

/// Whether an installed app is the default for `mime` (in mimeapps.list).
fn has_default(mime: &str) -> bool {
    Command::new("xdg-mime")
        .args(["query", "default", mime])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|out| out.status.success() && !String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

pub fn user_dir(name: &str) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"));
    // XDG user dirs are configured in ~/.config/user-dirs.dirs.
    let key = format!("XDG_{}_DIR", name.to_uppercase());
    let configured = std::fs::read_to_string(home.join(".config/user-dirs.dirs")).ok().and_then(|text| {
        text.lines().find_map(|line| {
            let value = line.strip_prefix(&key)?.strip_prefix('=')?.trim().trim_matches('"');
            Some(PathBuf::from(value.replace("$HOME", &home.to_string_lossy())))
        })
    });
    configured.unwrap_or_else(|| home.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(id: &str, name: &str, exec: &str) -> App {
        App {
            id: id.into(),
            name: name.into(),
            comment: String::new(),
            keywords: vec!["office".into()],
            icon: None,
            exec: vec![exec.into()],
            terminal: false,
            wm_class: None,
        }
    }

    #[test]
    fn window_matching() {
        assert!(app("org.gnome.Nautilus", "Files", "nautilus").matches_window("org.gnome.Nautilus"));
        assert!(app("org.gnome.Nautilus", "Files", "nautilus").matches_window("nautilus"));
        assert!(app("debian-xterm", "XTerm", "xterm").matches_window("XTerm"));
        assert!(app("firefox", "Firefox", "/usr/bin/firefox").matches_window("firefox"));
        assert!(!app("firefox", "Firefox", "firefox").matches_window(""));
        assert!(!app("firefox", "Firefox", "firefox").matches_window("chromium"));
    }

    #[test]
    fn search_ranking() {
        let writer = app("libreoffice-writer", "LibreOffice Writer", "lowriter");
        assert_eq!(writer.score("libreoffice writer"), Some(100));
        assert_eq!(writer.score("libre"), Some(80));
        assert_eq!(writer.score("writer"), Some(60));
        assert_eq!(writer.score("office"), Some(40));
        assert_eq!(writer.score("zzz"), None);
    }
}
