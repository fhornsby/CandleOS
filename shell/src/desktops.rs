//! Virtual desktops in the taskbar: the Task View button and its list of
//! desktops (switch, add, close), through `ext-workspace-v1`.
//!
//! The protocol runs on its own connection and thread, like the window
//! list; the UI gets a snapshot after every `done`.

use std::sync::Arc;

use iced::{
    Alignment, Element, Length, Task,
    futures::{SinkExt, StreamExt, channel::mpsc},
    widget::{Space, button, column, container, row, scrollable, text},
    window::Id,
};
use iced_layershell::reexport::{Anchor, KeyboardInteractivity, Layer, NewLayerShellSettings, OutputOption};
use tracing::{debug, warn};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, event_created_child,
    globals::{GlobalListContents, registry_queue_init},
    protocol::wl_registry,
};
use wayland_protocols::ext::workspace::v1::client::{
    ext_workspace_group_handle_v1::{self, ExtWorkspaceGroupHandleV1},
    ext_workspace_handle_v1::{self, ExtWorkspaceHandleV1},
    ext_workspace_manager_v1::{self, ExtWorkspaceManagerV1},
};

use crate::{
    Message, Shell,
    glyphs::{self, icon},
    theme,
};

#[derive(Debug, Clone)]
pub struct Desktop {
    handle: ExtWorkspaceHandleV1,
    pub name: String,
    pub active: bool,
    order: u32,
}

/// Sends requests to the compositor.
#[derive(Debug, Clone)]
pub struct Controller {
    connection: Connection,
    manager: ExtWorkspaceManagerV1,
    group: Option<ExtWorkspaceGroupHandleV1>,
}

impl Controller {
    pub fn activate(&self, desktop: &Desktop) {
        desktop.handle.activate();
        self.commit();
    }

    pub fn remove(&self, desktop: &Desktop) {
        desktop.handle.remove();
        self.commit();
    }

    pub fn create(&self) {
        if let Some(group) = &self.group {
            group.create_workspace(String::new());
            self.commit();
        }
    }

    fn commit(&self) {
        self.manager.commit();
        if let Err(err) = self.connection.flush() {
            warn!("Desktop connection: {err}");
        }
    }
}

#[derive(Debug, Clone)]
pub enum Event {
    Changed(Controller, Arc<Vec<Desktop>>),
    Unavailable,
}

pub fn subscription() -> iced::Subscription<Event> {
    iced::Subscription::run(|| {
        iced::stream::channel(16, async |mut output: mpsc::Sender<Event>| {
            let (tx, mut rx) = mpsc::unbounded();
            let spawned = std::thread::Builder::new().name("desktops".into()).spawn(move || {
                if let Err(err) = run(&tx) {
                    debug!("Desktops unavailable: {err}");
                }
                let _ = tx.unbounded_send(Event::Unavailable);
            });
            if spawned.is_err() {
                let _ = output.send(Event::Unavailable).await;
                return;
            }
            while let Some(event) = rx.next().await {
                if output.send(event).await.is_err() {
                    break;
                }
            }
        })
    })
}

struct State {
    tx: mpsc::UnboundedSender<Event>,
    connection: Connection,
    manager: ExtWorkspaceManagerV1,
    group: Option<ExtWorkspaceGroupHandleV1>,
    desktops: Vec<Desktop>,
    finished: bool,
}

