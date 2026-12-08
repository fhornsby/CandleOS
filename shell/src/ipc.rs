//! Control socket, so key bindings can drive the shell:
//! `candle-shell toggle-start-menu`, `candle-shell volume-up` and so on.

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
};

use iced::{
    Subscription,
    futures::{SinkExt, StreamExt, channel::mpsc},
};
use tracing::warn;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    ToggleStartMenu,
    /// Turn the screen reader on or off (Super+Alt+S).
    ScreenReader,
    /// Media keys, which the compositor binds to these commands.
    VolumeUp,
    VolumeDown,
    VolumeMute,
    MicMute,
    BrightnessUp,
    BrightnessDown,
    PlayPause,
    Next,
    Previous,
    Stop,
}

impl Command {
    pub const ALL: &[(&str, Command)] = &[
        ("toggle-start-menu", Self::ToggleStartMenu),
        ("screen-reader", Self::ScreenReader),
        ("volume-up", Self::VolumeUp),
        ("volume-down", Self::VolumeDown),
        ("volume-mute", Self::VolumeMute),
        ("mic-mute", Self::MicMute),
        ("brightness-up", Self::BrightnessUp),
        ("brightness-down", Self::BrightnessDown),
        ("play-pause", Self::PlayPause),
        ("next", Self::Next),
        ("previous", Self::Previous),
        ("stop", Self::Stop),
    ];

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        Self::ALL.iter().find(|(name, _)| *name == s).map(|(_, command)| *command)
    }
}

/// One socket per Wayland display, so nested sessions don't interfere.
pub fn socket_path() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
    let display = display.rsplit('/').next().unwrap_or_default().to_owned();
    Some(PathBuf::from(runtime).join(format!("candle-shell-{display}.sock")))
}

/// Send a command to the running shell.
pub fn send(command: &str) -> anyhow::Result<()> {
    let path = socket_path().ok_or_else(|| anyhow::anyhow!("XDG_RUNTIME_DIR is not set"))?;
    let mut stream = UnixStream::connect(&path)
        .map_err(|err| anyhow::anyhow!("candle-shell is not running ({}: {err})", path.display()))?;
    writeln!(stream, "{command}")?;
    Ok(())
}

/// Whether another shell already serves this display.
pub fn already_running() -> bool {
    socket_path().is_some_and(|path| UnixStream::connect(path).is_ok())
}

pub fn subscription() -> Subscription<Command> {
    Subscription::run(|| {
        iced::stream::channel(4, async |mut output: mpsc::Sender<Command>| {
            let Some(path) = socket_path() else {
                return;
            };
            let _ = std::fs::remove_file(&path);
            let listener = match UnixListener::bind(&path) {
                Ok(listener) => listener,
                Err(err) => {
                    warn!("Cannot listen on {}: {err}", path.display());
                    return;
                }
            };
            let (tx, mut rx) = mpsc::unbounded();
            let _ = std::thread::Builder::new().name("ipc".into()).spawn(move || {
                for stream in listener.incoming().flatten() {
                    for line in BufReader::new(stream).lines().map_while(Result::ok) {
                        match Command::parse(&line) {
                            Some(command) => {
                                let _ = tx.unbounded_send(command);
                            }
                            None => warn!(line, "Unknown command"),
                        }
                    }
                }
            });
            while let Some(command) = rx.next().await {
                if output.send(command).await.is_err() {
                    break;
                }
            }
        })
    })
}
