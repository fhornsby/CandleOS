//! The Candle shell: taskbar, start menu and wallpaper.
//!
//! One iced daemon drives every surface: a taskbar layer surface per output
//! (created by iced_layershell as outputs appear) and, when open, the start
//! menu. The menu is two surfaces: the panel itself, which the compositor
//! blurs behind, and a transparent full-output backdrop that closes the menu
//! on outside clicks.

mod a11y;
mod appearance;
mod apps;
mod auth;
mod config;
mod desktop;
mod desktop_icons;
mod desktops;
mod dynamic_icon;
mod glyphs;
mod greetd;
mod ipc;
mod lock;
mod login;
mod media;
mod notifications;
mod osd;
mod pam;
mod pins;
mod pointer;
mod polkit;
mod quick_settings;
mod screen_reader;
mod session;
mod sharing;
mod start_menu;
mod status;
mod taskbar;
mod theme;
mod toasts;
mod toplevels;
mod tray;
mod wallpaper;

use std::{
    collections::HashMap,
    ffi::CStr,
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::{DateTime, Local, NaiveDate};
use iced::{
    Color, Element, Event, Length, Subscription, Task, event, keyboard,
    widget::{container, image, svg, text},
    window::Id,
};
use iced_layershell::{
    reexport::{Anchor, KeyboardInteractivity, Layer, NewLayerShellSettings, OutputOption},
    settings::{LayerShellSettings, Settings, StartMode},
    to_layer_message,
};
use tracing::{info, warn};

use crate::{
    apps::App,
    config::Config,
    toplevels::{Controller, Toplevel},
    wallpaper::Wallpaper,
};

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("CANDLE_LOG")
                .unwrap_or_else(|_| "candle_shell=info,warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        None => {}
        Some("-h" | "--help") => {
            let commands: Vec<&str> = ipc::Command::ALL.iter().map(|(name, _)| *name).collect();
            println!(
                "Usage: candle-shell [lock | greeter [--session COMMAND...] | {}]",
                commands.join(" | ")
            );
            return Ok(());
        }
        Some("lock") => return lock::run(),
        Some("greeter") => return lock::run_greeter(args),
        Some("-V" | "--version") => {
            println!("candle-shell {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some(command) => {
            if ipc::Command::parse(command).is_none() {
                anyhow::bail!("unknown command `{command}`");
            }
            return ipc::send(command);
        }
    }

    if ipc::already_running() {
        anyhow::bail!("candle-shell is already running on this display");
    }

    iced_layershell::daemon(Shell::new, Shell::namespace, Shell::update, Shell::view)
        .subscription(Shell::subscription)
        .theme(|_: &Shell, _| theme::iced_theme())
        .style(|_, _| iced::theme::Style { background_color: Color::TRANSPARENT, text_color: theme::text() })
        .settings(Settings {
            default_font: theme::FONT,
            default_text_size: 13.into(),
            antialiasing: true,
            layer_settings: LayerShellSettings {
                anchor: Anchor::Bottom | Anchor::Left | Anchor::Right,
                layer: Layer::Top,
                exclusive_zone: theme::TASKBAR_HEIGHT as i32,
                size: Some((0, theme::TASKBAR_HEIGHT)),
                keyboard_interactivity: KeyboardInteractivity::None,
                start_mode: StartMode::AllScreens,
                ..Default::default()
            },
            ..Default::default()
        })
        .run()?;
    Ok(())
}

/// An app icon, decoded once and shared by every view.
#[derive(Debug, Clone)]
pub enum Icon {
    Raster(image::Handle),
    Vector(svg::Handle),
    /// No icon available: the first letter on a coloured squircle.
    Letter(String),
}

impl Icon {
    fn load(app: &App) -> Self {
        match &app.icon {
            Some(path) if path.extension().is_some_and(|e| e == "svg") => Self::vector(path),
            Some(path) => Self::Raster(image::Handle::from_path(path)),
            None => Self::letter(&app.name),
        }
    }

    /// An SVG icon; one that shows the date (see `dynamic_icon`) gets today's.
    fn vector(path: &std::path::Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(source) if dynamic_icon::is_dynamic(&source) => {
                let rendered = dynamic_icon::render(&source, &dynamic_icon::today());
                Self::Vector(svg::Handle::from_memory(rendered.into_bytes()))
            }
            _ => Self::Vector(svg::Handle::from_path(path)),
        }
    }

    fn letter(name: &str) -> Self {
        Self::Letter(name.to_owned())
    }

    pub fn view<'a, M: 'a>(&self, size: f32) -> Element<'a, M> {
        match self {
            Self::Raster(handle) => image(handle.clone())
                .width(size)
                .height(size)
                .filter_method(image::FilterMethod::Linear)
                .into(),
            Self::Vector(handle) => svg(handle.clone()).width(size).height(size).into(),
            Self::Letter(name) => {
                let initial =
                    name.chars().find(|c| c.is_alphanumeric()).unwrap_or('?').to_uppercase().to_string();
                container(text(initial).size(size * 0.5).font(theme::FONT_SEMIBOLD))
                    .center(Length::Fixed(size))
                    .style(theme::letter_icon(name))
                    .into()
            }
        }
    }
}

pub struct Menu {
    /// The panel surface.
    pub id: Id,
    /// The click-catching backdrop surface.
    pub backdrop: Id,
    pub query: String,
    /// Keyboard selection among the search results.
    pub selected: usize,
    pub power_open: bool,
    /// Pointer position over the panel, where a context menu opens.
    pub cursor: iced::Point,
    /// An app's right-click menu: the app and where it opened.
    pub context: Option<(usize, iced::Point)>,
    /// The app under the pointer, which screen readers say.
    pub hovered: Option<usize>,
    /// What screen readers see of the menu (see `start_menu::describe`).
    pub accessible: a11y::Accessible,
}

