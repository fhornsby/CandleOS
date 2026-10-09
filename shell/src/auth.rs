//! The password dialog of the polkit agent (see `polkit.rs`): a card in the
//! middle of a dimmed screen, like macOS's "wants to make changes" sheet.

use iced::{
    Alignment, Background, Color, Element, Length, Task,
    widget::{Space, button, column, container, mouse_area, row, text, text_input},
    window::Id,
};
use iced_layershell::reexport::{Anchor, KeyboardInteractivity, Layer, NewLayerShellSettings, OutputOption};

use crate::{
    Message, Shell,
    glyphs::{self, icon},
    polkit::{self, Event, Reply, Request},
    theme,
};

pub const INPUT_ID: &str = "auth-password";
const WIDTH: f32 = 380.0;

pub struct AuthDialog {
    pub surface: Id,
    request: Request,
    /// The helper's current question, and whether to show what is typed.
    prompt: Option<(String, bool)>,
    input: String,
    /// A message from PAM or about a failed attempt; true for errors.
    note: Option<(String, bool)>,
}

impl AuthDialog {
    pub fn request(&self) -> Request {
        self.request.clone()
    }
}

impl Shell {
    pub fn polkit_event(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Begin(request) => {
                if self.auth.is_some() {
                    self.auth_queue.push(request);
                    Task::none()
                } else {
                    self.open_auth(request)
                }
            }
            Event::Prompt { id, prompt, echo } => {
                let Some(auth) = self.auth.as_mut().filter(|a| a.request.id == id) else {
                    return Task::none();
                };
                auth.prompt = Some((prompt, echo));
                iced::widget::operation::focus(INPUT_ID)
            }
            Event::Message { id, text, error } => {
                if let Some(auth) = self.auth.as_mut().filter(|a| a.request.id == id) {
                    auth.note = Some((text, error));
                }
                Task::none()
            }
            Event::Failed { id } => {
                if let Some(auth) = self.auth.as_mut().filter(|a| a.request.id == id) {
                    auth.note = Some(("Incorrect password. Try again.".into(), true));
                    auth.input.clear();
                }
                Task::none()
            }
            Event::End { id } => {
                self.auth_queue.retain(|r| r.id != id);
                match self.auth.take_if(|a| a.request.id == id) {
                    Some(auth) => {
                        let close = iced::window::close(auth.surface);
                        match (!self.auth_queue.is_empty()).then(|| self.auth_queue.remove(0)) {
                            Some(next) => close.chain(self.open_auth(next)),
                            None => close,
                        }
                    }
                    None => Task::none(),
                }
            }
        }
    }

    pub fn reopen_auth(&mut self, request: Request) -> Task<Message> {
        self.open_auth(request)
    }

    fn open_auth(&mut self, request: Request) -> Task<Message> {
        let surface = Id::unique();
        self.auth = Some(AuthDialog { surface, request, prompt: None, input: String::new(), note: None });
        Task::batch([self.close_menu(), self.close_quick(), self.close_task_menu()]).chain(Task::done(
            Message::NewLayerShell {
                settings: NewLayerShellSettings {
                    size: None,
                    layer: Layer::Overlay,
                    anchor: Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right,
                    // Over the taskbar too.
                    exclusive_zone: Some(-1),
                    margin: None,
                    keyboard_interactivity: KeyboardInteractivity::Exclusive,
                    output_option: OutputOption::LastOutput,
                    events_transparent: false,
                    namespace: Some("lindos-auth".into()),
                },
                id: surface,
            },
        ))
    }

    pub fn auth_input(&mut self, input: String) -> Task<Message> {
        if let Some(auth) = &mut self.auth {
            auth.input = input;
        }
        Task::none()
    }

    pub fn auth_submit(&mut self) -> Task<Message> {
        let Some(auth) = &mut self.auth else {
            return Task::none();
        };
        // Only while the helper is waiting for an answer.
        if auth.prompt.take().is_none() {
            return Task::none();
        }
        auth.note = None;
        polkit::reply(auth.request.id, Reply::Response(std::mem::take(&mut auth.input)));
        Task::none()
    }

    pub fn auth_cancel(&mut self) -> Task<Message> {
        if let Some(auth) = &self.auth {
            polkit::reply(auth.request.id, Reply::Cancel);
        }
        Task::none()
    }

    pub fn auth_view<'a>(&'a self, auth: &'a AuthDialog) -> Element<'a, Message> {
        let badge = container(icon(glyphs::lock(), 26.0, Color::WHITE))
            .center(Length::Fixed(52.0))
            .style(theme::tile_badge(true));
        let who = if auth.request.is_other_user {
            format!("Enter the password of {}, an administrator.", auth.request.user)
        } else {
            "Enter your password to allow this.".to_owned()
        };

        let waiting = auth.prompt.is_none();
        let (placeholder, echo) = match &auth.prompt {
            Some((prompt, echo)) => (prompt.trim().trim_end_matches(':').trim().to_owned(), *echo),
            None => ("Password".to_owned(), false),
        };
        let mut field = text_input(&placeholder, &auth.input)
            .id(INPUT_ID)
            .secure(!echo)
            .size(14)
            .padding([8, 12])
            .style(theme::search_field);
        if !waiting {
            field = field.on_input(Message::AuthInput).on_submit(Message::AuthSubmit);
        }

        let note: Element<'a, Message> = match &auth.note {
            _ if waiting && auth.note.is_none() && !auth.input.is_empty() => text("Checking…")
                .size(12)
                .color(theme::text_secondary())
                .into(),
            Some((note, error)) => text(note)
                .size(12)
                .color(if *error { Color::from_rgb8(0xff, 0x3b, 0x30) } else { theme::text_secondary() })
                .into(),
            None => Space::new().height(14).into(),
        };

        let mut allow = button(text("Authenticate").size(13).font(theme::FONT_MEDIUM).color(Color::WHITE))
            .padding([7, 16])
            .style(theme::selected_row);
        if !waiting {
            allow = allow.on_press(Message::AuthSubmit);
        }
        let cancel = button(text("Cancel").size(13).font(theme::FONT_MEDIUM))
            .padding([7, 16])
            .style(theme::action_button)
            .on_press(Message::AuthCancel);

        let card = container(
            column![
                badge,
                text("Authentication Required").size(16).font(theme::FONT_SEMIBOLD),
                text(&auth.request.message).size(13).align_x(Alignment::Center).width(Length::Fill),
                text(who).size(12).color(theme::text_secondary()).align_x(Alignment::Center).width(Length::Fill),
                Space::new().height(4),
                field,
                note,
                row![Space::new().width(Length::Fill), cancel, allow].spacing(8),
            ]
            .spacing(10)
            .align_x(Alignment::Center),
        )
        .padding(24)
        .width(Length::Fixed(WIDTH))
        .style(theme::popover);

        // Clicks on the dimmed screen do nothing: the request must be answered.
        mouse_area(
            container(card)
                .center(Length::Fill)
                .style(|_| container::Style {
                    background: Some(Background::Color(Color { a: 0.35, ..Color::BLACK })),
                    ..Default::default()
                }),
        )
        .on_press(Message::Ignore)
        .into()
    }
}
