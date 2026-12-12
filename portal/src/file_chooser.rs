//! Open and Save dialogs, shown by the app that answers `FileChooser`
//! (Dossier, by default; see `handlers`):
//!
//! ```text
//! dossier --pick open|save|folder [--title T] [--accept-label L] [--multiple]
//!         [--folder DIR] [--name NAME] [--filter 'Label|*.png|*.jpg']…
//!         [--current-filter N]
//! ```
//!
//! It prints each path chosen on a line of its own, and `#filter N` for
//! the filter it ended on, and exits 0; any other exit is a cancel.

use std::{collections::HashMap, sync::OnceLock};

use tracing::info;
use zbus::{
    ObjectServer, interface,
    zvariant::{ObjectPath, OwnedValue},
};

use crate::{
    handlers::handler,
    request::{
        CANCELLED, FAILED, Options, Results, SUCCESS, file_uri, option, path_option, run_dialog, value,
    },
};

/// A filter as apps send it: a name and (0 = glob, 1 = MIME type) patterns.
type Filter = (String, Vec<(u32, String)>);
/// A choice (a combo box or check box in the dialog): id, label, options
/// (id, label) and the default.
type Choice = (String, String, Vec<(String, String)>, String);

pub struct FileChooser;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Open,
    Save,
    Folder,
}

