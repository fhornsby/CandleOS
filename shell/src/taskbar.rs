//! The taskbar: start button, search, pinned and running apps, status and
//! clock.
//!
//! App buttons are plain mouse areas, so the taskbar sees every part of a
//! click: a press and release on the same app activates it, a press and a
//! drag along the bar moves it (pinned apps among pinned ones, the others
//! among themselves), a right click opens the app's menu and hovering shows
//! its name. The name and the menu are separate small layer surfaces above
//! the bar, placed from the bar's fixed layout.

use std::time::Duration;

use iced::{
    Alignment, Background, Border, Element, Length, Padding, Point, Shadow, Task, Vector,
    widget::{Column, Space, button, column, container, mouse_area, row, space, svg, text},
    window::Id,
};
use iced_layershell::reexport::{Anchor, KeyboardInteractivity, Layer, NewLayerShellSettings, OutputOption};

use crate::{
    Icon, Message, Shell, TaskItem,
    glyphs::{self, icon},
    pins, theme,
};

const ICON_SIZE: f32 = 26.0;

// Layout of the bar, left to right. The tooltip and the app menu are placed
// from these, so they are fixed sizes rather than measured.
const BAR_PADDING: f32 = 8.0;
const SPACING: f32 = 6.0;
const START_WIDTH: f32 = 44.0;
const SEARCH_WIDTH: f32 = 230.0;
const ITEM_WIDTH: f32 = 44.0;
const ITEM_GAP: f32 = 2.0;
/// Left edge of the Task View button.
pub const DESKTOPS_X: f32 = BAR_PADDING + START_WIDTH + SPACING + SEARCH_WIDTH + SPACING;
const ITEMS_X: f32 = DESKTOPS_X + crate::desktops::BUTTON_WIDTH + SPACING + SPACING + SPACING;
const ITEM_STRIDE: f32 = ITEM_WIDTH + ITEM_GAP;

/// How far the pointer moves with the button down before a click becomes a
/// drag.
const DRAG_THRESHOLD: f32 = 6.0;
const TOOLTIP_DELAY: Duration = Duration::from_millis(500);
/// Grace period when leaving an app, so moving to the next one keeps the
/// tooltip up (and moves it) instead of closing and reopening it.
const TOOLTIP_LINGER: Duration = Duration::from_millis(150);

/// Room around floating cards for their shadow, inside their surfaces.
const FLOAT_PAD: f32 = 16.0;
const TOOLTIP_HEIGHT: f32 = 30.0;
const MENU_WIDTH: f32 = 230.0;
const MENU_ROW: f32 = 34.0;

/// An app button held down: a click until it moves, then a drag.
#[derive(Debug)]
pub struct Press {
    pub key: String,
    /// Pointer x when the press was first seen moving.
    origin: Option<f32>,
    pub dragging: bool,
    /// Whether the pinned order changed (saved on release).
    moved_pin: bool,
}

#[derive(Debug)]
pub struct Tooltip {
    pub id: Id,
    pub key: String,
}

/// The right-click menu of a taskbar app.
#[derive(Debug)]
pub struct TaskMenu {
    pub id: Id,
    pub backdrop: Id,
    pub key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskAction {
    Launch,
    Pin,
    Unpin,
    Close,
}

fn item_center(index: usize) -> f32 {
    ITEMS_X + index as f32 * ITEM_STRIDE + ITEM_WIDTH / 2.0
}

/// Index of the app slot under `x` (bar coordinates).
fn slot_at(x: f32, count: usize) -> usize {
    let slot = ((x - ITEMS_X) / ITEM_STRIDE).floor().max(0.0) as usize;
    slot.min(count.saturating_sub(1))
}

impl Shell {
    pub fn taskbar(&self) -> Element<'_, Message> {
        let menu_open = self.menu.is_some();

        let start = button(svg(glyphs::candle_logo()).width(28).height(28))
            .padding(8)
            .width(START_WIDTH)
            .style(theme::ghost(10.0, menu_open))
            .on_press(Message::ToggleMenu);

