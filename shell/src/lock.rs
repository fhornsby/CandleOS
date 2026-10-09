//! The lock screen: `lindos-shell lock`.
//!
//! Runs as its own process on `ext-session-lock-v1`, so if it crashes the
//! session stays locked (the compositor keeps an opaque cover until a new
//! locker connects). Laid out like the macOS lock screen: the time over a
//! blurred wallpaper, the user's picture and a password field below. The
//! password is checked through PAM on a worker thread.

use std::time::Duration;

use chrono::Local;
use iced::{
    Alignment, Background, Border, Color, Element, Event, Length, Subscription, Task, event,
    futures::channel::oneshot,
    widget::{Space, column, container, image, stack, text, text_input},
    window::Id,
};
use iced_sessionlock::{settings::Settings, to_session_message};
use tracing::{info, warn};

use crate::{config::Config, pam, theme, wallpaper};

const PASSWORD_ID: &str = "lock-password";

#[to_session_message]
#[derive(Debug, Clone)]
enum Message {
    Tick,
    Input(String),
    Submit,
    Checked(Result<(), String>),
    Focus,
}

struct Lock {
    background: Option<image::Handle>,
    name: String,
    password: String,
    checking: bool,
    error: Option<String>,
    clock_24h: bool,
}

pub fn run() -> anyhow::Result<()> {
    let config = Config::load();
    // No copy/paste on the lock screen.
    iced_sessionlock::disable_clipboard();
    iced_sessionlock::application(
        move || {
            let lock = Lock {
                background: wallpaper::blurred(crate::effective_wallpaper(&config, &crate::desktop::load())),
                name: crate::user_name(),
                password: String::new(),
                checking: false,
                error: None,
                clock_24h: config.clock_24h,
            };
            let hint = Task::perform(set_locked_hint(true), |()| Message::Tick);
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
        match message {
            Message::Tick => Task::none(),
            Message::Focus => iced::widget::operation::focus(PASSWORD_ID),
            Message::Input(password) => {
                self.password = password;
                self.error = None;
                Task::none()
            }
            Message::Submit if self.checking || self.password.is_empty() => Task::none(),
            Message::Submit => {
                self.checking = true;
                let password = std::mem::take(&mut self.password);
                let (tx, rx) = oneshot::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(pam::authenticate(password));
                });
                Task::perform(
                    async move { rx.await.unwrap_or_else(|_| Err("Check failed".into())) },
                    Message::Checked,
                )
            }
            Message::Checked(Ok(())) => {
                info!("Unlocked");
                Task::perform(set_locked_hint(false), |()| Message::UnLock)
            }
            Message::Checked(Err(err)) => {
                warn!("Authentication failed: {err}");
                self.checking = false;
                self.error = Some("Incorrect password".into());
                iced::widget::operation::focus(PASSWORD_ID)
            }
            Message::UnLock => Task::none(),
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            iced::time::every(Duration::from_secs(1)).map(|_| Message::Tick),
            // Lock surfaces appear after boot; focus the field as they do,
            // and whenever a click might have taken focus away.
            event::listen_with(|event, _, _| match event {
                Event::Window(iced::window::Event::Opened { .. })
                | Event::Mouse(iced::mouse::Event::ButtonReleased(_))
                | Event::Touch(iced::touch::Event::FingerLifted { .. }) => Some(Message::Focus),
                _ => None,
            }),
        ])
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

        let initial =
            self.name.chars().find(|c| c.is_alphanumeric()).unwrap_or('?').to_uppercase().to_string();
        let avatar = container(text(initial).size(30).font(theme::FONT_SEMIBOLD).color(Color::WHITE))
            .center(Length::Fixed(72.0))
            .style(|_| container::Style {
                background: Some(Background::Color(Color { a: 0.28, ..Color::WHITE })),
                border: Border { radius: 36.0.into(), ..Default::default() },
                ..Default::default()
            });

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
        let user = column![
            avatar,
            text(&self.name).size(15).font(theme::FONT_SEMIBOLD).color(Color::WHITE),
            Space::new().height(4),
            field,
            text(hint).size(12).color(WHITE_SOFT).height(16),
        ]
        .spacing(10)
        .align_x(Alignment::Center);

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
        container(stack![background, shade, content])
            .width(Length::Fill)
            .height(Length::Fill)
            .style(|_| container::Style {
                background: Some(Background::Color(Color::from_rgb8(0x1c, 0x1f, 0x24))),
                ..Default::default()
            })
            .into()
    }
}

const WHITE_SOFT: Color = Color { r: 1.0, g: 1.0, b: 1.0, a: 0.85 };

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

/// Tell logind whether the session is locked (`LockedHint`), for tools
/// that ask it. Best effort.
async fn set_locked_hint(locked: bool) {
    let call = async {
        let connection = zbus::Connection::system().await?;
        connection
            .call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1/session/auto",
                Some("org.freedesktop.login1.Session"),
                "SetLockedHint",
                &(locked),
            )
            .await?;
        zbus::Result::Ok(())
    };
    match tokio::time::timeout(Duration::from_secs(1), call).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::debug!("SetLockedHint: {err}"),
        Err(_) => tracing::debug!("SetLockedHint timed out"),
    }
}