pub struct Shell {
    pub config: Config,
    pub apps: Vec<App>,
    pub icons: HashMap<String, Icon>,
    /// The date `icons` were loaded on: icons that show the date are
    /// loaded again when it changes.
    pub icons_date: NaiveDate,
    pub pinned: Vec<String>,
    pub toplevels: Arc<Vec<Toplevel>>,
    pub controller: Option<Controller>,
    pub now: DateTime<Local>,
    pub menu: Option<Menu>,
    pub user_name: String,
    wallpaper: Wallpaper,
    /// Settings made in a settings app (wallpaper, translucency).
    desktop: desktop::DesktopSettings,
    /// Wallpaper surfaces by output name.
    wallpapers: HashMap<Id, String>,
    /// Until when to keep the event loop turning for a new wallpaper.
    wallpaper_settling: Option<Instant>,
    /// Whether wallpaper surfaces can be made (their picture is loaded).
    wallpaper_ready: bool,
    /// Displays waiting for that.
    wallpaper_waiting: Vec<String>,
    /// Own Wayland connection for output tracking.
    connection: Option<wayland_client::Connection>,
    pub icon_theme: String,
    pub toasts: Vec<toasts::Toast>,
    pub toast_surface: Option<Id>,
    pub notification_bus: Option<notifications::Bus>,
    pub status: status::Status,
    pub quick: Option<quick_settings::QuickSettings>,
    pub do_not_disturb: bool,
    /// The desktop's dark mode setting; `None` when it can't be changed.
    pub dark_mode: Option<bool>,
    /// Orca, while the screen reader is on.
    pub screen_reader: screen_reader::ScreenReader,
    /// Whether an app is seeing the screen (the taskbar shows a pill).
    pub sharing: bool,
    /// What screen readers see of the taskbar (see `taskbar::describe`).
    pub taskbar_accessible: a11y::Accessible,
    /// Fingerprint of the application directories `apps` was read from,
    /// and a newer one waiting to settle before rescanning.
    apps_fingerprint: u64,
    apps_pending: Option<u64>,
    /// The taskbar app under the pointer, and a counter that invalidates
    /// pending tooltip timers when it changes.
    pub hover: Option<String>,
    pub hover_generation: u64,
    pub tooltip: Option<taskbar::Tooltip>,
    /// A taskbar app held down (a click or a drag).
    pub press: Option<taskbar::Press>,
    pub task_menu: Option<taskbar::TaskMenu>,
    /// Order of running apps that are not pinned (they can be dragged too).
    pub unpinned_order: Vec<String>,
    /// Volume or brightness indicator after a media key.
    pub osd: Option<osd::Osd>,
    /// Virtual desktops (from the compositor) and the Task View popup.
    pub desktops: Arc<Vec<desktops::Desktop>>,
    pub desktops_controller: Option<desktops::Controller>,
    pub desktops_menu: Option<desktops::DesktopsMenu>,
    /// The system tray: its items, the bus to reach them, an open menu.
    pub tray_items: Arc<Vec<tray::TrayItem>>,
    pub tray_connection: Option<zbus::Connection>,
    pub tray_menu: Option<tray::TrayMenu>,
    /// The polkit password dialog, and requests waiting behind it.
    pub auth: Option<auth::AuthDialog>,
    pub auth_queue: Vec<polkit::Request>,
    /// What is in ~/Desktop, shown on the wallpaper.
    pub desktop_icons: desktop_icons::DesktopIcons,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    Lock,
    Sleep,
    Restart,
    Shutdown,
    Logout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Documents,
    Pictures,
    Downloads,
}

#[to_layer_message(multi)]
#[derive(Debug, Clone)]
pub enum Message {
    Tick,
    Resized(Id, iced::Size),
    CheckApps,
    /// ~/.config/candle/settings.toml changed.
    DesktopSettings(desktop::DesktopSettings),
    /// An output appeared: give it a wallpaper.
    OutputAdded(String),
    /// The wallpaper's picture is decoded.
    WallpaperLoaded(Wallpaper),
    Toplevels(toplevels::Event),
    Ipc(ipc::Command),
    ShowOsd(osd::Kind),
    Polkit(polkit::Event),
    Desktops(desktops::Event),
    Tray(tray::Event),
    TrayActivate(String),
    TraySecondary(String),
    TrayMenu(String),
    TrayMenuOpen(String, Option<Vec<tray::MenuEntry>>),
    TrayMenuClicked(i32),
    ToggleDesktops,
    SwitchDesktop(usize),
    RemoveDesktop(usize),
    NewDesktop,
    /// Desktop icons: a click on one (or `None`, the empty desktop), a
    /// right click, and an action from its menu.
    DesktopClick(Option<std::path::PathBuf>),
    DesktopRightClick(Option<std::path::PathBuf>),
    DesktopAction(desktop_icons::DesktopAction),
    AuthInput(String),
    AuthSubmit,
    AuthCancel,
    HideOsd(u64),
    Notifications(notifications::Event),
    ToastClose(u32),
    ToastAction(u32, String),
    ToastTick,
    Status(status::Status),
    ToggleQuick,
    VolumeChanged(f32),
    VolumeReleased,
    ToggleMute,
    BrightnessChanged(f32),
    BrightnessReleased,
    ToggleWifi,
    ToggleBluetooth,
    ToggleDnd,
    Appearance(Option<bool>),
    ScreenReader(bool),
    /// Screen sharing started or stopped.
    Sharing(bool),
    StopSharing,
    ToggleDarkMode,
    Session(session::Event),
    Autostart,
    ToggleMenu,
    CloseMenu,
    WindowOpened(Id),
    WindowClosed(Id),
    Query(String),
    SelectNext,
    SelectPrevious,
    Escape,
    LaunchSelected,
    /// Launch the app at this index of `Shell::apps`.
    Launch(usize),
    /// Pointer over / off a taskbar app.
    TaskHover(String),
    TaskHoverEnd(String),
    /// Left button down on a taskbar app: a click or the start of a drag.
    TaskPress(String),
    /// Pointer x over the taskbar while an app is held.
    TaskbarMove(f32),
    /// Left button (or finger) up anywhere.
    PointerReleased,
    /// Right click on a taskbar app.
    TaskContext(String),
    TaskMenuAction(taskbar::TaskAction),
    ShowTooltip(u64),
    HideTooltip(u64),
    /// Right click on an app in the start menu.
    AppContext(usize),
    MenuCursor(iced::Point),
    MenuHover(usize),
    MenuHoverEnd(usize),
    CloseAppContext,
    SetPinned(String, bool),
    /// Taskbar middle click: always start a new instance.
    TaskbarNewInstance(String),
    TogglePower,
    /// A screen reader pressed something on a shell surface.
    Accessibility(a11y::ActionRequest),
    Power(PowerAction),
    Open(Place),
    OpenSettings,
    /// Swallows clicks on the menu panel so they don't close it.
    Ignore,
}