        let search = button(
            row![
                icon(glyphs::search(), 15.0, theme::text_secondary()),
                text("Search apps and files").size(13).color(theme::text_secondary()),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        )
        .padding([8, 14])
        .width(SEARCH_WIDTH)
        .style(theme::search_pill)
        .on_press(Message::ToggleMenu);

        let items = row(self.task_items().into_iter().map(|item| self.task_button(item)))
            .spacing(ITEM_GAP)
            .align_y(Alignment::Center);

        let clock = column![
            text(self.clock_time()).size(13).font(theme::FONT_MEDIUM),
            text(self.now.format("%a %-d %b").to_string()).size(11).color(theme::text_secondary()),
        ]
        .align_x(Alignment::End)
        .spacing(1);

        let mut bar = row![
            start,
            search,
            self.desktops_button(),
            Space::new().width(SPACING),
            items,
            space::horizontal(),
        ];
        if self.sharing {
            bar = bar.push(
                button(
                    row![
                        container(Space::new().width(7).height(7))
                            .style(theme::indicator(iced::Color::WHITE)),
                        text("Stop sharing").size(12).font(theme::FONT_MEDIUM),
                    ]
                    .spacing(7)
                    .align_y(Alignment::Center),
                )
                .padding([6, 12])
                .style(theme::sharing_pill)
                .on_press(Message::StopSharing),
            );
        }
        if let Some(tray) = self.tray_view() {
            bar = bar.push(tray);
        }
        let bar = bar
            .push(self.status_button(clock.into()))
            .spacing(SPACING)
            .padding([0.0, BAR_PADDING])
            .align_y(Alignment::Center)
            .height(Length::Fill);

        let bar = container(bar).width(Length::Fill).height(Length::Fill).style(theme::taskbar);
        // Pointer motion only matters while an app is held down.
        if self.press.is_some() {
            mouse_area(bar).on_move(|p| Message::TaskbarMove(p.x)).into()
        } else {
            bar.into()
        }
    }

    fn task_button(&self, item: TaskItem) -> Element<'_, Message> {
        let fallback;
        let app_icon = match item.app {
            Some(index) => self.icon(index),
            None => {
                fallback = Icon::Letter(window_name(&item).to_owned());
                &fallback
            }
        };

        let focused = item.windows.iter().any(|w| w.activated && !w.minimized);
        let indicator: Element<'_, Message> = if focused {
            container(Space::new()).width(16).height(3).style(theme::indicator(theme::accent())).into()
        } else if !item.windows.is_empty() {
            container(Space::new()).width(5).height(3).style(theme::indicator(theme::running_dot())).into()
        } else {
            Space::new().height(3).into()
        };

        let held = self.press.as_ref().is_some_and(|p| p.key == item.key);
        let hovered = self.hover.as_deref() == Some(item.key.as_str());
        let background = if held {
            Some(theme::pressed())
        } else if hovered || focused {
            Some(theme::hover())
        } else {
            None
        };

        let content =
            container(column![app_icon.view(ICON_SIZE), indicator].spacing(4).align_x(Alignment::Center))
                .padding(Padding { top: 7.0, bottom: 3.0, left: 0.0, right: 0.0 })
                .width(ITEM_WIDTH)
                .align_x(Alignment::Center)
                .style(move |_| container::Style {
                    background: background.map(Background::Color),
                    border: Border { radius: theme::RADIUS_CONTROL.into(), ..Default::default() },
                    ..Default::default()
                });

        let key = item.key;
        let mut area = mouse_area(content)
            .on_enter(Message::TaskHover(key.clone()))
            .on_exit(Message::TaskHoverEnd(key.clone()))
            .on_press(Message::TaskPress(key.clone()))
            .on_right_press(Message::TaskContext(key.clone()));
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

    // ---------------------------------------------------------------- pins

    pub fn is_pinned(&self, id: &str) -> bool {
        self.pinned.iter().any(|p| p == id)
    }

    pub fn set_pinned(&mut self, id: &str, pinned: bool) {
        if pinned == self.is_pinned(id) {
            return;
        }
        if pinned {
            self.pinned.push(id.to_owned());
        } else {
            self.pinned.retain(|p| p != id);
        }
        pins::save(&self.pinned);
    }

    // ---------------------------------------------------------------- click and drag

