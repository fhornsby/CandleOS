//! The lock screen (`candle-shell lock`) and, in the same look, the login
//! screen (`candle-shell greeter`).
//!
//! Runs as its own process on `ext-session-lock-v1`, so if it crashes the
//! session stays locked (the compositor keeps an opaque cover until a new
//! locker connects). Laid out simply: the time over a
//! blurred wallpaper, the user's picture and a password field below.
//!
//! Locked, the password is checked through PAM on a worker thread. As the
//! greeter, it runs under `candle-compositor --greeter` started by greetd:
//! it lists the people who can log in, greetd checks the password, and the
//! session (`candle-session`) starts once the greeter has exited.

use std::{path::Path, time::Duration};

use chrono::Local;
use iced::{
    Alignment, Background, Border, Color, Element, Event, Length, Subscription, Task, event,
    futures::channel::oneshot,
    widget::{Space, button, column, container, image, row, stack, text, text_input},
    window::Id,
};
use iced_sessionlock::{settings::Settings, to_session_message};
use tracing::{info, warn};

use crate::{a11y, config::Config, glyphs, greetd, pam, screen_reader, theme, wallpaper};

const PASSWORD_ID: &str = "lock-password";

// Screen reader node ids (see `describe`).
const WINDOW: u64 = 1;
const CLOCK: u64 = 2;
const NAME: u64 = 3;
const USERNAME: u64 = 4;
const PASSWORD: u64 = 5;
const STATUS: u64 = 6;
const RESTART: u64 = 7;
const SHUT_DOWN: u64 = 8;
/// The other people at the login screen: USERS + their index.
const USERS: u64 = 100;
const USERNAME_ID: &str = "lock-username";

/// Who logged in last, so the greeter offers them first. Writable by the
/// greeter's user (install.sh creates it); without it the first person in
/// /etc/passwd comes first.
const LAST_USER: &str = "/var/lib/candle-greeter/last-user";

/// There when the computer has joined an organisation's sign-in server
/// (`candle-directory join`): its people aren't in /etc/passwd, so the
/// greeter offers "Other user" for them to type their username.
const DIRECTORY: &str = "/etc/candle/directory";

#[to_session_message]
#[derive(Debug, Clone)]
enum Message {
    Tick,
    Input(String),
    Username(String),
    SelectUser(usize),
    Submit,
    Checked(Result<(), String>),
    Focus,
    Power(Power),
    /// A screen reader pressed something.
    Accessibility(a11y::ActionRequest),
    /// Super+Alt+S at the login screen.
    ToggleScreenReader,
}

#[derive(Debug, Clone, Copy)]
enum Power {
    Restart,
    ShutDown,
}

/// Someone who can log in.
#[derive(Debug, Clone)]
struct User {
    login: String,
    /// Full name, or the login.
    name: String,
}

#[derive(Clone)]
enum Mode {
    /// Locking the session of the user running it.
    Lock { name: String },
    /// Logging someone in through greetd.
    Greeter {
        users: Vec<User>,
        /// One past the end of `users` for "Other user": typing the username.
        selected: usize,
        /// Typed when there is nobody to list, or for "Other user".
        username: String,
        /// Offer "Other user": the computer has joined a sign-in server.
        directory: bool,
        session: Vec<String>,
    },
}

struct Lock {
    mode: Mode,
    background: Option<image::Handle>,
    password: String,
    checking: bool,
    error: Option<String>,
    clock_24h: bool,
    /// What screen readers see (see `a11y.rs`).
    accessible: a11y::Accessible,
    /// Orca at the login screen, which runs it itself.
    screen_reader: Option<screen_reader::ScreenReader>,
}

/// `candle-shell lock`
pub fn run() -> anyhow::Result<()> {
    launch(Mode::Lock { name: crate::user_name() })
}