/// A taskbar entry: a pinned or running app, with its windows.
pub struct TaskItem {
    pub key: String,
    pub app: Option<usize>,
    pub windows: Vec<Toplevel>,
}

impl Shell {
    fn new() -> (Self, Task<Message>) {
        let config = Config::load();
        let theme = apps::icon_theme(config.icon_theme.as_deref());
        let apps_fingerprint = apps::fingerprint();
        let apps = apps::discover(&theme);
        let icons = apps.iter().map(|app| (app.id.clone(), Icon::load(app))).collect();
        // Pins the user made in the taskbar, else the config's, else defaults.
        let pinned =
            pins::load().or_else(|| config.pinned.clone()).unwrap_or_else(|| apps::default_pins(&apps));
        info!(apps = apps.len(), pinned = pinned.len(), icon_theme = theme, "Shell starting");
        let desktop = desktop::load();
        theme::set_translucent(desktop.translucent());
        // Not shown: wallpaper surfaces wait for the real one (`WallpaperLoaded`).
        let wallpaper = Wallpaper::placeholder();
        let shell = Self {
            config,
            apps,
            icons,
            icons_date: Local::now().date_naive(),
            pinned,
            toplevels: Arc::default(),
            controller: None,
            now: Local::now(),
            menu: None,
            user_name: user_name(),
            wallpaper,
            desktop,
            wallpapers: HashMap::new(),
            wallpaper_settling: None,
            wallpaper_ready: false,
            wallpaper_waiting: Vec::new(),
            icon_theme: theme.clone(),
            toasts: Vec::new(),
            toast_surface: None,
            notification_bus: None,
            status: status::Status::default(),
            quick: None,
            do_not_disturb: false,
            dark_mode: None,
            screen_reader: Default::default(),
            sharing: false,
            taskbar_accessible: a11y::Accessible::new(false),
            apps_fingerprint,
            apps_pending: None,
            hover: None,
            hover_generation: 0,
            tooltip: None,
            osd: None,
            auth: None,
            desktops: Arc::default(),
            desktops_controller: None,
            desktops_menu: None,
            tray_items: Arc::default(),
            tray_connection: None,
            tray_menu: None,
            auth_queue: Vec::new(),
            desktop_icons: Default::default(),
            press: None,
            task_menu: None,
            unpinned_order: Vec::new(),
            connection: wayland_client::Connection::connect_to_env()
                .inspect_err(|err| warn!("No Wayland connection for output tracking: {err}"))
                .ok(),
        };
        // Autostart once the shell's own services (notifications) are up.
        let autostart = Task::perform(tokio::time::sleep(Duration::from_secs(1)), |()| Message::Autostart);
        // Wallpaper surfaces wait for their picture, so their first frame
        // shows it.
        let wallpaper = Task::perform(
            wallpaper::load(
                effective_wallpaper(&shell.config, &shell.desktop).cloned(),
                effective_mode(&shell.config, &shell.desktop).to_owned(),
            ),
            Message::WallpaperLoaded,
        );
        (shell, Task::batch([autostart, wallpaper]))
    }

    fn namespace() -> String {
        "candle-shell".into()
    }