    pub fn task_press(&mut self, key: String) -> Task<Message> {
        self.press = Some(Press { key, origin: None, dragging: false, moved_pin: false });
        Task::batch([self.close_tooltip(), self.close_task_menu()])
    }

    pub fn task_drag(&mut self, x: f32) {
        let Some(press) = &mut self.press else {
            return;
        };
        let origin = *press.origin.get_or_insert(x);
        if !press.dragging {
            if (x - origin).abs() < DRAG_THRESHOLD {
                return;
            }
            press.dragging = true;
        }
        let key = press.key.clone();

        let keys: Vec<String> = self.task_items().into_iter().map(|i| i.key).collect();
        let Some(from) = keys.iter().position(|k| *k == key) else {
            return;
        };
        // Pinned apps come first; each group is reordered within itself.
        let pinned_count = keys.iter().take_while(|k| self.is_pinned(k)).count();
        let (first, last) =
            if from < pinned_count { (0, pinned_count - 1) } else { (pinned_count, keys.len() - 1) };
        let to = slot_at(x, keys.len()).clamp(first, last);
        if to == from {
            return;
        }
        let mut group: Vec<String> = keys[first..=last].to_vec();
        let moved = group.remove(from - first);
        group.insert(to - first, moved);
        if from < pinned_count {
            // Pins of apps that are not installed (any more) stay at the end.
            let hidden: Vec<String> = self.pinned.iter().filter(|p| !group.contains(p)).cloned().collect();
            self.pinned = group.into_iter().chain(hidden).collect();
            if let Some(press) = &mut self.press {
                press.moved_pin = true;
            }
        } else {
            self.unpinned_order = group;
        }
    }

    /// The (left) button went up anywhere: finish a click or a drag.
    pub fn task_release(&mut self) {
        let Some(press) = self.press.take() else {
            return;
        };
        if press.dragging {
            if press.moved_pin {
                pins::save(&self.pinned);
            }
        } else if self.hover.as_deref() == Some(press.key.as_str()) {
            self.taskbar_click(&press.key);
        }
    }

    // ---------------------------------------------------------------- tooltip

    pub fn task_hover(&mut self, key: String) -> Task<Message> {
        self.hover = Some(key);
        self.hover_generation += 1;
        if self.press.is_some() || self.task_menu.is_some() {
            return Task::none();
        }
        if self.tooltip.is_some() {
            // Already showing a name: move it straight to this app.
            return self.show_tooltip();
        }
        let generation = self.hover_generation;
        Task::perform(tokio::time::sleep(TOOLTIP_DELAY), move |()| Message::ShowTooltip(generation))
    }

    pub fn task_hover_end(&mut self, key: &str) -> Task<Message> {
        if self.hover.as_deref() != Some(key) {
            return Task::none();
        }
        self.hover = None;
        self.hover_generation += 1;
        let generation = self.hover_generation;
        Task::perform(tokio::time::sleep(TOOLTIP_LINGER), move |()| Message::HideTooltip(generation))
    }

    pub fn tooltip_due(&mut self, generation: u64) -> Task<Message> {
        if generation != self.hover_generation || self.press.is_some() || self.task_menu.is_some() {
            return Task::none();
        }
        self.show_tooltip()
    }

    pub fn tooltip_expired(&mut self, generation: u64) -> Task<Message> {
        if generation != self.hover_generation || self.hover.is_some() {
            return Task::none();
        }
        self.close_tooltip()
    }

    /// The name shown for a taskbar entry.
    fn task_name(&self, key: &str) -> Option<String> {
        let item = self.task_items().into_iter().find(|i| i.key == key)?;
        Some(match item.app {
            Some(index) => self.apps[index].name.clone(),
            None => window_name(&item).to_owned(),
        })
    }