/// `candle-shell greeter [--session COMMAND...]`
pub fn run_greeter(args: impl Iterator<Item = String>) -> anyhow::Result<()> {
    let mut args = args.peekable();
    let session = if args.peek().map(String::as_str) == Some("--session") {
        args.skip(1).collect()
    } else {
        Vec::new()
    };
    let session = if session.is_empty() { vec!["candle-session".to_owned()] } else { session };
    let mut users = login_users();
    let directory = Path::new(DIRECTORY).exists();
    let last = std::fs::read_to_string(LAST_USER).unwrap_or_default();
    let last = last.trim();
    // Someone from the sign-in server who logged in here last time: offer
    // them again, as Windows does, although they aren't in /etc/passwd.
    if directory && !last.is_empty() && !users.iter().any(|u| u.login == last) {
        users.extend(lookup_user(last));
    }
    let selected = users.iter().position(|u| u.login == last).unwrap_or(0);
    info!(users = users.len(), directory, ?session, "Greeter");
    launch(Mode::Greeter { users, selected, username: String::new(), directory, session })
}

fn launch(mode: Mode) -> anyhow::Result<()> {
    let config = Config::load();
    let locking = matches!(mode, Mode::Lock { .. });
    // No copy/paste on the lock screen.
    iced_sessionlock::disable_clipboard();
    iced_sessionlock::application(
        move || {
            let lock = Lock {
                mode: mode.clone(),
                background: wallpaper::blurred(crate::effective_wallpaper(&config, &crate::desktop::load())),
                password: String::new(),
                checking: false,
                error: None,
                clock_24h: config.clock_24h,
                accessible: a11y::Accessible::new(true),
                screen_reader: None,
            };
            let mut lock = lock;
            lock.describe();
            let hint =
                if locking { Task::perform(set_locked_hint(true), |()| Message::Tick) } else { Task::none() };
            (lock, Task::batch([Task::done(Message::Focus), hint]))
        },
        Lock::update,
        Lock::view,
    )
    .subscription(Lock::subscription)
    .theme(|_: &Lock| iced::Theme::Dark)
    .settings(Settings {
        default_font: theme::FONT,
        default_text_size: 13.into(),
        antialiasing: true,
        ..Default::default()
    })
    .run()
    .map_err(|err| anyhow::anyhow!("{err}"))?;
    Ok(())
}

impl Lock {
    fn update(&mut self, message: Message) -> Task<Message> {
        let task = self.handle(message);
        self.describe();
        task
    }

