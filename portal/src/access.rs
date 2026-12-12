//! "Allow this app to…?": the yes/no question xdg-desktop-portal asks
//! before granting an app something (a screenshot, for a sandboxed app),
//! shown by the app that answers `Access` (Candle Settings, by default,
//! as permissions are its business; see `handlers`):
//!
//! ```text
//! candle-settings --ask --title T --subtitle S --body B
//!                 [--grant-label L] [--deny-label L]
//! ```
//!
//! Exit 0 grants it; any other exit denies it.

use tracing::info;
use zbus::{ObjectServer, interface, zvariant::ObjectPath};

use crate::{
    handlers::handler,
    request::{CANCELLED, Options, Results, SUCCESS, option, run_dialog, value},
};

/// A choice in the dialog: id, label, options (id, label), default.
type Choice = (String, String, Vec<(String, String)>, String);

pub struct Access;

#[interface(name = "org.freedesktop.impl.portal.Access")]
impl Access {
    #[allow(clippy::too_many_arguments)]
    async fn access_dialog(
        &self,
        handle: ObjectPath<'_>,
        app_id: &str,
        _parent_window: &str,
        title: &str,
        subtitle: &str,
        body: &str,
        options: Options,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> (u32, Results) {
        info!(app_id, title, "Access question");
        let mut command = handler("Access");
        command.args(["--ask", "--title", title, "--subtitle", subtitle, "--body", body]);
        if let Some(label) = option::<String>(&options, "grant_label") {
            command.args(["--grant-label", &label]);
        }
        if let Some(label) = option::<String>(&options, "deny_label") {
            command.args(["--deny-label", &label]);
        }
        match run_dialog(server, &handle, command).await {
            Ok(Some(_)) => {
                // Extra choices are not shown; answer with their defaults.
                let choices: Vec<Choice> = option(&options, "choices").unwrap_or_default();
                let picked: Vec<(String, String)> =
                    choices.into_iter().map(|(id, _, _, default)| (id, default)).collect();
                (SUCCESS, Results::from([("choices".to_owned(), value(picked))]))
            }
            Ok(None) => (CANCELLED, Results::new()),
            Err(response) => (response, Results::new()),
        }
    }
}
