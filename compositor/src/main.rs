//! Candle compositor entry point.
//!
//! The compositor is a single-threaded calloop application. Everything that
//! touches Wayland state runs on the main thread; backends only feed events
//! into the loop and render when [`state::Candle`] asks them to.

// Wayland object handles hash by their protocol ID, which never changes; the
// interior mutability clippy sees is the object's user data.
#![allow(clippy::mutable_key_type)]

mod a11y;
mod animation;
mod appearance;
mod backend;
mod blur;
mod config;
mod cursor;
mod dbus;
mod desktop_settings;
mod displays;
mod handlers;
mod input;
mod night_shift;
mod protocols;
mod render;
mod screen_power;
mod screencast;
mod screenshot;
mod shell;
mod state;
mod utils;
mod xwayland;
mod xwayland_blur;

use std::{io::IsTerminal, path::PathBuf};

use anyhow::Context;
use clap::{Parser, ValueEnum};
use smithay::reexports::{calloop::EventLoop, wayland_server::Display};
use tracing::{error, info};

use crate::{
    backend::Backend,
    config::Config,
    state::{Candle, State},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BackendKind {
    /// DRM/KMS on a VT, using libseat for device access. Used for real sessions.
    Udev,
    /// Nested inside another Wayland or X11 session. Used for development.
    Winit,
    /// No display hardware at all. Renders with Pixman into memory; used for
    /// automated tests and CI.
    Headless,
}

#[derive(Debug, Parser)]
#[command(name = "candle-compositor", version, about = "The Candle Wayland compositor")]
pub struct Cli {
    /// Backend to use. Defaults to `winit` when started inside an existing
    /// graphical session and `udev` otherwise.
    #[arg(long, value_enum, env = "CANDLE_BACKEND")]
    pub backend: Option<BackendKind>,

    /// Path to the configuration file.
    /// Defaults to `$XDG_CONFIG_HOME/candle/compositor.toml`.
    #[arg(long, short = 'c', env = "CANDLE_CONFIG")]
    pub config: Option<PathBuf>,

    /// Name of the Wayland socket to create in `$XDG_RUNTIME_DIR`.
    /// Picks the first free `wayland-N` when omitted.
    #[arg(long)]
    pub socket: Option<String>,

    /// Number of virtual outputs to create with the headless backend.
    #[arg(long, default_value_t = 1)]
    pub headless_outputs: u8,

    /// Size of each headless output, as `WIDTHxHEIGHT`.
    #[arg(long, default_value = "1920x1080")]
    pub headless_size: String,

    /// Do not start Xwayland, even if the configuration enables it.
    #[arg(long)]
    pub no_xwayland: bool,

    /// Do not export WAYLAND_DISPLAY/DISPLAY to systemd and D-Bus activation
    /// environments. Set automatically for nested and headless sessions.
    #[arg(long)]
    pub no_session_env: bool,

    /// Run as the login screen's compositor (started by greetd): built-in
    /// defaults instead of the user's configuration, no key bindings but
    /// switching VTs, no Xwayland, no session services but the screen
    /// reader's keyboard monitor, and nothing started but the command (the
    /// greeter).
    #[arg(long)]
    pub greeter: bool,

    /// Run this command once the compositor is ready, then exit the
    /// compositor when it terminates. Useful for tests and scripted sessions.
    #[arg(last = true)]
    pub command: Vec<String>,
}

fn init_logging() {
    use tracing_subscriber::{EnvFilter, fmt};

    let filter = EnvFilter::try_from_env("CANDLE_LOG")
        .or_else(|_| EnvFilter::try_from_default_env())
        .unwrap_or_else(|_| EnvFilter::new("candle_compositor=info,smithay=warn,warn"));
    // Plain text in log files and the journal.
    let ansi = std::io::stderr().is_terminal();
    fmt().with_env_filter(filter).with_target(true).with_ansi(ansi).with_writer(std::io::stderr).init();
}

fn pick_backend(cli: &Cli) -> BackendKind {
    if let Some(kind) = cli.backend {
        return kind;
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_some() {
        BackendKind::Winit
    } else {
        BackendKind::Udev
    }
}

fn main() -> anyhow::Result<()> {
    init_logging();
    let cli = Cli::parse();

    // A broken config must never prevent the user from logging in, so fall
    // back to defaults and complain loudly instead of aborting.
    let config = match Config::load(cli.config.as_deref()) {
        _ if cli.greeter => Config::greeter(),
        Ok(config) => config,
        Err(err) => {
            error!("Failed to load configuration, using defaults: {err:#}");
            Config::default()
        }
    };

    let kind = pick_backend(&cli);
    info!(backend = ?kind, version = env!("CARGO_PKG_VERSION"), "Starting Candle compositor");

    shell::decorations::preload_fonts();
    let mut event_loop: EventLoop<'static, State> =
        EventLoop::try_new().context("failed to create the event loop")?;
    let display: Display<State> = Display::new().context("failed to create the Wayland display")?;

    let backend = Backend::new(kind, &cli, &event_loop.handle())?;
    let candle = Candle::new(config, &cli, event_loop.handle(), event_loop.get_signal(), display, &backend)?;
    let mut state = State { backend, candle };
    state.backend.init(&mut state.candle)?;
    state.post_backend_init(&cli);

    event_loop.run(None, &mut state, |state| state.refresh_and_flush()).context("event loop failed")?;

    state.shutdown();
    info!("Compositor exited");
    // When running a session command (tests, scripted sessions), propagate
    // its exit status.
    if let Some(code) = state.candle.session_command_status {
        std::process::exit(code);
    }
    Ok(())
}