    fn handle(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Tick => Task::none(),
            Message::Focus => iced::widget::operation::focus(self.focus_target()),
            Message::Input(password) => {
                self.password = password;
                self.error = None;
                Task::none()
            }
            Message::Username(name) => {
                if let Mode::Greeter { username, .. } = &mut self.mode {
                    *username = name;
                }
                self.error = None;
                Task::none()
            }
            Message::SelectUser(index) => {
                if let Mode::Greeter { users, selected, username, directory, .. } = &mut self.mode {
                    // Anyone listed, or "Other user" if it's offered.
                    if index < users.len() || (*directory && index == users.len()) {
                        *selected = index;
                        username.clear();
                    }
                }
                self.password.clear();
                self.error = None;
                iced::widget::operation::focus(self.focus_target())
            }
            Message::Submit if self.checking || self.password.is_empty() => Task::none(),
            Message::Submit => {
                let password = std::mem::take(&mut self.password);
                let (tx, rx) = oneshot::channel();
                match &self.mode {
                    Mode::Lock { .. } => {
                        std::thread::spawn(move || {
                            let _ = tx.send(pam::authenticate(password));
                        });
                    }
                    Mode::Greeter { session, .. } => {
                        let Some(login) = self.login().map(str::to_owned) else {
                            self.password = password;
                            return iced::widget::operation::focus(USERNAME_ID);
                        };
                        let session = session.clone();
                        std::thread::spawn(move || {
                            let env = [
                                "XDG_SESSION_TYPE=wayland",
                                "XDG_SESSION_DESKTOP=Candle",
                                "XDG_CURRENT_DESKTOP=Candle",
                            ]
                            .map(String::from);
                            let result = greetd::login(&login, &password, &session, &env);
                            if result.is_ok() {
                                remember(&login);
                            }
                            let _ = tx.send(result.map_err(|err| err.to_string()));
                        });
                    }
                }
                self.checking = true;
                Task::perform(
                    async move { rx.await.unwrap_or_else(|_| Err("Check failed".into())) },
                    Message::Checked,
                )
            }
            Message::Checked(Ok(())) => match self.mode {
                Mode::Lock { .. } => {
                    info!("Unlocked");
                    Task::perform(set_locked_hint(false), |()| Message::UnLock)
                }
                // greetd starts the session once the greeter has exited.
                Mode::Greeter { .. } => {
                    info!("Logged in");
                    Task::done(Message::UnLock)
                }
            },
            Message::Checked(Err(err)) => {
                warn!("Authentication failed: {err}");
                self.checking = false;
                self.error = Some(match self.mode {
                    Mode::Lock { .. } => "Incorrect password".into(),
                    Mode::Greeter { .. } => err,
                });
                iced::widget::operation::focus(PASSWORD_ID)
            }
            Message::Power(power) => Task::perform(logind_power(power), |()| Message::Tick),
            Message::Accessibility(request) => match (request.action, request.target_node.0) {
                (a11y::Action::Click, id) if id == RESTART => self.handle(Message::Power(Power::Restart)),
                (a11y::Action::Click, id) if id == SHUT_DOWN => self.handle(Message::Power(Power::ShutDown)),
                (a11y::Action::Click | a11y::Action::Focus, id) if id >= USERS => {
                    self.handle(Message::SelectUser((id - USERS) as usize))
                }
                (a11y::Action::Focus | a11y::Action::Click, PASSWORD | USERNAME) => {
                    self.handle(Message::Focus)
                }
                _ => Task::none(),
            },
            Message::ToggleScreenReader => match self.mode {
                // In a session, Super+Alt+S is the compositor's (it toggles
                // the user's setting, and the shell runs Orca).
                Mode::Lock { .. } => Task::none(),
                Mode::Greeter { .. } => {
                    let reader = self.screen_reader.get_or_insert_with(Default::default);
                    let on = !reader.is_on();
                    reader.set(on);
                    Task::future(screen_reader::set_accessibility(on)).discard()
                }
            },
            Message::UnLock => Task::none(),
        }
    }

    /// The login name the password is for.
    fn login(&self) -> Option<&str> {
        match &self.mode {
            Mode::Lock { .. } => None,
            Mode::Greeter { users, selected, username, .. } => match users.get(*selected) {
                Some(user) => Some(&user.login),
                None => Some(username.trim()).filter(|name| !name.is_empty()),
            },
        }
    }

    fn focus_target(&self) -> &'static str {
        match &self.mode {
            Mode::Greeter { users, selected, username, .. }
                if users.get(*selected).is_none() && username.trim().is_empty() =>
            {
                USERNAME_ID
            }
            _ => PASSWORD_ID,
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            iced::time::every(Duration::from_secs(1)).map(|_| Message::Tick),
            a11y::actions().map(Message::Accessibility),
            // Lock surfaces appear after boot; focus the field as they do,
            // and whenever a click might have taken focus away.
            event::listen_with(|event, _, _| match event {
                // At the login screen there is no shell to turn the screen
                // reader on (in a session the compositor's binding does).
                Event::Keyboard(iced::keyboard::Event::KeyPressed { key, modifiers, .. })
                    if modifiers.logo()
                        && modifiers.alt()
                        && key.as_ref() == iced::keyboard::Key::Character("s") =>
                {
                    Some(Message::ToggleScreenReader)
                }
                Event::Window(iced::window::Event::Opened { .. })
                | Event::Mouse(iced::mouse::Event::ButtonReleased(_))
                | Event::Touch(iced::touch::Event::FingerLifted { .. }) => Some(Message::Focus),
                _ => None,
            }),
        ])
    }

    /// Tell screen readers what is on the screen: the time, whose account,
    /// the password field (which has focus) and any error, which is read
    /// out as soon as it appears; at login also the other people and
    /// Restart and Shut Down.
    fn describe(&mut self) {
        use a11y::{Live, NodeId, Role, button, labelled, text};

        let now = Local::now();
        let time = if self.clock_24h { now.format("%H:%M") } else { now.format("%-I:%M %p") };
        let clock = text(format!("{time}, {}", now.format("%A %-d %B")));

        let (title, name) = match &self.mode {
            Mode::Lock { name } => ("Locked", Some(name.clone())),
            Mode::Greeter { users, selected, .. } => ("Log in", users.get(*selected).map(|u| u.name.clone())),
        };
        let mut window = labelled(Role::Window, title);
        let mut nodes = vec![(NodeId(CLOCK), clock)];

        let focus = match (&self.mode, &name) {
            (Mode::Greeter { username, .. }, None) => {
                let mut field = labelled(Role::TextInput, "User name");
                field.set_value(username.clone());
                field.add_action(a11y::Action::Focus);
                nodes.push((NodeId(USERNAME), field));
                if username.trim().is_empty() { USERNAME } else { PASSWORD }
            }
            (_, Some(name)) => {
                nodes.push((NodeId(NAME), text(name.clone())));
                PASSWORD
            }
            _ => PASSWORD,
        };

        let mut password = labelled(
            Role::PasswordInput,
            match &name {
                Some(name) => format!("Password for {name}"),
                None => "Password".into(),
            },
        );
        // Say how much has been typed, never what.
        password.set_value("•".repeat(self.password.chars().count()));
        password.add_action(a11y::Action::Focus);
        if self.checking {
            password.set_disabled();
        }
        nodes.push((NodeId(PASSWORD), password));

        let hint = match (&self.error, self.checking) {
            (_, true) => "Checking…",
            (Some(error), false) => error.as_str(),
            (None, false) => "",
        };
        let mut status = text(hint);
        status.set_live(Live::Assertive);
        nodes.push((NodeId(STATUS), status));

        if let Mode::Greeter { users, selected, directory, .. } = &self.mode {
            for (index, user) in users.iter().enumerate().filter(|(i, _)| i != selected) {
                nodes.push((NodeId(USERS + index as u64), button(format!("Log in as {}", user.name))));
            }
            if *directory && *selected != users.len() {
                nodes.push((NodeId(USERS + users.len() as u64), button("Log in as another user")));
            }
            nodes.push((NodeId(RESTART), button("Restart")));
            nodes.push((NodeId(SHUT_DOWN), button("Shut Down")));
        }

        window.set_children(nodes.iter().map(|(id, _)| *id).collect::<Vec<_>>());
        nodes.insert(0, (NodeId(WINDOW), window));
        self.accessible.update(a11y::tree(nodes, NodeId(focus)));
    }

    fn view(&self, _id: Id) -> Element<'_, Message> {
        let now = Local::now();
        let time = if self.clock_24h { now.format("%H:%M") } else { now.format("%-I:%M") }.to_string();
        let date = now.format("%A %-d %B").to_string();

        let clock = column![
            text(date).size(22).font(theme::FONT_MEDIUM).color(WHITE_SOFT),
            text(time).size(104).font(theme::FONT_SEMIBOLD).color(Color::WHITE),
        ]
        .spacing(0)
        .align_x(Alignment::Center);

        let name = match &self.mode {
            Mode::Lock { name } => Some(name.as_str()),
            Mode::Greeter { users, selected, .. } => users.get(*selected).map(|u| u.name.as_str()),
        };

        let mut field = text_input("Enter Password", &self.password)
            .id(PASSWORD_ID)
            .secure(true)
            .size(14)
            .padding([8, 14])
            .width(220)
            .style(password_field);
        if !self.checking {
            field = field.on_input(Message::Input).on_submit(Message::Submit);
        }
        let hint = match (&self.error, self.checking) {
            (_, true) => "Checking…",
            (Some(error), false) => error.as_str(),
            (None, false) => "",
        };
        let mut user = column![].spacing(10).align_x(Alignment::Center);
        match name {
            Some(name) => {
                user = user
                    .push(avatar(name, 72.0))
                    .push(text(name).size(15).font(theme::FONT_SEMIBOLD).color(Color::WHITE));
            }
            // Nobody to list: type the login.
            None => {
                let username = match &self.mode {
                    Mode::Greeter { username, .. } => username.as_str(),
                    Mode::Lock { .. } => "",
                };
                let mut input = text_input("User Name", username)
                    .id(USERNAME_ID)
                    .size(14)
                    .padding([8, 14])
                    .width(220)
                    .style(password_field);
                if !self.checking {
                    input = input.on_input(Message::Username).on_submit(Message::Focus);
                }
                user = user.push(avatar("?", 72.0)).push(input);
            }
        }
        let user = user
            .push(Space::new().height(4))
            .push(field)
            .push(text(hint).size(12).color(WHITE_SOFT).height(16));

        let content = column![
            Space::new().height(Length::FillPortion(1)),
            clock,
            Space::new().height(Length::FillPortion(3)),
            user,
            Space::new().height(Length::Fixed(72.0)),
        ]
        .align_x(Alignment::Center)
        .width(Length::Fill)
        .height(Length::Fill);

        let background: Element<'_, Message> = match &self.background {
            Some(handle) => image(handle.clone())
                .content_fit(iced::ContentFit::Cover)
                .filter_method(image::FilterMethod::Linear)
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
            None => Space::new().width(Length::Fill).height(Length::Fill).into(),
        };
        let shade =
            container(Space::new().width(Length::Fill).height(Length::Fill)).style(|_| container::Style {
                background: Some(Background::Color(Color { a: 0.18, ..Color::BLACK })),
                ..Default::default()
            });
        let mut layers = stack![background, shade, content];
        if let Mode::Greeter { users, selected, directory, .. } = &self.mode {
            layers = layers.push(self.greeter_corners(users, *selected, *directory));
        }
        container(layers)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(|_| container::Style {
                background: Some(Background::Color(Color::from_rgb8(0x1c, 0x1f, 0x24))),
                ..Default::default()
            })
            .into()
    }

    /// The other people who can log in (bottom left, like Windows), with
    /// "Other user" on a computer that has joined a sign-in server, and
    /// Restart and Shut Down (bottom right).
    fn greeter_corners<'a>(
        &'a self,
        users: &'a [User],
        selected: usize,
        directory: bool,
    ) -> Element<'a, Message> {
        let mut others = column![].spacing(4);
        let entry = |picture: &str, name: &'a str, index: usize| {
            button(
                row![avatar(picture, 32.0), text(name).size(13).color(Color::WHITE)]
                    .spacing(10)
                    .align_y(Alignment::Center),
            )
            .padding([6, 10])
            .style(corner_button)
            .on_press_maybe((!self.checking).then_some(Message::SelectUser(index)))
        };
        // With nobody else and no "Other user", there is nobody to switch to.
        if users.len() > 1 || directory {
            for (index, user) in users.iter().enumerate().filter(|(i, _)| *i != selected) {
                others = others.push(entry(&user.name, &user.name, index));
            }
        }
        if directory && selected != users.len() {
            others = others.push(entry("?", "Other user", users.len()));
        }
        let power = |glyph, label, power| {
            button(
                column![glyphs::icon(glyph, 22.0, Color::WHITE), text(label).size(12).color(WHITE_SOFT)]
                    .spacing(6)
                    .align_x(Alignment::Center),
            )
            .padding([8, 10])
            .style(corner_button)
            .on_press(Message::Power(power))
        };
        let power = row![
            power(glyphs::restart(), "Restart", Power::Restart),
            power(glyphs::power(), "Shut Down", Power::ShutDown),
        ]
        .spacing(8);
        container(
            row![others, Space::new().width(Length::Fill), power].align_y(Alignment::End).width(Length::Fill),
        )
        .padding(24)
        .width(Length::Fill)
        .height(Length::Fill)
        .align_bottom(Length::Fill)
        .into()
    }
}

