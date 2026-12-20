//! Which app answers which request.
//!
//! The portal shows no windows of its own: each request goes to the app it
//! belongs to, which shows the dialog and prints the answer. An app says
//! which requests it answers in its desktop file:
//!
//! ```ini
//! [Desktop Entry]
//! Name=Files
//! Exec=dossier %U
//! X-Candle-Portal=FileChooser;AppChooser;
//! ```
//!
//! The names are the portal interfaces' last part
//! (`org.freedesktop.impl.portal.FileChooser` is `FileChooser`). The program
//! is the desktop file's `TryExec`, or else the first word of its `Exec`; it
//! is run with the request's own arguments (see each interface's module).
//! Desktop files in `~/.local/share/applications` come first, so a person can
//! hand a request to another app; then the system's, in `XDG_DATA_DIRS`
//! order. With none, the Candle app that answers it by default does
//! (`DEFAULTS`).
//!
//! `CANDLE_PORTAL_<INTERFACE>` (`CANDLE_PORTAL_FILECHOOSER=…`) runs a given
//! program instead, and `CANDLE_PORTAL_PICKER` one for every request: for
//! testing.

use std::path::{Path, PathBuf};

use tokio::process::Command;
use tracing::{debug, info};

/// The desktop file key listing the requests an app answers.
const KEY: &str = "X-Candle-Portal";

/// The Candle app that answers each request when no desktop file says.
const DEFAULTS: &[(&str, &str)] =
    &[("FileChooser", "dossier"), ("AppChooser", "dossier"), ("Access", "candle-settings")];

/// The command that answers `interface` requests, ready for its arguments.
pub fn handler(interface: &str) -> Command {
    let program = program_for(interface);
    info!(interface, program = %program.display(), "Handing the request to");
    Command::new(program)
}

fn program_for(interface: &str) -> PathBuf {
    let own = format!("CANDLE_PORTAL_{}", interface.to_ascii_uppercase());
    for var in [own.as_str(), "CANDLE_PORTAL_PICKER"] {
        if let Some(program) = std::env::var_os(var).filter(|p| !p.is_empty()) {
            return program.into();
        }
    }
    if let Some(program) = declared(interface, &application_dirs()) {
        return program;
    }
    let fallback =
        DEFAULTS.iter().find(|(name, _)| *name == interface).map_or("dossier", |(_, program)| program);
    PathBuf::from(fallback)
}

/// `applications` folders, the person's first.
fn application_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".local/share"));
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    std::iter::once(data_home)
        .chain(data_dirs.split(':').filter(|d| d.starts_with('/')).map(PathBuf::from))
        .map(|dir| dir.join("applications"))
        .collect()
}

/// The program of the first desktop file in `dirs` that answers
/// `interface` and is installed. A desktop file ID found in an earlier
/// folder hides the same ID later on, as for launching.
fn declared(interface: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "desktop"))
            .collect();
        files.sort();
        for file in files {
            let Some(id) = file.file_name().map(|n| n.to_owned()) else { continue };
            if !seen.insert(id) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else { continue };
            let Some(entry) = Entry::parse(&text) else { continue };
            if !entry.answers.iter().any(|a| a == interface) {
                continue;
            }
            match entry.program.and_then(|p| installed(&p)) {
                Some(program) => {
                    debug!(file = %file.display(), interface, "Declared by");
                    return Some(program);
                }
                None => {
                    debug!(file = %file.display(), "Declares {interface}, but its program is not installed")
                }
            }
        }
    }
    None
}

/// What a desktop file says about the portal.
#[derive(Debug, Default, PartialEq)]
struct Entry {
    answers: Vec<String>,
    program: Option<String>,
}

impl Entry {
    /// The `[Desktop Entry]` group's portal key and program; `None` for an
    /// entry that is hidden or not an application.
    fn parse(text: &str) -> Option<Entry> {
        let mut in_entry = false;
        let mut entry = Entry::default();
        let (mut exec, mut try_exec) = (None, None);
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                in_entry = line == "[Desktop Entry]";
                continue;
            }
            if !in_entry || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else { continue };
            let value = value.trim();
            match key.trim() {
                KEY => {
                    entry.answers =
                        value.split(';').map(str::trim).filter(|s| !s.is_empty()).map(Into::into).collect()
                }
                "Exec" => exec = first_word(value),
                "TryExec" => try_exec = Some(value.to_owned()).filter(|v| !v.is_empty()),
                "Hidden" if value == "true" => return None,
                "Type" if value != "Application" => return None,
                _ => {}
            }
        }
        entry.program = try_exec.or(exec);
        Some(entry)
    }
}

