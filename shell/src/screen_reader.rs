//! The screen reader: Orca, started and stopped by the shell.
//!
//! The switch is GNOME's `screen-reader-enabled` setting
//! (`org.gnome.desktop.a11y.applications`), the one the accessibility bus
//! (at-spi2-core) and the toolkits already follow: Candle Settings and
//! Super+Alt+S (`candle-shell screen-reader`) flip it, and the shell runs
//! Orca while it is on. Orca reads apps through AT-SPI and takes its keys
//! through the compositor's keyboard monitor (`compositor/src/a11y.rs`).

use std::process::{Child, Command as StdCommand, Stdio};

use iced::{
    Subscription,
    futures::{SinkExt, channel::mpsc},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
};
use tracing::{debug, info, warn};

const SCHEMA: &str = "org.gnome.desktop.a11y.applications";
const KEY: &str = "screen-reader-enabled";

async fn get() -> Option<bool> {
    let output = Command::new("gsettings").args(["get", SCHEMA, KEY]).output().await.ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim() == "true")
}

/// Whether the screen reader should be on, as it changes; nothing when the
/// setting can't be read (no gsettings or schema).
pub fn subscription() -> Subscription<bool> {
    Subscription::run(|| {
        iced::stream::channel(4, async |mut output: mpsc::Sender<bool>| {
            let Some(initial) = get().await else {
                debug!("No screen reader setting");
                return;
            };
            let _ = output.send(initial).await;
            let child = Command::new("gsettings")
                .args(["monitor", SCHEMA, KEY])
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn();
            let mut child = match child {
                Ok(child) => child,
                Err(err) => {
                    warn!("Cannot follow the screen reader setting: {err}");
                    return;
                }
            };
            let Some(stdout) = child.stdout.take() else {
                return;
            };
            // Lines look like "screen-reader-enabled: true".
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if output.send(line.trim_end().ends_with("true")).await.is_err() {
                    break;
                }
            }
        })
    })
}

/// Turn the screen reader on or off (Super+Alt+S).
pub async fn toggle() {
    let on = !get().await.unwrap_or(false);
    if !on {
        // Orca says nothing as it stops; say it for it.
        say("Screen reader off");
    }
    match Command::new("gsettings")
        .args(["set", SCHEMA, KEY, if on { "true" } else { "false" }])
        .status()
        .await
    {
        Ok(status) if status.success() => {}
        Ok(status) => warn!("gsettings set {KEY} failed: {status}"),
        Err(err) => warn!("gsettings: {err}"),
    }
}

/// Tell the accessibility bus whether assistive technology is in use
/// (`org.a11y.Status.IsEnabled`), as GNOME does when its screen reader
/// starts: toolkits that wait for it (AccessKit, in the shell's own
/// surfaces) start describing themselves.
pub async fn set_accessibility(on: bool) {
    let result = async {
        let connection = zbus::Connection::session().await?;
        let status =
            zbus::Proxy::new(&connection, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Status").await?;
        status.set_property("IsEnabled", on).await.map_err(zbus::Error::from)
    }
    .await;
    if let Err(err) = result {
        warn!("Cannot tell the accessibility bus: {err}");
    }
}

/// Speak a line through speech-dispatcher, if it is there.
fn say(text: &str) {
    let _ = StdCommand::new("spd-say")
        .args(["--wait", text])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// The Orca the shell started.
#[derive(Default)]
pub struct ScreenReader {
    orca: Option<Child>,
}

impl ScreenReader {
    /// Whether the Orca it started is still running.
    pub fn is_on(&mut self) -> bool {
        self.orca.as_mut().is_some_and(|child| child.try_wait().ok().flatten().is_none())
    }

    pub fn set(&mut self, on: bool) {
        // Orca quit or crashed by itself: start afresh.
        if let Some(child) = &mut self.orca
            && child.try_wait().ok().flatten().is_some()
        {
            self.orca = None;
        }
        match (on, self.orca.is_some()) {
            (true, false) => {
                // --replace takes over from an Orca already running (one
                // started by hand, or left from a crashed shell).
                match StdCommand::new("orca").arg("--replace").stdin(Stdio::null()).spawn() {
                    Ok(child) => {
                        info!(pid = child.id(), "Screen reader on");
                        self.orca = Some(child);
                    }
                    Err(err) => {
                        warn!("Cannot start the screen reader (orca): {err}");
                        say("The screen reader, Orca, is not installed");
                    }
                }
            }
            (false, true) => {
                if let Some(mut child) = self.orca.take() {
                    info!("Screen reader off");
                    // SAFETY: kill with a pid we own and have not yet reaped.
                    unsafe {
                        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
                    }
                    // Orca shuts down on SIGTERM, but can miss it while still
                    // starting up: make sure after a few seconds.
                    std::thread::spawn(move || {
                        for _ in 0..30 {
                            if child.try_wait().ok().flatten().is_some() {
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(100));
                        }
                        warn!("The screen reader did not stop; ending it");
                        let _ = child.kill();
                        let _ = child.wait();
                    });
                }
            }
            _ => {}
        }
    }
}

impl Drop for ScreenReader {
    fn drop(&mut self) {
        self.set(false);
    }
}