const WHITE_SOFT: Color = Color { r: 1.0, g: 1.0, b: 1.0, a: 0.85 };

/// A round picture with the name's initial.
fn avatar<'a>(name: &str, size: f32) -> Element<'a, Message> {
    let initial = name.chars().find(|c| c.is_alphanumeric()).unwrap_or('?').to_uppercase().to_string();
    container(text(initial).size(size * 0.42).font(theme::FONT_SEMIBOLD).color(Color::WHITE))
        .center(Length::Fixed(size))
        .style(move |_| container::Style {
            background: Some(Background::Color(Color { a: 0.28, ..Color::WHITE })),
            border: Border { radius: (size / 2.0).into(), ..Default::default() },
            ..Default::default()
        })
        .into()
}

fn password_field(_: &iced::Theme, status: text_input::Status) -> text_input::Style {
    let focused = matches!(status, text_input::Status::Focused { .. });
    text_input::Style {
        background: Background::Color(Color { a: if focused { 0.32 } else { 0.24 }, ..Color::WHITE }),
        border: Border { color: Color { a: 0.35, ..Color::WHITE }, width: 1.0, radius: 18.0.into() },
        icon: WHITE_SOFT,
        placeholder: Color { a: 0.65, ..Color::WHITE },
        value: Color::WHITE,
        selection: Color { a: 0.3, ..Color::WHITE },
    }
}