/// The program an `Exec` line runs: its first word, unquoted.
fn first_word(exec: &str) -> Option<String> {
    let exec = exec.trim_start();
    let word = match exec.strip_prefix('"') {
        Some(rest) => rest.split('"').next()?.replace("\\\\", "\\"),
        None => exec.split_whitespace().next()?.to_owned(),
    };
    (!word.is_empty()).then_some(word)
}

/// `program`'s full path if it is there to run: as given, or found on `PATH`.
fn installed(program: &str) -> Option<PathBuf> {
    let runnable = |p: &Path| {
        use std::os::unix::fs::PermissionsExt;
        p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    let path = Path::new(program);
    if path.is_absolute() {
        return runnable(path).then(|| path.to_owned());
    }
    let search = std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    std::env::split_paths(&search).map(|dir| dir.join(program)).find(|p| runnable(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_portal_key_and_program() {
        let entry = Entry::parse(
            "[Desktop Entry]\nType=Application\nName=Files\nExec=dossier %U\nX-Candle-Portal=FileChooser; AppChooser;\n\
             [Desktop Action new]\nExec=other\nX-Candle-Portal=Access\n",
        )
        .unwrap();
        assert_eq!(entry.answers, ["FileChooser", "AppChooser"]);
        assert_eq!(entry.program.as_deref(), Some("dossier"));
    }

    #[test]
    fn try_exec_wins_and_quotes_are_taken_off() {
        let entry = Entry::parse("[Desktop Entry]\nExec=\"/opt/My App/run\" --x\n").unwrap();
        assert_eq!(entry.program.as_deref(), Some("/opt/My App/run"));
        let entry = Entry::parse("[Desktop Entry]\nExec=run %f\nTryExec=/usr/bin/real\n").unwrap();
        assert_eq!(entry.program.as_deref(), Some("/usr/bin/real"));
    }

    #[test]
    fn hidden_entries_answer_nothing() {
        assert_eq!(Entry::parse("[Desktop Entry]\nHidden=true\nX-Candle-Portal=FileChooser\n"), None);
        assert_eq!(Entry::parse("[Desktop Entry]\nType=Link\nX-Candle-Portal=FileChooser\n"), None);
    }

    #[test]
    fn the_persons_own_desktop_file_comes_first() {
        let root = std::env::temp_dir().join(format!("candle-portal-handlers-{}", std::process::id()));
        let (mine, system) = (root.join("home"), root.join("system"));
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::create_dir_all(&system).unwrap();
        // /bin/sh and /bin/ls are on every system the tests run on: FreeBSD has no /bin/true.
        std::fs::write(
            system.join("a.desktop"),
            "[Desktop Entry]\nExec=/bin/sh\nX-Candle-Portal=FileChooser;\n",
        )
        .unwrap();
        std::fs::write(
            mine.join("b.desktop"),
            "[Desktop Entry]\nExec=/bin/ls\nX-Candle-Portal=FileChooser;\n",
        )
        .unwrap();
        // Not installed: passed over.
        std::fs::write(
            mine.join("a0.desktop"),
            "[Desktop Entry]\nExec=/nowhere/x\nX-Candle-Portal=FileChooser;\n",
        )
        .unwrap();
        let dirs = [mine.clone(), system.clone()];
        assert_eq!(declared("FileChooser", &dirs), Some(PathBuf::from("/bin/ls")));
        assert_eq!(declared("Access", &dirs), None);
        // The same ID in the person's folder hides the system's.
        std::fs::write(mine.join("a.desktop"), "[Desktop Entry]\nExec=/bin/sh\n").unwrap();
        std::fs::remove_file(mine.join("b.desktop")).unwrap();
        assert_eq!(declared("FileChooser", &dirs), None);
        std::fs::remove_dir_all(root).unwrap();
    }
}