    /// Open the tooltip over the hovered app, or move it there.
    fn show_tooltip(&mut self) -> Task<Message> {
        let Some(key) = self.hover.clone() else {
            return Task::none();
        };
        let Some(index) = self.task_items().iter().position(|i| i.key == key) else {
            return Task::none();
        };
        let Some(name) = self.task_name(&key) else {
            return Task::none();
        };
        // Generous: the card is centred in the surface, so extra width is
        // just transparent.
        let width = name.chars().count() as f32 * 8.0 + 28.0 + 2.0 * FLOAT_PAD;
        let size = (width.ceil() as u32, (TOOLTIP_HEIGHT + 2.0 * FLOAT_PAD) as u32);
        let left = (item_center(index) - width / 2.0).max(0.0).round() as i32;
        let margin = (0, 0, 6 - FLOAT_PAD as i32, left);
        match &mut self.tooltip {
            Some(tooltip) => {
                tooltip.key = key;
                let id = tooltip.id;
                Task::done(Message::SizeChange { id, size })
                    .chain(Task::done(Message::MarginChange { id, margin }))
            }
            None => {
                let id = Id::unique();
                self.tooltip = Some(Tooltip { id, key });
                Task::done(Message::NewLayerShell {
                    settings: NewLayerShellSettings {
                        size: Some(size),
                        layer: Layer::Top,
                        anchor: Anchor::Bottom | Anchor::Left,
                        exclusive_zone: None,
                        margin: Some(margin),
                        keyboard_interactivity: KeyboardInteractivity::None,
                        output_option: OutputOption::LastOutput,
                        // Never in the way of the pointer.
                        events_transparent: true,
                        namespace: Some("candle-popup".into()),
                    },
                    id,
                })
            }
        }
    }

    pub fn close_tooltip(&mut self) -> Task<Message> {
        match self.tooltip.take() {
            Some(tooltip) => iced::window::close(tooltip.id),
            None => Task::none(),
        }
    }

    pub fn tooltip_view<'a>(&'a self, tooltip: &'a Tooltip) -> Element<'a, Message> {
        let name = self.task_name(&tooltip.key).unwrap_or_default();
        let card = container(text(name).size(12)).padding([7, 12]).style(bubble(8.0));
        container(card).center(Length::Fill).into()
    }

    // ---------------------------------------------------------------- app menu

    pub fn open_task_menu(&mut self, key: String) -> Task<Message> {
        let Some(index) = self.task_items().iter().position(|i| i.key == key) else {
            return Task::none();
        };
        let close = Task::batch([
            self.close_tooltip(),
            self.close_task_menu(),
            self.close_menu(),
            self.close_quick(),
        ]);
        let rows = self.task_menu_actions(&key).len() as f32;
        let height = 1.0 + rows * MENU_ROW + 2.0 * 6.0 + 30.0;
        let size = ((MENU_WIDTH + 2.0 * FLOAT_PAD) as u32, (height + 2.0 * FLOAT_PAD).ceil() as u32);
        let left = (item_center(index) - MENU_WIDTH / 2.0 - FLOAT_PAD).max(-FLOAT_PAD).round() as i32;
        let id = Id::unique();
        let backdrop = Id::unique();
        self.task_menu = Some(TaskMenu { id, backdrop, key });
        close
            .chain(Task::done(Message::NewLayerShell {
                settings: crate::start_menu::backdrop_surface(),
                id: backdrop,
            }))
            .chain(Task::done(Message::NewLayerShell {
                settings: NewLayerShellSettings {
                    size: Some(size),
                    layer: Layer::Top,
                    anchor: Anchor::Bottom | Anchor::Left,
                    exclusive_zone: None,
                    margin: Some((0, 0, 6 - FLOAT_PAD as i32, left)),
                    keyboard_interactivity: KeyboardInteractivity::Exclusive,
                    output_option: OutputOption::LastOutput,
                    events_transparent: false,
                    namespace: Some("candle-popup".into()),
                },
                id,
            }))
    }

    pub fn close_task_menu(&mut self) -> Task<Message> {
        match self.task_menu.take() {
            Some(menu) => iced::window::close::<Message>(menu.id).chain(iced::window::close(menu.backdrop)),
            None => Task::none(),
        }
    }