fn run(tx: &mpsc::UnboundedSender<Event>) -> anyhow::Result<()> {
    let connection = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<State>(&connection)?;
    let qh = queue.handle();
    let manager: ExtWorkspaceManagerV1 = globals.bind(&qh, 1..=1, ())?;
    let mut state = State {
        tx: tx.clone(),
        connection: connection.clone(),
        manager,
        group: None,
        desktops: Vec::new(),
        finished: false,
    };
    while !state.finished {
        queue.blocking_dispatch(&mut state)?;
    }
    Ok(())
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtWorkspaceManagerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtWorkspaceManagerV1,
        event: ext_workspace_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_workspace_manager_v1::Event as E;
        match event {
            E::WorkspaceGroup { workspace_group } => state.group = Some(workspace_group),
            E::Workspace { workspace } => {
                state.desktops.push(Desktop {
                    handle: workspace,
                    name: String::new(),
                    active: false,
                    order: u32::MAX,
                });
            }
            E::Done => {
                let mut desktops = state.desktops.clone();
                desktops.sort_by_key(|d| d.order);
                let controller = Controller {
                    connection: state.connection.clone(),
                    manager: state.manager.clone(),
                    group: state.group.clone(),
                };
                let _ = state.tx.unbounded_send(Event::Changed(controller, Arc::new(desktops)));
            }
            E::Finished => state.finished = true,
            _ => {}
        }
    }

    event_created_child!(State, ExtWorkspaceManagerV1, [
        ext_workspace_manager_v1::EVT_WORKSPACE_GROUP_OPCODE => (ExtWorkspaceGroupHandleV1, ()),
        ext_workspace_manager_v1::EVT_WORKSPACE_OPCODE => (ExtWorkspaceHandleV1, ()),
    ]);
}

impl Dispatch<ExtWorkspaceGroupHandleV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ExtWorkspaceGroupHandleV1,
        _: ext_workspace_group_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtWorkspaceHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ExtWorkspaceHandleV1,
        event: ext_workspace_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_workspace_handle_v1::Event as E;
        if let E::Removed = event {
            state.desktops.retain(|d| d.handle.id() != handle.id());
            handle.destroy();
            return;
        }
        let Some(desktop) = state.desktops.iter_mut().find(|d| d.handle.id() == handle.id()) else {
            return;
        };
        match event {
            E::Name { name } => desktop.name = name,
            E::State { state } => {
                desktop.active =
                    state.into_result().is_ok_and(|s| s.contains(ext_workspace_handle_v1::State::Active));
            }
            E::Coordinates { coordinates } => {
                if let Some(chunk) = coordinates.as_chunks::<4>().0.first() {
                    desktop.order = u32::from_ne_bytes(*chunk);
                }
            }
            _ => {}
        }
    }
}

// ------------------------------------------------------------------- UI

/// The Task View popup above its button.
#[derive(Debug)]
pub struct DesktopsMenu {
    pub id: Id,
    pub backdrop: Id,
}

pub const BUTTON_WIDTH: f32 = 44.0;
const MENU_WIDTH: f32 = 240.0;
const ROW: f32 = 36.0;
/// Desktops listed before the list scrolls.
const MAX_ROWS: usize = 8;
const PAD: f32 = 16.0;

