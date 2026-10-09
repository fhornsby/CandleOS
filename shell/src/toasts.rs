//! Notification toasts, stacked above the taskbar at the bottom right (the
//! Windows position), styled like the other shell panels.

use std::time::{Duration, Instant};

use iced::{
    Alignment, Element, Length, Padding, Task,
    widget::{Column, Space, button, column, container, image, mouse_area, row, space, text},
    window::Id,
};
use iced_layershell::reexport::{Anchor, KeyboardInteractivity, Layer, NewLayerShellSettings, OutputOption};

use crate::{
    Icon, Message, Shell,
    glyphs::{self, icon},
    notifications::{CloseReason, Image, Notification},
    theme,
};

pub const WIDTH: f32 = 360.0;
/// Room for the shadow around the toasts, inside the surface.
const PAD: f32 = 18.0;
const GAP: f32 = 10.0;
const MAX_VISIBLE: usize = 4;
const ICON: f32 = 36.0;
/// Characters per body line, for the height estimate.
const LINE_CHARS: usize = 44;
const MAX_BODY_LINES: usize = 3;

pub struct Toast {
    pub notification: Notification,
    pub shown: Instant,
    icon: Option<Icon>,
}

fn body_lines(body: &str) -> usize {
    if body.is_empty() {
        return 0;
    }
    body.lines().map(|l| l.chars().count().div_ceil(LINE_CHARS).max(1)).sum::<usize>().min(MAX_BODY_LINES)
}

/// Body text cut to what fits in the toast.
fn clipped_body(body: &str) -> String {
    let limit = LINE_CHARS * MAX_BODY_LINES;
    if body.chars().count() <= limit {
        body.to_owned()
    } else {
        body.chars().take(limit - 1).collect::<String>() + "…"
    }
}

/// Height of a toast; the view uses exactly this.
fn toast_height(n: &Notification) -> f32 {
    let actions = n.actions.iter().any(|(k, _)| k != "default");
    14.0 + 16.0 + 4.0 + 18.0 + body_lines(&n.body) as f32 * 18.0 + if actions { 40.0 } else { 0.0 } + 14.0
}

impl Shell {
    fn toast_icon(&self, n: &Notification) -> Option<Icon> {
        match &n.image {
            Some(Image::Pixels { width, height, rgba }) => {
                Some(Icon::Raster(image::Handle::from_rgba(*width, *height, rgba.as_ref().clone())))
            }
            Some(Image::Icon(name)) => {
                let path = name.strip_prefix("file://").unwrap_or(name);
                let path = if path.starts_with('/') {
                    Some(std::path::PathBuf::from(path)).filter(|p| p.exists())
                } else {
                    crate::apps::find_icon(path, &self.icon_theme)
                };
                path.map(|p| {
                    if p.extension().is_some_and(|e| e == "svg") {
                        Icon::Vector(iced::widget::svg::Handle::from_path(p))
                    } else {
                        Icon::Raster(image::Handle::from_path(p))
                    }
                })
            }
            None => None,
        }
        .or_else(|| {
            // The sending app's own icon, if we know the app.
            let name = n.app_name.to_lowercase();
            self.apps
                .iter()
                .position(|a| a.name.to_lowercase() == name || a.id.to_lowercase() == name)
                .map(|i| self.icon(i).clone())
        })
    }

    pub fn show_toast(&mut self, notification: Notification) -> Task<Message> {
        // Do Not Disturb lets only critical notifications through.
        if self.do_not_disturb && !notification.critical {
            return Task::none();
        }
        let icon = self.toast_icon(&notification);
        let toast = Toast { notification, shown: Instant::now(), icon };
        // Replacing keeps the position.
        if let Some(existing) = self.toasts.iter_mut().find(|t| t.notification.id == toast.notification.id) {
            *existing = toast;
        } else {
            self.toasts.push(toast);
        }
        let mut tasks = Vec::new();
        while self.toasts.len() > MAX_VISIBLE {
            let old = self.toasts.remove(0);
            tasks.push(self.signal_closed(old.notification.id, CloseReason::Expired));
        }
        tasks.push(self.sync_toast_surface());
        Task::batch(tasks)
    }

    pub fn close_toast(&mut self, id: u32, reason: CloseReason) -> Task<Message> {
        let Some(index) = self.toasts.iter().position(|t| t.notification.id == id) else {
            return Task::none();
        };
        self.toasts.remove(index);
        Task::batch([self.signal_closed(id, reason), self.sync_toast_surface()])
    }

    pub fn toast_action(&mut self, id: u32, key: String) -> Task<Message> {
        let signal = match self.notification_bus.clone() {
            Some(bus) => Task::future(bus.action(id, key)).discard(),
            None => Task::none(),
        };
        Task::batch([signal, self.close_toast(id, CloseReason::Dismissed)])
    }

