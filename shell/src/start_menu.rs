//! The start menu: Windows 10 layout (rail, A–Z app list, pinned tiles)
//! with a macOS finish (light sidebar, white content, soft shadow).

use iced::{
    Alignment, Element, Length, Padding,
    widget::{
        Column, Space, button, column, container, mouse_area, row, scrollable, space, stack, svg, text,
        text_input, tooltip,
    },
};

use crate::{
    Menu, Message, Place, PowerAction, Shell,
    glyphs::{self, icon},
    taskbar, theme,
};

pub const SEARCH_ID: &str = "start-menu-search";

const PANEL_WIDTH: f32 = 720.0;
const PANEL_HEIGHT: f32 = 600.0;
/// Room around the panel for its shadow, inside the surface.
pub const SHADOW_PAD: f32 = 28.0;
/// Distance between the panel and the screen edge / taskbar.
pub const GAP: f32 = 10.0;

/// Size of the panel surface, shadow room included.
pub fn surface_size() -> (u32, u32) {
    ((PANEL_WIDTH + 2.0 * SHADOW_PAD) as u32, (PANEL_HEIGHT + 2.0 * SHADOW_PAD) as u32)
}

/// Layer surface settings of the click-catching backdrop behind a popup
/// panel (start menu, quick settings).
pub fn backdrop_surface() -> iced_layershell::reexport::NewLayerShellSettings {
    use iced_layershell::reexport::{
        Anchor, KeyboardInteractivity, Layer, NewLayerShellSettings, OutputOption,
    };
    NewLayerShellSettings {
        size: None,
        layer: Layer::Top,
        anchor: Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right,
        // Zero: stay clear of the taskbar so it remains clickable.
        exclusive_zone: None,
        margin: None,
        keyboard_interactivity: KeyboardInteractivity::None,
        output_option: OutputOption::LastOutput,
        events_transparent: false,
        namespace: Some("lindos-start-menu-backdrop".into()),
    }
}

/// The transparent surface around the panel: a click there closes the menu.
pub fn backdrop<'a>() -> Element<'a, Message> {
    mouse_area(Space::new().width(Length::Fill).height(Length::Fill)).on_press(Message::CloseMenu).into()
}
const RAIL_WIDTH: f32 = 56.0;
const LIST_WIDTH: f32 = 272.0;
const GRID_COLUMNS: usize = 4;
const CONTEXT_WIDTH: f32 = 200.0;
const CONTEXT_HEIGHT: f32 = 2.0 * 34.0 + 10.0;

impl Shell {
    pub fn start_menu<'a>(&'a self, menu: &'a Menu) -> Element<'a, Message> {
        let left =
            container(row![self.rail(), self.app_column(menu)]).height(Length::Fill).style(theme::sidebar);
        let divider = container(Space::new())
            .width(1)
            .height(Length::Fill)
            .style(|_| container::Style { background: Some(theme::separator().into()), ..Default::default() });
        let right = if menu.query.trim().is_empty() { self.pinned_grid() } else { self.best_match(menu) };
        let content = row![left, divider, right].height(Length::Fill);

        let mut layers = stack![content].width(Length::Fill).height(Length::Fill);
        if menu.power_open {
            layers = layers
                .push(
                    mouse_area(Space::new().width(Length::Fill).height(Length::Fill))
                        .on_press(Message::TogglePower),
                )
                .push(
                    container(self.power_menu())
                        .padding(Padding { left: RAIL_WIDTH - 4.0, bottom: 10.0, ..Padding::ZERO })
                        .align_bottom(Length::Fill)
                        .align_left(Length::Fill),
                );
        }

        if let Some((index, at)) = menu.context {
            let app = &self.apps[index];
            let pinned = self.is_pinned(&app.id);
            let (pin_label, pin) =
                if pinned { ("Unpin from taskbar", false) } else { ("Pin to taskbar", true) };
            let entries = column![
                taskbar::menu_entry("Open".to_owned(), Message::Launch(index)),
                taskbar::menu_entry(pin_label.to_owned(), Message::SetPinned(app.id.clone(), pin)),
            ];
            let at = taskbar::clamp_menu(at, CONTEXT_WIDTH, CONTEXT_HEIGHT, (PANEL_WIDTH, PANEL_HEIGHT));
            layers = layers
                .push(
                    mouse_area(Space::new().width(Length::Fill).height(Length::Fill))
                        .on_press(Message::CloseAppContext)
                        .on_right_press(Message::CloseAppContext),
                )
                .push(
                    container(container(entries).padding(5).width(CONTEXT_WIDTH).style(theme::popover))
                        .padding(Padding { left: at.x, top: at.y, ..Padding::ZERO }),
                );
        }
        // Where a right click opens the app's menu.
        let layers = mouse_area(layers).on_move(Message::MenuCursor);

        let panel = container(layers).width(PANEL_WIDTH).height(PANEL_HEIGHT).clip(true).style(theme::panel);
        container(panel).padding(SHADOW_PAD).into()
    }