impl Shell {
    /// The Task View button: shows how many desktops there are when
    /// there is more than one.
    pub fn desktops_button(&self) -> Element<'_, Message> {
        let count = self.desktops.len();
        let open = self.desktops_menu.is_some();
        let content: Element<'_, Message> = if count > 1 {
            let active = self.desktops.iter().position(|d| d.active).unwrap_or(0) + 1;
            row![
                icon(glyphs::desktops(), 18.0, theme::text()),
                text(active.to_string()).size(10).font(theme::FONT_SEMIBOLD).color(theme::text_secondary()),
            ]
            .spacing(1)
            .align_y(Alignment::End)
            .into()
        } else {
            icon(glyphs::desktops(), 20.0, theme::text())
        };
        button(container(content).center_x(Length::Fill))
            .padding([10, 6])
            .width(BUTTON_WIDTH)
            .style(theme::ghost(10.0, open))
            .on_press(Message::ToggleDesktops)
            .into()
    }

    pub fn toggle_desktops(&mut self, left: f32) -> Task<Message> {
        if self.desktops_menu.is_some() {
            return self.close_desktops();
        }
        let close = Task::batch([self.close_menu(), self.close_quick(), self.close_task_menu()]);
        let size = self.desktops_size();
        let left = (left + BUTTON_WIDTH / 2.0 - MENU_WIDTH / 2.0 - PAD).max(-PAD).round() as i32;
        let id = Id::unique();
        let backdrop = Id::unique();
        self.desktops_menu = Some(DesktopsMenu { id, backdrop });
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
                    margin: Some((0, 0, 6 - PAD as i32, left)),
                    keyboard_interactivity: KeyboardInteractivity::None,
                    output_option: OutputOption::LastOutput,
                    events_transparent: false,
                    namespace: Some("candle-popup".into()),
                },
                id,
            }))
    }

    /// The panel's size: a row per desktop (up to [`MAX_ROWS`], then it
    /// scrolls) and one for New desktop.
    fn desktops_size(&self) -> (u32, u32) {
        let rows = self.desktops.len().clamp(1, MAX_ROWS) as f32 + 1.0;
        // Rows, the card's padding, and a little slack for its border.
        let height = rows * ROW + 12.0 + 8.0;
        ((MENU_WIDTH + 2.0 * PAD) as u32, (height + 2.0 * PAD).ceil() as u32)
    }

    /// The desktops changed: fit the open panel to them.
    pub fn resize_desktops(&self) -> Task<Message> {
        match &self.desktops_menu {
            Some(menu) => Task::done(Message::SizeChange { id: menu.id, size: self.desktops_size() }),
            None => Task::none(),
        }
    }

    pub fn close_desktops(&mut self) -> Task<Message> {
        match self.desktops_menu.take() {
            Some(menu) => iced::window::close::<Message>(menu.id).chain(iced::window::close(menu.backdrop)),
            None => Task::none(),
        }
    }

    pub fn desktops_view(&self) -> Element<'_, Message> {
        let can_close = self.desktops.len() > 1;
        let mut list = column![].spacing(0).width(Length::Fill);
        for (index, desktop) in self.desktops.iter().enumerate() {
            let name =
                if desktop.name.is_empty() { format!("Desktop {}", index + 1) } else { desktop.name.clone() };
            let label =
                text(name).size(13).font(if desktop.active { theme::FONT_SEMIBOLD } else { theme::FONT });
            let check: Element<'_, Message> = if desktop.active {
                icon(glyphs::check(), 14.0, theme::accent())
            } else {
                Space::new().width(14).into()
            };
            let mut line =
                row![check, label, Space::new().width(Length::Fill)].spacing(10).align_y(Alignment::Center);
            if can_close {
                line = line.push(
                    button(icon(glyphs::close(), 12.0, theme::text_secondary()))
                        .padding(4)
                        .style(theme::ghost(6.0, false))
                        .on_press(Message::RemoveDesktop(index)),
                );
            }
            list = list.push(
                button(container(line).center_y(Length::Fill))
                    .padding([0, 10])
                    .height(ROW)
                    .width(Length::Fill)
                    .style(theme::ghost(8.0, false))
                    .on_press(Message::SwitchDesktop(index)),
            );
        }
        // Past MAX_ROWS the list scrolls; New desktop stays in view.
        let list: Element<'_, Message> = if self.desktops.len() > MAX_ROWS {
            scrollable(list)
                .height(MAX_ROWS as f32 * ROW)
                .direction(scrollable::Direction::Vertical(
                    scrollable::Scrollbar::new().width(4).scroller_width(4),
                ))
                .into()
        } else {
            list.into()
        };
        let list = column![
            list,
            button(
                container(
                    row![icon(glyphs::plus(), 14.0, theme::text()), text("New desktop").size(13)]
                        .spacing(10)
                        .align_y(Alignment::Center),
                )
                .center_y(Length::Fill),
            )
            .padding([0, 10])
            .height(ROW)
            .width(Length::Fill)
            .style(theme::ghost(8.0, false))
            .on_press(Message::NewDesktop),
        ];
        let card = container(list).padding(6).width(MENU_WIDTH).style(crate::taskbar::bubble(12.0));
        container(card)
            .padding(PAD)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .align_y(Alignment::End)
            .into()
    }
}
