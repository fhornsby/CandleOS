//! "Open with…", shown by the app that answers `AppChooser` (Dossier, by
//! default; see `handlers`):
//!
//! ```text
//! dossier --choose-app --choices 'org.a.App org.b.App' [--name FILE]
//!         [--last-choice ID]
//! ```
//!
//! It prints the chosen app's id (its desktop file's name without
//! `.desktop`) and exits 0; any other exit is a cancel.

use tracing::info;
use zbus::{ObjectServer, interface, zvariant::ObjectPath};

use crate::{
    handlers::handler,
    request::{CANCELLED, Options, Results, SUCCESS, option, run_dialog, value},
};

pub struct AppChooser;

#[interface(name = "org.freedesktop.impl.portal.AppChooser")]
impl AppChooser {
    async fn choose_application(
        &self,
        handle: ObjectPath<'_>,
        app_id: &str,
        _parent_window: &str,
        choices: Vec<String>,
        options: Options,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> (u32, Results) {
        info!(app_id, ?choices, "App chooser");
        let mut command = handler("AppChooser");
        command.args(["--choose-app", "--choices", &choices.join(" ")]);
        let name = option::<String>(&options, "filename").or_else(|| option(&options, "uri"));
        if let Some(name) = name {
            command.args(["--name", &name]);
        }
        if let Some(last) = option::<String>(&options, "last_choice") {
            command.args(["--last-choice", &last]);
        }
        match run_dialog(server, &handle, command).await {
            Ok(Some(output)) => match output.lines().next().map(str::trim).filter(|id| !id.is_empty()) {
                Some(choice) => (SUCCESS, Results::from([("choice".to_owned(), value(choice.to_owned()))])),
                None => (CANCELLED, Results::new()),
            },
            Ok(None) => (CANCELLED, Results::new()),
            Err(response) => (response, Results::new()),
        }
    }

    /// New apps were installed while the dialog was open; it keeps its list.
    async fn update_choices(&self, _handle: ObjectPath<'_>, _choices: Vec<String>) {}

    #[zbus(property)]
    fn version(&self) -> u32 {
        2
    }
}