    fn task_menu_actions(&self, key: &str) -> Vec<(TaskAction, String)> {
        let Some(item) = self.task_items().into_iter().find(|i| i.key == key) else {
            return Vec::new();
        };
        let mut actions = Vec::new();
        if let Some(index) = item.app {
            let label = if item.windows.is_empty() { "Open" } else { "New window" };
            actions.push((TaskAction::Launch, label.to_owned()));
            let id = &self.apps[index].id;
            if self.is_pinned(id) {
                actions.push((TaskAction::Unpin, "Unpin from taskbar".to_owned()));
            } else {
                actions.push((TaskAction::Pin, "Pin to taskbar".to_owned()));
            }
        }
        match item.windows.len() {
            0 => {}
            1 => actions.push((TaskAction::Close, "Close window".to_owned())),
            n => actions.push((TaskAction::Close, format!("Close all {n} windows"))),
        }
        actions
    }

    pub fn task_menu_view<'a>(&'a self, menu: &'a TaskMenu) -> Element<'a, Message> {
        let name = self.task_name(&menu.key).unwrap_or_default();
        let mut list = Column::new()
            .push(
                container(text(name).size(12).font(theme::FONT_SEMIBOLD).color(theme::text_secondary()))
                    .padding([8, 10])
                    .height(30),
            )
            .push(separator());
        for (action, label) in self.task_menu_actions(&menu.key) {
            list = list.push(menu_entry(label, Message::TaskMenuAction(action)));
        }
        let card = container(list).padding(6).width(MENU_WIDTH).style(bubble(theme::RADIUS_TILE));
        container(card).padding(FLOAT_PAD).align_bottom(Length::Fill).into()
    }

    pub fn task_menu_action(&mut self, action: TaskAction) -> Task<Message> {
        let Some(key) = self.task_menu.as_ref().map(|m| m.key.clone()) else {
            return Task::none();
        };
        let item = self.task_items().into_iter().find(|i| i.key == key);
        if let Some(item) = item {
            match action {
                TaskAction::Launch => {
                    if let Some(index) = item.app {
                        self.apps[index].launch(&self.config.terminal);
                    }
                }
                TaskAction::Pin | TaskAction::Unpin => {
                    if let Some(index) = item.app {
                        let id = self.apps[index].id.clone();
                        self.set_pinned(&id, action == TaskAction::Pin);
                    }
                }
                TaskAction::Close => {
                    if let Some(controller) = &self.controller {
                        for window in &item.windows {
                            controller.close(window);
                        }
                    }
                }
            }
        }
        self.close_task_menu()
    }
}

/// What to call a window that belongs to no known app.
fn window_name(item: &TaskItem) -> &str {
    item.windows
        .first()
        .map(|w| if w.title.is_empty() { w.app_id.as_str() } else { w.title.as_str() })
        .unwrap_or("?")
}

/// Floating card: translucent like the other panels (the compositor blurs
/// behind `candle-popup` surfaces).
pub fn bubble(radius: f32) -> impl Fn(&iced::Theme) -> container::Style {
    move |_| container::Style {
        text_color: Some(theme::text()),
        background: Some(Background::Color(theme::surface())),
        border: Border { color: theme::outline(), width: 1.0, radius: radius.into() },
        shadow: Shadow { color: theme::shadow(), offset: Vector::new(0.0, 4.0), blur_radius: 14.0 },
        snap: true,
    }
}

pub fn menu_entry<'a>(label: String, message: Message) -> Element<'a, Message> {
    button(container(text(label).size(13)).center_y(Length::Fill))
        .padding([0, 10])
        .width(Length::Fill)
        .height(MENU_ROW)
        .style(theme::ghost(6.0, false))
        .on_press(message)
        .into()
}

pub fn separator<'a>() -> Element<'a, Message> {
    container(Space::new())
        .height(1)
        .width(Length::Fill)
        .style(|_| container::Style { background: Some(theme::separator().into()), ..Default::default() })
        .into()
}

/// Where to put a `width` × `height` menu opened at `at`, so it stays inside
/// `bounds` (the start menu's context menu).
pub fn clamp_menu(at: Point, width: f32, height: f32, bounds: (f32, f32)) -> Point {
    Point::new(at.x.min(bounds.0 - width - 8.0).max(8.0), at.y.min(bounds.1 - height - 8.0).max(8.0))
}

// ---------------------------------------------------------------- screen readers