    fn subscription(&self) -> Subscription<Message> {
        let mut subscriptions = vec![
            iced::time::every(Duration::from_secs(1)).map(|_| Message::Tick),
            iced::time::every(Duration::from_secs(2)).map(|_| Message::CheckApps),
            toplevels::subscription().map(Message::Toplevels),
            ipc::subscription().map(Message::Ipc),
            a11y::actions().map(Message::Accessibility),
            polkit::subscription().map(Message::Polkit),
            desktops::subscription().map(Message::Desktops),
            tray::subscription(self.icon_theme.clone()).map(Message::Tray),
            iced::window::close_events().map(Message::WindowClosed),
        ];
        subscriptions.push(notifications::subscription().map(Message::Notifications));
        subscriptions.push(status::subscription().map(Message::Status));
        subscriptions.push(appearance::subscription().map(Message::Appearance));
        subscriptions.push(screen_reader::subscription().map(Message::ScreenReader));
        subscriptions.push(sharing::subscription().map(Message::Sharing));
        subscriptions.push(desktop::subscription().map(Message::DesktopSettings));
        subscriptions.push(
            session::idle(session::IdleConfig {
                lock_after: self.config.idle_lock_minutes,
                suspend_after: self.config.idle_suspend_minutes,
            })
            .map(Message::Session),
        );
        subscriptions.push(session::logind(self.config.lock_before_sleep).map(Message::Session));
        // Background image uploads don't wake the event loop; keep it
        // turning while a new wallpaper goes up.
        if self.wallpaper_settling.is_some_and(|until| Instant::now() < until) {
            subscriptions.push(iced::time::every(Duration::from_millis(50)).map(|_| Message::Tick));
        }
        if self.toasts_need_timer() {
            subscriptions.push(toasts::timer());
        }
        if let Some(connection) = &self.connection {
            subscriptions.push(wallpaper::outputs(connection).map(Message::OutputAdded));
        }
        // A drag on the taskbar ends wherever the button comes up; surface
        // sizes are noted to place menus.
        subscriptions.push(event::listen_with(|event, _status, id| match event {
            Event::Window(iced::window::Event::Resized(size)) => Some(Message::Resized(id, size)),
            Event::Mouse(iced::mouse::Event::ButtonReleased(iced::mouse::Button::Left))
            | Event::Touch(iced::touch::Event::FingerLifted { .. } | iced::touch::Event::FingerLost { .. }) => {
                Some(Message::PointerReleased)
            }
            _ => None,
        }));
        if self.menu.is_some() || self.quick.is_some() || self.task_menu.is_some() || self.auth.is_some() {
            subscriptions.push(event::listen_with(|event, _status, id| match event {
                Event::Window(iced::window::Event::Opened { .. }) => Some(Message::WindowOpened(id)),
                Event::Keyboard(keyboard::Event::KeyPressed { key: keyboard::Key::Named(named), .. }) => {
                    use keyboard::key::Named;
                    match named {
                        Named::Escape => Some(Message::Escape),
                        Named::ArrowDown => Some(Message::SelectNext),
                        Named::ArrowUp => Some(Message::SelectPrevious),
                        _ => None,
                    }
                }
                _ => None,
            }));
        }
        Subscription::batch(subscriptions)
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        let task = self.handle(message);
        self.describe_menu();
        self.describe_taskbar();
        task
    }

