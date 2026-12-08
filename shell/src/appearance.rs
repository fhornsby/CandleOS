//! Light and dark mode: GNOME's `color-scheme` desktop setting, which the
//! settings portal passes on to apps (Avalonia, GTK, Qt), read and written
//! with the `gsettings` tool like Candle Settings does.

use iced::{
    Subscription,
    futures::{SinkExt, channel::mpsc},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
};
use tracing::{debug, warn};

const SCHEMA: &str = "org.gnome.desktop.interface";
const KEY: &str = "color-scheme";

/// `'prefer-dark'` is dark; `'default'` and `'prefer-light'` are light.
fn is_dark(value: &str) -> bool {
    value.contains("prefer-dark")
}

async fn get() -> Option<bool> {
    let output = Command::new("gsettings").args(["get", SCHEMA, KEY]).output().await.ok()?;
    output.status.success().then(|| is_dark(&String::from_utf8_lossy(&output.stdout)))
}

/// Whether dark mode is on, as it changes; `None` when the setting can't be
/// read (no gsettings or schema).
pub fn subscription() -> Subscription<Option<bool>> {
    Subscription::run(|| {
        iced::stream::channel(4, async |mut output: mpsc::Sender<Option<bool>>| {
            let initial = get().await;
            let _ = output.send(initial).await;
            if initial.is_none() {
                debug!("No color-scheme setting");
                return;
            }
            let child = Command::new("gsettings")
                .args(["monitor", SCHEMA, KEY])
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn();
            let mut child = match child {
                Ok(child) => child,
                Err(err) => {
                    warn!("Cannot watch the colour scheme: {err}");
                    return;
                }
            };
            let Some(stdout) = child.stdout.take() else {
                return;
            };
            // Lines look like "color-scheme: 'prefer-dark'".
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if output.send(Some(is_dark(&line))).await.is_err() {
                    break;
                }
            }
        })
    })
}

pub async fn set_dark(dark: bool) {
    let value = if dark { "prefer-dark" } else { "default" };
    match Command::new("gsettings").args(["set", SCHEMA, KEY, value]).status().await {
        Ok(status) if status.success() => {}
        Ok(status) => warn!("gsettings set {KEY} failed: {status}"),
        Err(err) => warn!("gsettings: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::is_dark;

    #[test]
    fn values() {
        assert!(is_dark("'prefer-dark'\n"));
        assert!(is_dark("color-scheme: 'prefer-dark'"));
        assert!(!is_dark("'default'"));
        assert!(!is_dark("'prefer-light'"));
    }
}
