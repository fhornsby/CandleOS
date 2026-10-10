//! The Lindos portal backend (`org.freedesktop.impl.portal.desktop.lindos`).
//!
//! xdg-desktop-portal is the standard place apps (GTK, Qt, Avalonia,
//! Electron, Flatpaks and snaps) ask the desktop for things: the colour
//! scheme, an Open or Save dialog, a screenshot. It passes each request on to
//! a backend; this is the Lindos one, replacing xdg-desktop-portal-gtk:
//!
//! * Settings: dark mode, the accent colour and the GNOME desktop settings
//!   apps read (fonts, icon and cursor themes), live.
//! * FileChooser: Laurel Files as the Open and Save dialog.
//! * AppChooser: "Open with…", also from Laurel Files.
//! * Screenshot: a picture of the screen, taken by the compositor.
//! * Access: "Allow this app to…?" questions the portal asks for some
//!   requests.
//!
//! Started by D-Bus activation when an app first needs it.

mod access;
mod app_chooser;
mod file_chooser;
mod request;
mod screenshot;
mod settings;

use tracing::info;

const NAME: &str = "org.freedesktop.impl.portal.desktop.lindos";
pub const PATH: &str = "/org/freedesktop/portal/desktop";

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("LINDOS_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    if std::env::args().any(|a| a == "--version") {
        println!("lindos-portal {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let settings = settings::Settings::load().await;
    let store = settings.store();
    // Serve everything before taking the name, so no call finds us half ready.
    let connection = zbus::connection::Builder::session()?
        .serve_at(PATH, settings)?
        .serve_at(PATH, file_chooser::FileChooser)?
        .serve_at(PATH, app_chooser::AppChooser)?
        .serve_at(PATH, screenshot::Screenshot)?
        .serve_at(PATH, access::Access)?
        .name(NAME)?
        .build()
        .await?;
    info!("Lindos portal ready");
    tokio::spawn(settings::watch(connection.clone(), store));
    // Serve until the session's bus goes away (logging out).
    let dbus = zbus::fdo::DBusProxy::new(&connection).await?;
    while dbus.get_id().await.is_ok() {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    }
    info!("The session bus is gone");
    Ok(())
}