    fn handle(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Tick => {
                self.now = Local::now();
                if self.now.date_naive() != self.icons_date {
                    self.icons_date = self.now.date_naive();
                    self.icons = self.apps.iter().map(|app| (app.id.clone(), Icon::load(app))).collect();
                }
                Task::none()
            }
            Message::Resized(id, size) => {
                tray::note_size(self.wallpapers.contains_key(&id), size);
                Task::none()
            }
            Message::CheckApps => {
                self.check_apps();
                self.check_desktop();
                Task::none()
            }
            Message::Notifications(event) => match event {
                notifications::Event::Ready(bus) => {
                    self.notification_bus = Some(bus);
                    Task::none()
                }
                notifications::Event::Show(notification) => self.show_toast(notification),
                notifications::Event::Close(id) => self.close_toast(id, notifications::CloseReason::Closed),
            },
            Message::ToastClose(id) => self.close_toast(id, notifications::CloseReason::Dismissed),
            Message::ToastAction(id, key) => self.toast_action(id, key),
            Message::ToastTick => self.expire_toasts(),
            Message::Status(status) => {
                self.status = status;
                self.resize_quick()
            }
            Message::ToggleQuick => self.toggle_quick(),
            Message::VolumeChanged(value) => {
                if let Some(q) = &mut self.quick {
                    q.volume = Some(value);
                }
                Task::none()
            }
            Message::VolumeReleased => {
                let value = self.quick.as_mut().and_then(|q| q.volume.take());
                match value {
                    Some(value) => {
                        // Show the new level right away; the poller confirms.
                        if let Some(audio) = &mut self.status.audio {
                            audio.volume = value.round() as u8;
                        }
                        Task::future(status::set_volume(value.round() as u8)).discard()
                    }
                    None => Task::none(),
                }
            }
            Message::ToggleMute => Task::future(status::toggle_mute()).discard(),
            Message::BrightnessChanged(value) => {
                if let Some(q) = &mut self.quick {
                    q.brightness = Some(value);
                }
                Task::none()
            }
            Message::BrightnessReleased => {
                let value = self.quick.as_mut().and_then(|q| q.brightness.take());
                match (value, &mut self.status.backlight) {
                    (Some(value), Some(backlight)) => {
                        let raw = ((value / 100.0) * backlight.max as f32).round().max(1.0) as u32;
                        backlight.value = raw;
                        Task::future(status::set_brightness(backlight.name.clone(), raw)).discard()
                    }
                    _ => Task::none(),
                }
            }
            Message::ToggleWifi => match &self.status.network {
                Some(network) => Task::future(status::set_wifi(!network.wifi_enabled)).discard(),
                None => Task::none(),
            },
            Message::ToggleBluetooth => match &self.status.bluetooth {
                Some(bt) => Task::future(status::set_bluetooth(bt.adapter.clone(), !bt.powered)).discard(),
                None => Task::none(),
            },
            Message::Appearance(dark) => {
                tracing::debug!(?dark, "Colour scheme");
                self.dark_mode = dark;
                theme::set_dark(dark.unwrap_or(false));
                Task::none()
            }
            Message::ToggleDarkMode => match self.dark_mode {
                Some(dark) => {
                    // Show it at once; the monitor confirms.
                    self.dark_mode = Some(!dark);
                    theme::set_dark(!dark);
                    Task::future(appearance::set_dark(!dark)).discard()
                }
                None => Task::none(),
            },
            Message::ToggleDnd => {
                self.do_not_disturb = !self.do_not_disturb;
                Task::none()
            }
            Message::DesktopSettings(settings) => {
                theme::set_translucent(settings.translucent());
                if settings.wallpaper != self.desktop.wallpaper
                    || settings.wallpaper_mode != self.desktop.wallpaper_mode
                {
                    let load = wallpaper::load(
                        effective_wallpaper(&self.config, &settings).cloned(),
                        effective_mode(&self.config, &settings).to_owned(),
                    );
                    self.desktop = settings;
                    return Task::perform(load, Message::WallpaperLoaded);
                }
                self.desktop = settings;
                Task::none()
            }
            Message::WallpaperLoaded(wallpaper) => {
                self.wallpaper = wallpaper;
                // Uploading it doesn't wake the event loop: keep it turning a
                // little while.
                self.wallpaper_settling = Some(Instant::now() + Duration::from_secs(1));
                if self.wallpaper_ready {
                    return Task::none();
                }
                self.wallpaper_ready = true;
                let waiting = std::mem::take(&mut self.wallpaper_waiting);
                Task::batch(waiting.into_iter().map(|name| self.handle(Message::OutputAdded(name))))
            }
            Message::OutputAdded(name) if !self.wallpaper_ready => {
                self.wallpaper_waiting.push(name);
                Task::none()
            }
            Message::OutputAdded(name) => {
                // A display we already have a wallpaper for came back (a new
                // mode reconnects it). Its old wallpaper is closed, but that
                // news can come after this; replace it rather than trust it.
                let stale: Vec<Id> =
                    self.wallpapers.iter().filter(|(_, n)| **n == name).map(|(id, _)| *id).collect();
                let mut tasks: Vec<Task<Message>> = stale
                    .into_iter()
                    .map(|old| {
                        self.wallpapers.remove(&old);
                        Task::done(Message::RemoveWindow(old))
                    })
                    .collect();
                let id = Id::unique();
                self.wallpapers.insert(id, name.clone());
                tasks.push(Task::done(Message::NewLayerShell { settings: wallpaper::surface(&name), id }));
                Task::batch(tasks)
            }
            Message::Toplevels(event) => {
                match event {
                    toplevels::Event::Ready(controller) => self.controller = Some(controller),
                    toplevels::Event::Changed(list) => self.toplevels = list,
                    toplevels::Event::Unavailable => {
                        self.controller = None;
                        self.toplevels = Arc::default();
                    }
                }
                Task::none()
            }
            Message::Ipc(ipc::Command::ToggleStartMenu) | Message::ToggleMenu => {
                if self.menu.is_some() {
                    self.close_menu()
                } else {
                    self.open_menu()
                }
            }
            Message::Ipc(ipc::Command::ScreenReader) => Task::future(screen_reader::toggle()).discard(),
            Message::Sharing(on) => {
                self.sharing = on;
                Task::none()
            }
            Message::StopSharing => Task::future(sharing::stop()).discard(),
            Message::ScreenReader(on) => {
                self.screen_reader.set(on);
                Task::future(screen_reader::set_accessibility(on)).discard()
            }
            Message::Ipc(command) => self.media_key(command),
            Message::ShowOsd(kind) => self.show_osd(kind),
            Message::HideOsd(generation) => self.hide_osd(generation),
            Message::Polkit(event) => self.polkit_event(event),
            Message::Desktops(desktops::Event::Changed(controller, desktops)) => {
                self.desktops_controller = Some(controller);
                let resize = desktops.len() != self.desktops.len();
                self.desktops = desktops;
                if resize { self.resize_desktops() } else { Task::none() }
            }
            Message::Desktops(desktops::Event::Unavailable) => {
                self.desktops_controller = None;
                self.desktops = Arc::default();
                Task::none()
            }
            Message::ToggleDesktops => self.toggle_desktops(taskbar::DESKTOPS_X),
            Message::Tray(tray::Event::Ready(connection)) => {
                self.tray_connection = Some(connection);
                Task::none()
            }
            Message::Tray(tray::Event::Items(items)) => {
                self.tray_items = items;
                Task::none()
            }
            Message::TrayActivate(key) | Message::TraySecondary(key) | Message::TrayMenu(key)
                if self.tray_connection.is_none() || self.tray_item(&key).is_none() =>
            {
                Task::none()
            }
            Message::TrayActivate(key) => {
                let (connection, item) =
                    (self.tray_connection.clone().unwrap(), self.tray_item(&key).unwrap());
                Task::perform(tray::activate(connection, item), move |menu| match menu {
                    Some(menu) => Message::TrayMenuOpen(key.clone(), Some(menu)),
                    None => Message::Ignore,
                })
            }
            Message::TraySecondary(key) => {
                let (connection, item) =
                    (self.tray_connection.clone().unwrap(), self.tray_item(&key).unwrap());
                Task::future(tray::secondary_activate(connection, item)).discard()
            }
            Message::TrayMenu(key) => {
                let (connection, item) =
                    (self.tray_connection.clone().unwrap(), self.tray_item(&key).unwrap());
                Task::perform(tray::menu(connection, item), move |menu| {
                    Message::TrayMenuOpen(key.clone(), menu)
                })
            }
            Message::TrayMenuOpen(key, menu) => {
                tracing::debug!(key, entries = ?menu, "Tray menu");
                self.open_tray_menu(key, menu.unwrap_or_default())
            }
            Message::TrayMenuClicked(id) => {
                let target = self.tray_menu.as_ref().and_then(|m| self.tray_item(&m.key));
                let close = self.close_tray_menu();
                match (self.tray_connection.clone(), target) {
                    (Some(connection), Some(item)) => {
                        close.chain(Task::future(tray::menu_clicked(connection, item, id)).discard())
                    }
                    _ => close,
                }
            }
            Message::SwitchDesktop(index) => {
                if let (Some(controller), Some(desktop)) =
                    (&self.desktops_controller, self.desktops.get(index))
                {
                    controller.activate(desktop);
                }
                self.close_desktops()
            }
            Message::RemoveDesktop(index) => {
                if let (Some(controller), Some(desktop)) =
                    (&self.desktops_controller, self.desktops.get(index))
                {
                    controller.remove(desktop);
                }
                // Stays open, to close or pick another.
                Task::none()
            }
            Message::NewDesktop => {
                if let Some(controller) = &self.desktops_controller {
                    controller.create();
                }
                Task::none()
            }
            Message::DesktopClick(path) => self.desktop_click(path),
            Message::DesktopRightClick(path) => self.desktop_right_click(path),
            Message::DesktopAction(action) => self.desktop_action(action),
            Message::AuthInput(input) => self.auth_input(input),
            Message::AuthSubmit => self.auth_submit(),
            Message::AuthCancel => self.auth_cancel(),
            Message::Escape if self.auth.is_some() => self.auth_cancel(),
            Message::CloseMenu => Task::batch([
                self.close_menu(),
                self.close_quick(),
                self.close_task_menu(),
                self.close_desktops(),
                self.close_tray_menu(),
                self.close_desktop_menu(),
            ]),
            Message::WindowOpened(id) => {
                if self.menu.as_ref().is_some_and(|m| m.id == id) {
                    iced::widget::operation::focus(start_menu::SEARCH_ID)
                } else if self.auth.as_ref().is_some_and(|a| a.surface == id) {
                    iced::widget::operation::focus(auth::INPUT_ID)
                } else {
                    Task::none()
                }
            }
            Message::WindowClosed(id) => {
                // Output unplugged: its wallpaper surface goes away.
                self.wallpapers.remove(&id);
                // The compositor closed one half of the menu (output gone):
                // close the other half too.
                if self.menu.as_ref().is_some_and(|m| m.id == id || m.backdrop == id) {
                    return self.close_menu();
                }
                if self.quick.as_ref().is_some_and(|q| q.id == id || q.backdrop == id) {
                    return self.close_quick();
                }
                if self.task_menu.as_ref().is_some_and(|m| m.id == id || m.backdrop == id) {
                    return self.close_task_menu();
                }
                if self.desktops_menu.as_ref().is_some_and(|m| m.id == id || m.backdrop == id) {
                    return self.close_desktops();
                }
                if self.tray_menu.as_ref().is_some_and(|m| m.id == id || m.backdrop == id) {
                    return self.close_tray_menu();
                }
                if self.desktop_icons.menu.as_ref().is_some_and(|m| m.id == id || m.backdrop == id) {
                    return self.close_desktop_menu();
                }
                if self.tooltip.as_ref().is_some_and(|t| t.id == id) {
                    self.tooltip = None;
                }
                if self.osd.as_ref().is_some_and(|o| o.id == id) {
                    self.osd = None;
                }
                // The output went away under the dialog: open it again.
                if let Some(auth) = self.auth.take_if(|a| a.surface == id) {
                    return self.reopen_auth(auth.request());
                }
                Task::none()
            }
            Message::Query(query) => {
                if let Some(menu) = &mut self.menu {
                    menu.query = query;
                    menu.selected = 0;
                    menu.power_open = false;
                }
                Task::none()
            }
            Message::SelectNext | Message::SelectPrevious => {
                let count = self.menu.as_ref().map(|m| self.search(&m.query).len()).unwrap_or(0);
                if let Some(menu) = &mut self.menu
                    && count > 0
                {
                    menu.selected = if matches!(message, Message::SelectNext) {
                        (menu.selected + 1).min(count - 1)
                    } else {
                        menu.selected.saturating_sub(1)
                    };
                }
                Task::none()
            }
            Message::Escape => match &mut self.menu {
                Some(menu) if menu.context.is_some() => {
                    menu.context = None;
                    Task::none()
                }
                Some(menu) if menu.power_open => {
                    menu.power_open = false;
                    Task::none()
                }
                Some(menu) if !menu.query.is_empty() => {
                    menu.query.clear();
                    menu.selected = 0;
                    Task::none()
                }
                _ => Task::batch([self.close_menu(), self.close_quick(), self.close_task_menu()]),
            },
            Message::LaunchSelected => {
                let Some(menu) = &self.menu else {
                    return Task::none();
                };
                match self.search(&menu.query).get(menu.selected).copied() {
                    Some(index) => self.update(Message::Launch(index)),
                    None => Task::none(),
                }
            }
            Message::Launch(index) => {
                if let Some(app) = self.apps.get(index) {
                    info!(app = app.id, "Launching");
                    app.launch(&self.config.terminal);
                }
                self.close_menu()
            }
            Message::TaskHover(key) => self.task_hover(key),
            Message::TaskHoverEnd(key) => self.task_hover_end(&key),
            Message::TaskPress(key) => {
                let close = self.close_menu();
                Task::batch([close, self.task_press(key)])
            }
            Message::TaskbarMove(x) => {
                self.task_drag(x);
                Task::none()
            }
            Message::PointerReleased => {
                self.task_release();
                Task::none()
            }
            Message::TaskContext(key) => self.open_task_menu(key),
            Message::TaskMenuAction(action) => self.task_menu_action(action),
            Message::ShowTooltip(generation) => self.tooltip_due(generation),
            Message::HideTooltip(generation) => self.tooltip_expired(generation),
            Message::AppContext(index) => {
                if let Some(menu) = &mut self.menu {
                    menu.context = Some((index, menu.cursor));
                    menu.power_open = false;
                }
                Task::none()
            }
            Message::MenuCursor(point) => {
                if let Some(menu) = &mut self.menu {
                    menu.cursor = point;
                }
                Task::none()
            }
            Message::MenuHover(index) => {
                if let Some(menu) = &mut self.menu {
                    menu.hovered = Some(index);
                }
                Task::none()
            }
            Message::MenuHoverEnd(index) => {
                if let Some(menu) = &mut self.menu
                    && menu.hovered == Some(index)
                {
                    menu.hovered = None;
                }
                Task::none()
            }
            Message::CloseAppContext => {
                if let Some(menu) = &mut self.menu {
                    menu.context = None;
                }
                Task::none()
            }
            Message::SetPinned(id, pinned) => {
                self.set_pinned(&id, pinned);
                if let Some(menu) = &mut self.menu {
                    menu.context = None;
                }
                Task::none()
            }
            Message::TaskbarNewInstance(key) => {
                if let Some(app) = self.task_items().into_iter().find(|i| i.key == key).and_then(|i| i.app) {
                    self.apps[app].launch(&self.config.terminal);
                }
                self.close_menu()
            }
            Message::Autostart => {
                if self.config.autostart {
                    session::autostart(&self.config.terminal);
                }
                Task::none()
            }
            Message::Session(session::Event::Locking) => Task::done(Message::CloseMenu),
            Message::Session(session::Event::Suspend) => Task::future(session::suspend()).discard(),
            Message::Accessibility(request) => {
                match start_menu::action(request.clone()).or_else(|| self.taskbar_action(&request)) {
                    Some(message) => self.handle(message),
                    None => Task::none(),
                }
            }
            Message::TogglePower => {
                if let Some(menu) = &mut self.menu {
                    menu.power_open = !menu.power_open;
                }
                Task::none()
            }
            Message::Power(action) => {
                let command = match action {
                    PowerAction::Lock => &self.config.lock_command,
                    PowerAction::Sleep => &self.config.sleep_command,
                    PowerAction::Restart => &self.config.restart_command,
                    PowerAction::Shutdown => &self.config.shutdown_command,
                    PowerAction::Logout => &self.config.logout_command,
                };
                info!(?action, ?command, "Power action");
                if command.is_empty() && action == PowerAction::Lock {
                    session::lock();
                } else {
                    apps::spawn(command);
                }
                self.close_menu()
            }
            Message::Open(place) => {
                let name = match place {
                    Place::Documents => "Documents",
                    Place::Pictures => "Pictures",
                    Place::Downloads => "Downloads",
                };
                apps::open_path(apps::user_dir(name));
                self.close_menu()
            }
            Message::OpenSettings => {
                apps::spawn(&self.config.settings_command);
                Task::batch([self.close_menu(), self.close_quick()])
            }
            Message::Ignore => Task::none(),
            // Layer-shell requests generated by `to_layer_message` are
            // handled by iced_layershell before they reach `update`.
            _ => Task::none(),
        }
    }

    fn view(&self, id: Id) -> Element<'_, Message> {
        match &self.menu {
            Some(menu) if menu.id == id => self.start_menu(menu),
            Some(menu) if menu.backdrop == id => start_menu::backdrop(),
            _ if self.quick.as_ref().is_some_and(|q| q.id == id) => {
                self.quick_view(self.quick.as_ref().unwrap())
            }
            _ if self.quick.as_ref().is_some_and(|q| q.backdrop == id) => start_menu::backdrop(),
            _ if self.task_menu.as_ref().is_some_and(|m| m.id == id) => {
                self.task_menu_view(self.task_menu.as_ref().unwrap())
            }
            _ if self.task_menu.as_ref().is_some_and(|m| m.backdrop == id) => start_menu::backdrop(),
            _ if self.tooltip.as_ref().is_some_and(|t| t.id == id) => {
                self.tooltip_view(self.tooltip.as_ref().unwrap())
            }
            _ if self.osd.as_ref().is_some_and(|o| o.id == id) => self.osd_view(self.osd.as_ref().unwrap()),
            _ if self.auth.as_ref().is_some_and(|a| a.surface == id) => {
                self.auth_view(self.auth.as_ref().unwrap())
            }
            _ if self.desktops_menu.as_ref().is_some_and(|m| m.id == id) => self.desktops_view(),
            _ if self.tray_menu.as_ref().is_some_and(|m| m.id == id) => {
                self.tray_menu_view(self.tray_menu.as_ref().unwrap())
            }
            _ if self.tray_menu.as_ref().is_some_and(|m| m.backdrop == id) => start_menu::backdrop(),
            _ if self.desktops_menu.as_ref().is_some_and(|m| m.backdrop == id) => start_menu::backdrop(),
            _ if self.desktop_icons.menu.as_ref().is_some_and(|m| m.id == id) => {
                self.desktop_menu_view(self.desktop_icons.menu.as_ref().unwrap())
            }
            _ if self.desktop_icons.menu.as_ref().is_some_and(|m| m.backdrop == id) => start_menu::backdrop(),
            _ if self.wallpapers.contains_key(&id) => pointer::probe(self.desktop_view(id)),
            _ if self.toast_surface == Some(id) => self.toasts_view(),
            _ => pointer::probe(self.taskbar()),
        }
    }

    fn open_menu(&mut self) -> Task<Message> {
        let id = Id::unique();
        let backdrop = Id::unique();
        self.menu = Some(Menu {
            id,
            backdrop,
            query: String::new(),
            selected: 0,
            power_open: false,
            cursor: iced::Point::ORIGIN,
            context: None,
            hovered: None,
            accessible: a11y::Accessible::new(true),
        });
        let (width, height) = start_menu::surface_size();
        let margin = -(start_menu::SHADOW_PAD as i32) + start_menu::GAP as i32;
        self.close_quick()
            .chain(Task::done(Message::NewLayerShell {
                settings: start_menu::backdrop_surface(),
                id: backdrop,
            }))
            .chain(Task::done(Message::NewLayerShell {
                settings: NewLayerShellSettings {
                    size: Some((width, height)),
                    layer: Layer::Top,
                    anchor: Anchor::Bottom | Anchor::Left,
                    exclusive_zone: None,
                    // Top, right, bottom, left. The surface includes room for the
                    // shadow, so pull it into the corner by that much.
                    margin: Some((0, 0, margin, margin)),
                    keyboard_interactivity: KeyboardInteractivity::Exclusive,
                    output_option: OutputOption::LastOutput,
                    events_transparent: false,
                    namespace: Some("candle-start-menu".into()),
                },
                id,
            }))
    }

    pub fn close_menu(&mut self) -> Task<Message> {
        match self.menu.take() {
            Some(menu) => iced::window::close::<Message>(menu.id).chain(iced::window::close(menu.backdrop)),
            None => Task::none(),
        }
    }

    /// Reread the desktop files after they change. Waits until the
    /// directories have been quiet for one check (a package install writes
    /// many files) and until the start menu is closed, since its messages
    /// carry indices into `apps`.
    fn check_apps(&mut self) {
        let fingerprint = apps::fingerprint();
        if fingerprint == self.apps_fingerprint {
            self.apps_pending = None;
            return;
        }
        if self.apps_pending != Some(fingerprint) || self.menu.is_some() {
            self.apps_pending = Some(fingerprint);
            return;
        }
        self.apps_fingerprint = fingerprint;
        self.apps_pending = None;
        self.apps = apps::discover(&self.icon_theme);
        self.icons = self.apps.iter().map(|app| (app.id.clone(), Icon::load(app))).collect();
        info!(apps = self.apps.len(), "Application list changed");
    }

    pub fn icon(&self, index: usize) -> &Icon {
        &self.icons[&self.apps[index].id]
    }

    pub fn app_index(&self, id: &str) -> Option<usize> {
        self.apps.iter().position(|a| a.id == id)
    }

    /// Indices of the apps matching `query`, best first.
    pub fn search(&self, query: &str) -> Vec<usize> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        let mut scored: Vec<(u32, usize)> =
            self.apps.iter().enumerate().filter_map(|(i, app)| Some((app.score(&query)?, i))).collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        scored.into_iter().map(|(_, i)| i).take(40).collect()
    }

    /// Pinned apps, then running apps that are not pinned, each with its
    /// windows.
    pub fn task_items(&self) -> Vec<TaskItem> {
        let mut items: Vec<TaskItem> = self
            .pinned
            .iter()
            .filter_map(|id| self.app_index(id))
            .map(|i| TaskItem { key: self.apps[i].id.clone(), app: Some(i), windows: Vec::new() })
            .collect();
        for window in self.toplevels.iter() {
            if let Some(item) = items.iter_mut().find(|item| {
                item.app.is_some_and(|a| self.apps[a].matches_window(&window.app_id))
                    || item.windows.first().is_some_and(|w| !w.app_id.is_empty() && w.app_id == window.app_id)
            }) {
                item.windows.push(window.clone());
                continue;
            }
            let app = self.apps.iter().position(|a| a.matches_window(&window.app_id));
            let key = match app {
                Some(i) => self.apps[i].id.clone(),
                None if !window.app_id.is_empty() => format!("window:{}", window.app_id),
                None => format!("window:{:?}", window.handle),
            };
            items.push(TaskItem { key, app, windows: vec![window.clone()] });
        }
        // Running apps that aren't pinned, in the order they were dragged to
        // (new ones at the end).
        let pinned_count = items.iter().take_while(|i| self.is_pinned(&i.key)).count();
        let rank = |key: &str| self.unpinned_order.iter().position(|k| k == key).unwrap_or(usize::MAX);
        items[pinned_count..].sort_by_key(|i| rank(&i.key));
        items
    }

    fn taskbar_click(&self, key: &str) {
        let Some(item) = self.task_items().into_iter().find(|i| i.key == key) else {
            return;
        };
        if item.windows.is_empty() {
            if let Some(app) = item.app {
                info!(app = self.apps[app].id, "Launching");
                self.apps[app].launch(&self.config.terminal);
            }
            return;
        }
        let Some(controller) = &self.controller else {
            warn!("No window control available");
            return;
        };
        let focused = item.windows.iter().position(|w| w.activated && !w.minimized);
        match focused {
            // The only window is in front: hide it, like Windows does.
            Some(index) if item.windows.len() == 1 => controller.minimize(&item.windows[index]),
            // Several windows: cycle through them.
            Some(index) => controller.activate(&item.windows[(index + 1) % item.windows.len()]),
            None => controller.activate(&item.windows[0]),
        }
    }
}

/// The wallpaper picked in a settings app, else the one in shell.toml.
pub fn effective_wallpaper<'a>(
    config: &'a Config,
    desktop: &'a desktop::DesktopSettings,
) -> Option<&'a std::path::PathBuf> {
    desktop.wallpaper.as_ref().or(config.wallpaper.as_ref())
}

pub fn effective_mode<'a>(config: &'a Config, desktop: &'a desktop::DesktopSettings) -> &'a str {
    desktop.wallpaper_mode.as_deref().unwrap_or(&config.wallpaper_mode)
}

/// The user's display name (GECOS full name, falling back to the login).
pub fn user_name() -> String {
    // SAFETY: getpwuid returns a pointer into static storage or null; the
    // strings are copied out before any other passwd call.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() {
            let gecos = (*pw).pw_gecos;
            if !gecos.is_null() {
                let gecos = CStr::from_ptr(gecos).to_string_lossy();
                if let Some(full) = gecos.split(',').next().filter(|s| !s.trim().is_empty()) {
                    return full.trim().to_owned();
                }
            }
            if !(*pw).pw_name.is_null() {
                return CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned();
            }
        }
    }
    std::env::var("USER").unwrap_or_else(|_| "User".into())
}