    fn rail(&self) -> Element<'_, Message> {
        let initial = self.user_name.chars().next().unwrap_or('?').to_uppercase().to_string();
        let avatar = container(text(initial).size(14).font(theme::FONT_SEMIBOLD))
            .center(Length::Fixed(30.0))
            .style(theme::avatar);
        let avatar = tip(
            button(avatar)
                .padding(5)
                .style(theme::ghost(theme::RADIUS_CONTROL, false))
                .on_press(Message::OpenSettings),
            &self.user_name,
        );

        column![
            avatar,
            space::vertical(),
            rail_button(glyphs::documents(), "Documents", Message::Open(Place::Documents)),
            rail_button(glyphs::pictures(), "Pictures", Message::Open(Place::Pictures)),
            rail_button(glyphs::downloads(), "Downloads", Message::Open(Place::Downloads)),
            rail_button(glyphs::settings(), "Settings", Message::OpenSettings),
            rail_button(glyphs::power(), "Power", Message::TogglePower),
        ]
        .width(RAIL_WIDTH)
        .height(Length::Fill)
        .padding([12, 0])
        .spacing(2)
        .align_x(Alignment::Center)
        .into()
    }

    fn app_column<'a>(&'a self, menu: &'a Menu) -> Element<'a, Message> {
        let search = text_input("Search", &menu.query)
            .id(SEARCH_ID)
            .on_input(Message::Query)
            .on_submit(Message::LaunchSelected)
            .padding(Padding { top: 8.0, bottom: 8.0, left: 32.0, right: 12.0 })
            .size(13)
            .style(theme::search_field);
        let search = stack![
            search,
            container(icon(glyphs::search(), 14.0, theme::text_secondary()))
                .padding(Padding { left: 11.0, ..Padding::ZERO })
                .align_y(Alignment::Center)
                .height(Length::Fill),
        ];

        let list: Element<'a, Message> =
            if menu.query.trim().is_empty() { self.all_apps() } else { self.results(menu) };

        column![
            container(search).padding(Padding { top: 14.0, bottom: 8.0, left: 4.0, right: 12.0 }),
            scrollable(container(list).padding(Padding { right: 12.0, bottom: 8.0, ..Padding::ZERO }))
                .height(Length::Fill)
                .direction(scrollable::Direction::Vertical(
                    scrollable::Scrollbar::new().width(4).scroller_width(4)
                )),
        ]
        .width(LIST_WIDTH)
        .into()
    }

    /// A–Z list with letter headers, like Windows 10.
    fn all_apps(&self) -> Element<'_, Message> {
        let mut list = Column::new().spacing(1);
        let mut current: Option<char> = None;
        for (index, app) in self.apps.iter().enumerate() {
            let first = app.name.chars().next().map(|c| c.to_ascii_uppercase()).unwrap_or('#');
            let letter = if first.is_ascii_alphabetic() { first } else { '#' };
            if current != Some(letter) {
                current = Some(letter);
                list = list.push(
                    container(
                        text(letter.to_string())
                            .size(12)
                            .font(theme::FONT_SEMIBOLD)
                            .color(theme::text_secondary()),
                    )
                    .padding(Padding { top: 10.0, bottom: 4.0, left: 10.0, right: 0.0 }),
                );
            }
            list = list.push(self.app_row(index, false));
        }
        list.into()
    }

    fn results<'a>(&'a self, menu: &'a Menu) -> Element<'a, Message> {
        let results = self.search(&menu.query);
        if results.is_empty() {
            return container(text("No results").size(13).color(theme::text_secondary()))
                .padding([16, 10])
                .into();
        }
        let mut list = Column::new().spacing(1).push(
            container(text("Apps").size(12).font(theme::FONT_SEMIBOLD).color(theme::text_secondary()))
                .padding(Padding { top: 6.0, bottom: 4.0, left: 10.0, right: 0.0 }),
        );
        for (position, index) in results.into_iter().enumerate() {
            list = list.push(self.app_row(index, position == menu.selected));
        }
        list.into()
    }

    fn app_row(&self, index: usize, selected: bool) -> Element<'_, Message> {
        let app = &self.apps[index];
        let label = text(&app.name).size(13).color(if selected { iced::Color::WHITE } else { theme::text() });
        let row = button(row![self.icon(index).view(26.0), label].spacing(10).align_y(Alignment::Center))
            .padding([5, 8])
            .width(Length::Fill)
            .style(move |theme_, status| {
                if selected {
                    theme::selected_row(theme_, status)
                } else {
                    theme::ghost(theme::RADIUS_CONTROL, false)(theme_, status)
                }
            })
            .on_press(Message::Launch(index));
        mouse_area(row).on_right_press(Message::AppContext(index)).into()
    }

    fn pinned_grid(&self) -> Element<'_, Message> {
        let pinned: Vec<usize> = self.pinned.iter().filter_map(|id| self.app_index(id)).collect();
        let mut grid = Column::new().spacing(6);
        for chunk in pinned.chunks(GRID_COLUMNS) {
            let mut tiles = row![].spacing(6);
            for &index in chunk {
                tiles = tiles.push(self.tile(index));
            }
            for _ in chunk.len()..GRID_COLUMNS {
                tiles = tiles.push(Space::new().width(Length::Fill));
            }
            grid = grid.push(tiles);
        }

        let body: Element<'_, Message> = if pinned.is_empty() {
            text("Right-click an app and pick Pin to taskbar").size(13).color(theme::text_secondary()).into()
        } else {
            grid.into()
        };

        column![
            text("Pinned").size(15).font(theme::FONT_SEMIBOLD),
            body,
            space::vertical(),
            row![
                text(format!("{} apps", self.apps.len())).size(12).color(theme::text_secondary()),
                space::horizontal(),
                text(self.now.format("%A %-d %B").to_string()).size(12).color(theme::text_secondary()),
            ],
        ]
        .spacing(14)
        .padding(Padding { top: 20.0, bottom: 16.0, left: 20.0, right: 20.0 })
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn tile(&self, index: usize) -> Element<'_, Message> {
        let name = ellipsize(&self.apps[index].name, 18);
        let tile = button(
            column![self.icon(index).view(40.0), text(name).size(12).align_x(Alignment::Center)]
                .spacing(8)
                .align_x(Alignment::Center)
                .width(Length::Fill),
        )
        .padding(Padding { top: 14.0, bottom: 10.0, left: 4.0, right: 4.0 })
        .width(Length::Fill)
        .height(96)
        .style(theme::ghost(theme::RADIUS_TILE, false))
        .on_press(Message::Launch(index));
        mouse_area(tile).on_right_press(Message::AppContext(index)).into()
    }

    /// Spotlight-style detail of the top search result.
    fn best_match<'a>(&'a self, menu: &'a Menu) -> Element<'a, Message> {
        let results = self.search(&menu.query);
        let Some(&index) = results.get(menu.selected).or(results.first()) else {
            return Space::new().width(Length::Fill).into();
        };
        let app = &self.apps[index];
        let open = button(text("Open").size(13).font(theme::FONT_MEDIUM).color(iced::Color::WHITE))
            .padding([7, 22])
            .style(theme::selected_row)
            .on_press(Message::Launch(index));
        let mut details = column![
            text(if menu.selected == 0 { "Best match" } else { "Selected" })
                .size(12)
                .font(theme::FONT_SEMIBOLD)
                .color(theme::text_secondary()),
            Space::new().height(18),
            self.icon(index).view(72.0),
            Space::new().height(12),
            text(&app.name).size(20).font(theme::FONT_SEMIBOLD),
        ]
        .align_x(Alignment::Center)
        .width(Length::Fill);
        if !app.comment.is_empty() {
            details = details
                .push(Space::new().height(4))
                .push(text(&app.comment).size(13).color(theme::text_secondary()).align_x(Alignment::Center));
        }
        details = details.push(Space::new().height(20)).push(open);
        mouse_area(container(details).padding([24, 28]).width(Length::Fill))
            .on_right_press(Message::AppContext(index))
            .into()
    }

    fn power_menu(&self) -> Element<'_, Message> {
        let entry = |glyph, label: &'static str, action| {
            button(
                row![icon(glyph, 16.0, theme::text()), text(label).size(13)]
                    .spacing(10)
                    .align_y(Alignment::Center),
            )
            .padding([7, 10])
            .width(Length::Fill)
            .style(theme::ghost(6.0, false))
            .on_press(Message::Power(action))
        };
        container(
            column![
                entry(glyphs::lock(), "Lock", PowerAction::Lock),
                entry(glyphs::moon(), "Sleep", PowerAction::Sleep),
                entry(glyphs::restart(), "Restart", PowerAction::Restart),
                entry(glyphs::power(), "Shut down", PowerAction::Shutdown),
                container(Space::new()).height(1).width(Length::Fill).style(|_| container::Style {
                    background: Some(theme::separator().into()),
                    ..Default::default()
                }),
                entry(glyphs::logout(), "Log out", PowerAction::Logout),
            ]
            .spacing(2),
        )
        .padding(5)
        .width(180)
        .style(theme::popover)
        .into()
    }
}

fn rail_button<'a>(glyph: svg::Handle, label: &'a str, message: Message) -> Element<'a, Message> {
    tip(
        button(icon(glyph, 20.0, theme::text()))
            .padding(10)
            .style(theme::ghost(theme::RADIUS_CONTROL, false))
            .on_press(message),
        label,
    )
}

fn tip<'a>(content: impl Into<Element<'a, Message>>, label: &'a str) -> Element<'a, Message> {
    tooltip(
        content,
        container(text(label).size(12)).padding([4, 8]).style(theme::popover),
        tooltip::Position::Right,
    )
    .gap(6)
    .into()
}

fn ellipsize(name: &str, max: usize) -> String {
    if name.chars().count() <= max {
        name.to_owned()
    } else {
        let mut short: String = name.chars().take(max - 1).collect();
        short.push('…');
        short
    }
}
