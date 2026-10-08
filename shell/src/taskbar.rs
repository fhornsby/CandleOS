//! The taskbar: start button, search, pinned and running apps, clock.

use iced::{
    Alignment, Element, Length,
    widget::{Space, button, column, container, mouse_area, row, space, svg, text},
};

use crate::{
    Icon, Message, Shell, TaskItem,
    glyphs::{self, icon},
    theme,
};

const ICON_SIZE: f32 = 26.0;

impl Shell {
    pub fn taskbar(&self) -> Element<'_, Message> {
        let menu_open = self.menu.is_some();

        let start = button(svg(glyphs::lindos_logo()).width(28).height(28))
            .padding(8)
            .style(theme::ghost(10.0, menu_open))
            .on_press(Message::ToggleMenu);

        let search = button(
            row![
                icon(glyphs::search(), 15.0, theme::TEXT_SECONDARY),
                text("Search apps and files").size(13).color(theme::TEXT_SECONDARY),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        )
        .padding([8, 14])
        .width(230)
        .style(theme::search_pill)
        .on_press(Message::ToggleMenu);

        let items = row(self.task_items().into_iter().map(|item| self.task_button(item)))
            .spacing(2)
            .align_y(Alignment::Center);

        let clock = column![
            text(self.clock_time()).size(13).font(theme::FONT_MEDIUM),
            text(self.now.format("%a %-d %b").to_string()).size(11).color(theme::TEXT_SECONDARY),
        ]
        .align_x(Alignment::End)
        .spacing(1);

        let bar = row![
            start,
            search,
            Space::new().width(6),
            items,
            space::horizontal(),
            self.status_button(),
            container(clock).padding([0, 10]),
        ]
        .spacing(6)
        .padding([0, 8])
        .align_y(Alignment::Center)
        .height(Length::Fill);

        container(bar).width(Length::Fill).height(Length::Fill).style(theme::taskbar).into()
    }

    fn task_button(&self, item: TaskItem) -> Element<'_, Message> {
        let fallback;
        let app_icon = match item.app {
            Some(index) => self.icon(index),
            None => {
                let name = item
                    .windows
                    .first()
                    .map(|w| if w.app_id.is_empty() { w.title.as_str() } else { w.app_id.as_str() });
                fallback = Icon::Letter(name.unwrap_or("?").to_owned());
                &fallback
            }
        };

        let focused = item.windows.iter().any(|w| w.activated && !w.minimized);
        let indicator: Element<'_, Message> = if focused {
            container(Space::new()).width(16).height(3).style(theme::indicator(theme::ACCENT)).into()
        } else if !item.windows.is_empty() {
            container(Space::new()).width(5).height(3).style(theme::indicator(theme::RUNNING_DOT)).into()
        } else {
            Space::new().height(3).into()
        };

        let content = column![app_icon.view(ICON_SIZE), indicator].spacing(4).align_x(Alignment::Center);
        let key = item.key.clone();
        let button = button(content)
            .padding(iced::Padding { top: 7.0, bottom: 3.0, left: 9.0, right: 9.0 })
            .style(theme::ghost(theme::RADIUS_CONTROL, focused))
            .on_press(Message::TaskbarClick(key.clone()));
        let mut area = mouse_area(button);
        if item.app.is_some() {
            area = area.on_middle_press(Message::TaskbarNewInstance(key));
        }
        area.into()
    }

    fn clock_time(&self) -> String {
        if self.config.clock_24h {
            self.now.format("%H:%M").to_string()
        } else {
            self.now.format("%-I:%M %p").to_string()
        }
    }
}