// Node ids of the taskbar (each shell surface has its own range).
const A11Y_WINDOW: u64 = 50_000;
const A11Y_START: u64 = 50_001;
const A11Y_SEARCH: u64 = 50_002;
const A11Y_DESKTOPS: u64 = 50_003;
const A11Y_CLOCK: u64 = 50_004;
const A11Y_QUICK: u64 = 50_005;
const A11Y_HOVERED: u64 = 50_006;
const A11Y_SHARING: u64 = 50_007;
/// Apps on the taskbar, by position.
const A11Y_TASKS: u64 = 51_000;
/// Tray icons, by position among the shown ones.
const A11Y_TRAY: u64 = 52_000;
const A11Y_RANGE: u64 = 1_000;

impl Shell {
    /// Tell screen readers what the taskbar shows. It never has the
    /// keyboard, but its buttons can be read and pressed.
    pub fn describe_taskbar(&mut self) {
        use crate::a11y::{Action, Node, NodeId, Role, announcement, button, labelled, text};

        let mut nodes: Vec<(NodeId, Node)> = vec![
            (NodeId(A11Y_START), button("Start")),
            (NodeId(A11Y_SEARCH), button("Search apps and files")),
            (NodeId(A11Y_DESKTOPS), button("Desktops")),
        ];
        let mut hovered = None;
        for (position, item) in self.task_items().into_iter().enumerate() {
            let name = match item.app {
                Some(index) => self.apps[index].name.clone(),
                None => window_name(&item).to_owned(),
            };
            let active = item.windows.iter().any(|w| w.activated && !w.minimized);
            let state = match item.windows.len() {
                0 => "not running".to_owned(),
                _ if active => "active".to_owned(),
                1 => "running".to_owned(),
                n => format!("{n} windows"),
            };
            if self.hover.as_deref() == Some(item.key.as_str()) {
                hovered = Some(format!("{name}, {state}"));
            }
            let mut node = button(name);
            node.set_state_description(state);
            nodes.push((NodeId(A11Y_TASKS + position as u64), node));
        }
        for (position, item) in self.tray_items.iter().filter(|i| !i.passive).enumerate() {
            nodes.push((NodeId(A11Y_TRAY + position as u64), button(item.title.clone())));
        }
        let date = self.now.format("%A %-d %B");
        nodes.push((NodeId(A11Y_CLOCK), text(format!("{}, {date}", self.clock_time()))));
        nodes.push((NodeId(A11Y_QUICK), button("Quick settings")));
        if self.sharing {
            nodes.push((NodeId(A11Y_SHARING), button("Stop sharing your screen")));
        }
        // The app under the pointer, said as the pointer reaches it.
        if let Some(hovered) = hovered {
            nodes.push((NodeId(A11Y_HOVERED), announcement(hovered)));
        }

        let mut window = labelled(Role::Window, "Taskbar");
        window.set_children(nodes.iter().map(|(id, _)| *id).collect::<Vec<_>>());
        window.add_action(Action::Focus);
        nodes.insert(0, (NodeId(A11Y_WINDOW), window));
        self.taskbar_accessible.update(crate::a11y::tree(nodes, NodeId(A11Y_WINDOW)));
    }

    /// What a screen reader pressing something on the taskbar does.
    pub fn taskbar_action(&self, request: &crate::a11y::ActionRequest) -> Option<Message> {
        if request.action != crate::a11y::Action::Click {
            return None;
        }
        let id = request.target_node.0;
        match id {
            A11Y_START | A11Y_SEARCH => Some(Message::ToggleMenu),
            A11Y_DESKTOPS => Some(Message::ToggleDesktops),
            A11Y_QUICK => Some(Message::ToggleQuick),
            A11Y_SHARING => Some(Message::StopSharing),
            _ if (A11Y_TASKS..A11Y_TASKS + A11Y_RANGE).contains(&id) => {
                let item = self.task_items().into_iter().nth((id - A11Y_TASKS) as usize)?;
                Some(Message::TaskPress(item.key))
            }
            _ if (A11Y_TRAY..A11Y_TRAY + A11Y_RANGE).contains(&id) => {
                let item = self.tray_items.iter().filter(|i| !i.passive).nth((id - A11Y_TRAY) as usize)?;
                Some(Message::TrayActivate(item.key.clone()))
            }
            _ => None,
        }
    }
}