    /// Drop toasts whose time is up.
    pub fn expire_toasts(&mut self) -> Task<Message> {
        let now = Instant::now();
        let expired: Vec<u32> = self
            .toasts
            .iter()
            .filter(|t| t.notification.timeout.is_some_and(|d| now.duration_since(t.shown) >= d))
            .map(|t| t.notification.id)
            .collect();
        Task::batch(expired.into_iter().map(|id| self.close_toast(id, CloseReason::Expired)))
    }

    pub fn toasts_need_timer(&self) -> bool {
        self.toasts.iter().any(|t| t.notification.timeout.is_some())
    }

    fn signal_closed(&self, id: u32, reason: CloseReason) -> Task<Message> {
        match self.notification_bus.clone() {
            Some(bus) => Task::future(bus.closed(id, reason)).discard(),
            None => Task::none(),
        }
    }

    fn toasts_size(&self) -> (u32, u32) {
        let content: f32 = self.toasts.iter().map(|t| toast_height(&t.notification)).sum::<f32>()
            + GAP * self.toasts.len().saturating_sub(1) as f32;
        ((WIDTH + 2.0 * PAD) as u32, (content + 2.0 * PAD).ceil() as u32)
    }

    /// Open, resize or close the toast surface to fit the toasts.
    fn sync_toast_surface(&mut self) -> Task<Message> {
        match (self.toast_surface, self.toasts.is_empty()) {
            (Some(id), true) => {
                self.toast_surface = None;
                iced::window::close(id)
            }
            (Some(id), false) => Task::done(Message::SizeChange { id, size: self.toasts_size() }),
            (None, true) => Task::none(),
            (None, false) => {
                let id = Id::unique();
                self.toast_surface = Some(id);
                // Pull the surface's shadow room over the screen edge.
                let margin = (crate::start_menu::GAP - PAD) as i32;
                Task::done(Message::NewLayerShell {
                    settings: NewLayerShellSettings {
                        size: Some(self.toasts_size()),
                        layer: Layer::Top,
                        anchor: Anchor::Bottom | Anchor::Right,
                        exclusive_zone: None,
                        margin: Some((0, margin, margin, 0)),
                        keyboard_interactivity: KeyboardInteractivity::None,
                        output_option: OutputOption::LastOutput,
                        events_transparent: false,
                        namespace: Some("lindos-notifications".into()),
                    },
                    id,
                })
            }
        }
    }

    pub fn toasts_view(&self) -> Element<'_, Message> {
        let mut list = Column::new().spacing(GAP);
        for toast in &self.toasts {
            list = list.push(self.toast(toast));
        }
        container(list)
            .padding(PAD)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_bottom(Length::Fill)
            .into()
    }

    fn toast<'a>(&'a self, toast: &'a Toast) -> Element<'a, Message> {
        let n = &toast.notification;
        let id = n.id;
        let picture: Element<'a, Message> = match &toast.icon {
            Some(icon) => icon.view(ICON),
            None => Icon::Letter(if n.app_name.is_empty() { n.summary.clone() } else { n.app_name.clone() })
                .view(ICON),
        };
        let close = button(icon(glyphs::close(), 10.0, theme::text_secondary()))
            .padding(5)
            .style(theme::ghost(10.0, false))
            .on_press(Message::ToastClose(id));
        let header = row![
            text(if n.app_name.is_empty() { "Notification".to_owned() } else { n.app_name.clone() })
                .size(11)
                .color(theme::text_secondary()),
            space::horizontal(),
            close,
        ]
        .align_y(Alignment::Center)
        .height(16);
        let mut texts = column![
            header,
            Space::new().height(4),
            text(&n.summary).size(13).font(theme::FONT_SEMIBOLD).height(18)
        ];
        if !n.body.is_empty() {
            let lines = body_lines(&n.body) as f32;
            texts = texts.push(
                text(clipped_body(&n.body)).size(13).color(theme::text_secondary()).height(lines * 18.0),
            );
        }
        let actions: Vec<_> = n.actions.iter().filter(|(k, _)| k != "default").take(3).collect();
        if !actions.is_empty() {
            let mut buttons = row![].spacing(8);
            for (key, label) in actions {
                buttons = buttons.push(
                    button(text(label.clone()).size(12).font(theme::FONT_MEDIUM).align_x(Alignment::Center))
                        .padding([6, 12])
                        .width(Length::Fill)
                        .style(theme::action_button)
                        .on_press(Message::ToastAction(id, key.clone())),
                );
            }
            texts = texts.push(container(buttons).padding(Padding { top: 10.0, ..Padding::ZERO }));
        }
        let card = container(row![picture, texts.width(Length::Fill)].spacing(12))
            .padding(14)
            .width(WIDTH)
            .height(toast_height(n))
            .style(theme::panel);
        // Clicking the toast runs its default action, or just dismisses it.
        let click = if n.has_default_action() {
            Message::ToastAction(id, "default".into())
        } else {
            Message::ToastClose(id)
        };
        mouse_area(card).on_press(click).into()
    }
}

/// Subscription ticking while toasts can expire.
pub fn timer() -> iced::Subscription<Message> {
    iced::time::every(Duration::from_millis(500)).map(|_| Message::ToastTick)
}
