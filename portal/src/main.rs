//! The Candle portal backend (`org.freedesktop.impl.portal.desktop.candle`).
//!
//! xdg-desktop-portal is the standard place apps (GTK, Qt, Avalonia,
//! Electron, Flatpaks and snaps) ask the desktop for things: the colour
//! scheme, an Open or Save dialog, a screenshot. It passes each request on to
//! a backend; this is the Candle one, replacing xdg-desktop-portal-gtk:
//!
//! * Settings: dark mode, the accent colour and the GNOME desktop settings
//!   apps read (fonts, icon and cursor themes), live.
//! * FileChooser: the Open and Save dialog, from Dossier.
//! * AppChooser: "Open with…", also from Dossier.
//! * Screenshot: a picture of the screen, taken by the compositor.
//! * ScreenCast: screen sharing, a PipeWire stream from the compositor of
//!   whatever the user picks.
//! * Access: "Allow this app to…?" questions the portal asks for some
//!   requests, from Candle Settings.
//!
//! The dialogs are the apps' own: each app says in its desktop file which
//! requests it answers, and the portal hands them over (see `handlers`).
//!
//! Started by D-Bus activation when an app first needs it.

mod access;
mod app_chooser;
mod file_chooser;
mod handlers;
mod request;
mod screencast;
mod screenshot;
mod settings;

use tracing::info;

const NAME: &str = "org.freedesktop.impl.portal.desktop.candle";
pub const PATH: &str = "/org/freedesktop/portal/desktop";

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("CANDLE_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    if std::env::args().any(|a| a == "--version") {
        println!("candle-portal {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let settings = settings::Settings::load().await;
    let store = settings.store();
    let screencast = screencast::ScreenCast::default();
    let screencast_watch = screencast.watch_later();
    // Serve everything before taking the name, so no call finds us half ready.
    let connection = zbus::connection::Builder::session()?
        .serve_at(PATH, settings)?
        .serve_at(PATH, file_chooser::FileChooser)?
        .serve_at(PATH, app_chooser::AppChooser)?
        .serve_at(PATH, screenshot::Screenshot)?
        .serve_at(PATH, screencast)?
        .serve_at(PATH, access::Access)?
        .name(NAME)?
        .build()
        .await?;
    info!("Candle portal ready");
    tokio::spawn(settings::watch(connection.clone(), store));
    tokio::spawn(screencast_watch(connection.clone()));
    // Serve until the session's bus goes away (logging out).
    let dbus = zbus::fdo::DBusProxy::new(&connection).await?;
    while dbus.get_id().await.is_ok() {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    }
    info!("The session bus is gone");
    Ok(())
}