fn corner_button(_: &iced::Theme, status: button::Status) -> button::Style {
    let alpha = match status {
        button::Status::Hovered => 0.16,
        button::Status::Pressed => 0.24,
        _ => 0.0,
    };
    button::Style {
        background: Some(Background::Color(Color { a: alpha, ..Color::WHITE })),
        border: Border { radius: 10.0.into(), ..Default::default() },
        text_color: Color::WHITE,
        ..Default::default()
    }
}

/// People with a login: accounts with a normal uid and a real shell.
fn login_users() -> Vec<User> {
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    parse_users(&passwd)
}

fn parse_users(passwd: &str) -> Vec<User> {
    passwd
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            let [login, _, uid, _, gecos, _, shell] = fields[..] else { return None };
            let uid: u32 = uid.parse().ok()?;
            let shell = Path::new(shell).file_name()?.to_str()?;
            if !(1000..60000).contains(&uid) || matches!(shell, "nologin" | "false") {
                return None;
            }
            let full = gecos.split(',').next().unwrap_or("").trim();
            Some(User {
                login: login.to_owned(),
                name: if full.is_empty() { login } else { full }.to_owned(),
            })
        })
        .collect()
}

/// Someone /etc/passwd doesn't have, from the sign-in server (through NSS,
/// which remembers them while the computer is offline).
fn lookup_user(login: &str) -> Option<User> {
    let c_login = std::ffi::CString::new(login).ok()?;
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buffer = vec![0 as libc::c_char; 16 * 1024];
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: every pointer is valid for the call, and `entry`'s strings
    // point into `buffer`, which outlives their use here.
    let status = unsafe {
        libc::getpwnam_r(c_login.as_ptr(), &mut entry, buffer.as_mut_ptr(), buffer.len(), &mut found)
    };
    if status != 0 || found.is_null() || entry.pw_uid < 1000 {
        return None;
    }
    let gecos = if entry.pw_gecos.is_null() {
        String::new()
    } else {
        // SAFETY: a NUL-terminated string in `buffer`.
        unsafe { std::ffi::CStr::from_ptr(entry.pw_gecos) }.to_string_lossy().into_owned()
    };
    let full = gecos.split(',').next().unwrap_or("").trim();
    Some(User { login: login.to_owned(), name: if full.is_empty() { login } else { full }.to_owned() })
}