#[interface(name = "org.freedesktop.impl.portal.FileChooser")]
impl FileChooser {
    async fn open_file(
        &self,
        handle: ObjectPath<'_>,
        app_id: &str,
        _parent_window: &str,
        title: &str,
        options: Options,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> (u32, Results) {
        let mode = if option(&options, "directory").unwrap_or(false) { Mode::Folder } else { Mode::Open };
        info!(app_id, title, "Open dialog");
        let folder = path_option(&options, "current_folder");
        choose(server, &handle, mode, title, &options, folder, None).await
    }

    async fn save_file(
        &self,
        handle: ObjectPath<'_>,
        app_id: &str,
        _parent_window: &str,
        title: &str,
        options: Options,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> (u32, Results) {
        info!(app_id, title, "Save dialog");
        let current_file = path_option(&options, "current_file");
        let mut folder = path_option(&options, "current_folder");
        let mut name = option::<String>(&options, "current_name");
        // An existing file to save over: start in its folder, with its name.
        if let Some(file) = current_file.as_deref().map(std::path::Path::new) {
            folder = folder.or_else(|| file.parent().map(|p| p.to_string_lossy().into_owned()));
            name = name.or_else(|| file.file_name().map(|n| n.to_string_lossy().into_owned()));
        }
        choose(server, &handle, Mode::Save, title, &options, folder, name).await
    }

    /// Several files at once ("Save all attachments"): pick a folder; the
    /// files keep their names.
    async fn save_files(
        &self,
        handle: ObjectPath<'_>,
        app_id: &str,
        _parent_window: &str,
        title: &str,
        options: Options,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> (u32, Results) {
        info!(app_id, title, "Save files dialog");
        let folder = path_option(&options, "current_folder");
        let (response, mut results) =
            choose(server, &handle, Mode::Folder, title, &options, folder, None).await;
        if response != SUCCESS {
            return (response, results);
        }
        let chosen: Vec<String> = results.remove("uris").and_then(|v| v.try_into().ok()).unwrap_or_default();
        let Some(folder) = chosen.first() else {
            return (FAILED, Results::new());
        };
        let files: Vec<Vec<u8>> = option(&options, "files").unwrap_or_default();
        let uris: Vec<String> = files
            .iter()
            .map(|f| {
                let name = String::from_utf8_lossy(f.strip_suffix(&[0]).unwrap_or(f)).into_owned();
                format!("{}/{}", folder.trim_end_matches('/'), file_uri(&name).trim_start_matches("file://"))
            })
            .collect();
        results.insert("uris".into(), value(uris));
        (SUCCESS, results)
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        4
    }
}

async fn choose(
    server: &ObjectServer,
    handle: &ObjectPath<'_>,
    mode: Mode,
    title: &str,
    options: &Options,
    folder: Option<String>,
    name: Option<String>,
) -> (u32, Results) {
    let mut filters: Vec<Filter> = option(options, "filters").unwrap_or_default();
    let current: Option<Filter> = option(options, "current_filter");
    let current_index = match &current {
        Some(filter) => match filters.iter().position(|f| f == filter) {
            Some(index) => index,
            None => {
                filters.push(filter.clone());
                filters.len() - 1
            }
        },
        None => 0,
    };

    let mut command = handler("FileChooser");
    command.arg("--pick").arg(match mode {
        Mode::Open => "open",
        Mode::Save => "save",
        Mode::Folder => "folder",
    });
    if !title.is_empty() {
        command.args(["--title", title]);
    }
    if let Some(label) = option::<String>(options, "accept_label") {
        command.args(["--accept-label", &label]);
    }
    if mode == Mode::Open && option(options, "multiple").unwrap_or(false) {
        command.arg("--multiple");
    }
    if let Some(folder) = folder {
        command.args(["--folder", &folder]);
    }
    if let Some(name) = name {
        command.args(["--name", &name]);
    }
    for (label, patterns) in &filters {
        let globs: Vec<String> = patterns.iter().flat_map(|(kind, pattern)| globs(*kind, pattern)).collect();
        let globs = if globs.is_empty() { "*".to_owned() } else { globs.join("|") };
        command.args(["--filter", &format!("{}|{globs}", label.replace('|', "/"))]);
    }
    if !filters.is_empty() {
        command.args(["--current-filter", &current_index.to_string()]);
    }

    let output = match run_dialog(server, handle, command).await {
        Ok(Some(output)) => output,
        Ok(None) => return (CANCELLED, Results::new()),
        Err(response) => return (response, Results::new()),
    };
    let mut uris = Vec::new();
    let mut chosen_filter = current_index;
    for line in output.lines() {
        if let Some(index) = line.strip_prefix("#filter ") {
            chosen_filter = index.trim().parse().unwrap_or(current_index);
        } else if line.starts_with('/') {
            uris.push(file_uri(line));
        }
    }
    if uris.is_empty() {
        return (CANCELLED, Results::new());
    }

    let mut results: HashMap<String, OwnedValue> = HashMap::new();
    results.insert("uris".into(), value(uris));
    results.insert("writable".into(), value(true));
    if let Some(filter) = filters.get(chosen_filter) {
        results.insert("current_filter".into(), value(filter.clone()));
    }
    // The dialog shows no extra choices; answer with their defaults.
    let choices: Vec<Choice> = option(options, "choices").unwrap_or_default();
    if !choices.is_empty() {
        let picked: Vec<(String, String)> =
            choices.into_iter().map(|(id, _, _, default)| (id, default)).collect();
        results.insert("choices".into(), value(picked));
    }
    (SUCCESS, results)
}

/// Glob patterns for a filter pattern: as is, or a MIME type's file name
/// patterns from the shared MIME database (`image/*` covers all images).
fn globs(kind: u32, pattern: &str) -> Vec<String> {
    if kind == 0 {
        return vec![pattern.to_owned()];
    }
    let prefix = pattern.strip_suffix('*');
    mime_globs()
        .iter()
        .filter(|(mime, _)| match prefix {
            Some(prefix) => mime.starts_with(prefix),
            None => mime == pattern,
        })
        .map(|(_, glob)| glob.clone())
        .collect()
}

/// (MIME type, glob) pairs from every `mime/globs2`.
fn mime_globs() -> &'static [(String, String)] {
    static GLOBS: OnceLock<Vec<(String, String)>> = OnceLock::new();
    GLOBS.get_or_init(|| {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default();
        let data_home = std::env::var_os("XDG_DATA_HOME")
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".local/share"));
        let data_dirs =
            std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
        let dirs = std::iter::once(data_home).chain(data_dirs.split(':').map(std::path::PathBuf::from));
        let mut globs = Vec::new();
        for dir in dirs {
            let Ok(text) = std::fs::read_to_string(dir.join("mime/globs2")) else { continue };
            // weight:type:glob[:flags]
            for line in text.lines().filter(|l| !l.starts_with('#')) {
                let mut parts = line.split(':');
                if let (Some(_), Some(mime), Some(glob)) = (parts.next(), parts.next(), parts.next()) {
                    globs.push((mime.to_owned(), glob.to_owned()));
                }
            }
        }
        globs
    })
}