fn remember(login: &str) {
    if let Err(err) = std::fs::write(LAST_USER, login) {
        tracing::debug!("Cannot remember the last user: {err}");
    }
}

/// Restart or shut down through logind (or ConsoleKit2, or on FreeBSD
/// `shutdown`), which lets whoever sits at the computer do it (the
/// greeter's session is the active one).
async fn logind_power(power: Power) {
    let method = match power {
        Power::Restart => "Reboot",
        Power::ShutDown => "PowerOff",
    };
    if let Err(err) = crate::login::power_or_command(method).await {
        warn!("{method} failed: {err}");
    }
}

/// Tell logind whether the session is locked (`LockedHint`), for tools
/// that ask it. Best effort.
async fn set_locked_hint(locked: bool) {
    match tokio::time::timeout(Duration::from_secs(1), crate::login::set_locked_hint(locked)).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::debug!("SetLockedHint: {err}"),
        Err(_) => tracing::debug!("SetLockedHint timed out"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_people_not_system_accounts() {
        let passwd = "root:x:0:0:root:/root:/bin/bash\n\
            _greetd:x:110:118::/etc/greetd:/usr/sbin/nologin\n\
            freddie:x:1000:1000:Frederick Hornsby,,,:/home/freddie:/bin/bash\n\
            guest:x:1001:1001::/home/guest:/bin/zsh\n\
            backup:x:1002:1002::/home/backup:/usr/sbin/nologin\n\
            nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin\n";
        let users = parse_users(passwd);
        let names: Vec<_> = users.iter().map(|u| (u.login.as_str(), u.name.as_str())).collect();
        assert_eq!(names, [("freddie", "Frederick Hornsby"), ("guest", "guest")]);
    }

    #[test]
    fn looks_up_people_not_system_accounts() {
        // Everywhere has root, and nobody has this.
        assert!(lookup_user("root").is_none());
        assert!(lookup_user("no-such-person-at-all").is_none());
        assert!(lookup_user("bad\0name").is_none());
    }
}
