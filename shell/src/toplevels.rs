//! Running windows, through wlr-foreign-toplevel-management.
//!
//! The protocol runs on its own Wayland connection and thread; the UI gets a
//! full snapshot after every atomic change (`done`/`closed`). Requests
//! (activate, minimize, close) are sent directly on the handles, which are
//! thread-safe proxies.

use std::{collections::HashMap, sync::Arc};

use iced::{
    Subscription,
    futures::{SinkExt, StreamExt, channel::mpsc},
};
use tracing::{debug, warn};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    backend::ObjectId,
    event_created_child,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry, wl_seat::WlSeat},
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, State as WlrState, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};

#[derive(Debug, Clone)]
pub struct Toplevel {
    pub handle: ZwlrForeignToplevelHandleV1,
    pub title: String,
    pub app_id: String,
    pub activated: bool,
    pub minimized: bool,
}

impl PartialEq for Toplevel {
    fn eq(&self, other: &Self) -> bool {
        self.handle == other.handle
    }
}

/// Sends requests for the windows of a snapshot.
#[derive(Debug, Clone)]
pub struct Controller {
    connection: Connection,
    seat: Option<WlSeat>,
}

impl Controller {
    pub fn activate(&self, toplevel: &Toplevel) {
        if let Some(seat) = &self.seat {
            toplevel.handle.activate(seat);
            self.flush();
        }
    }

    pub fn minimize(&self, toplevel: &Toplevel) {
        toplevel.handle.set_minimized();
        self.flush();
    }

    pub fn close(&self, toplevel: &Toplevel) {
        toplevel.handle.close();
        self.flush();
    }

    fn flush(&self) {
        if let Err(err) = self.connection.flush() {
            warn!("Toplevel connection: {err}");
        }
    }
}

#[derive(Debug, Clone)]
pub enum Event {
    Ready(Controller),
    Changed(Arc<Vec<Toplevel>>),
    /// The compositor does not offer the protocol, or the connection died.
    Unavailable,
}

pub fn subscription() -> Subscription<Event> {
    Subscription::run(|| {
        iced::stream::channel(16, async |mut output: mpsc::Sender<Event>| {
            let (tx, mut rx) = mpsc::unbounded();
            let spawned = std::thread::Builder::new().name("toplevels".into()).spawn(move || {
                if let Err(err) = run(&tx) {
                    warn!("Window list unavailable: {err}");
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

#[derive(Default)]
struct Pending {
    title: String,
    app_id: String,
    activated: bool,
    minimized: bool,
}

struct State {
    tx: mpsc::UnboundedSender<Event>,
    /// Windows in creation order, as the user expects on a taskbar.
    order: Vec<ZwlrForeignToplevelHandleV1>,
    windows: HashMap<ObjectId, Pending>,
    finished: bool,
}

impl State {
    fn publish(&self) {
        let snapshot = self
            .order
            .iter()
            .filter_map(|handle| {
                let w = self.windows.get(&handle.id())?;
                Some(Toplevel {
                    handle: handle.clone(),
                    title: w.title.clone(),
                    app_id: w.app_id.clone(),
                    activated: w.activated,
                    minimized: w.minimized,
                })
            })
            .collect();
        let _ = self.tx.unbounded_send(Event::Changed(Arc::new(snapshot)));
    }
}

fn run(tx: &mpsc::UnboundedSender<Event>) -> anyhow::Result<()> {
    let connection = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<State>(&connection)?;
    let qh = queue.handle();
    let _manager: ZwlrForeignToplevelManagerV1 = globals.bind(&qh, 1..=3, ())?;
    let seat: Option<WlSeat> = globals.bind(&qh, 1..=1, ()).ok();
    let _ = tx.unbounded_send(Event::Ready(Controller { connection: connection.clone(), seat }));

    let mut state = State { tx: tx.clone(), order: Vec::new(), windows: HashMap::new(), finished: false };
    state.publish();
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

impl Dispatch<WlSeat, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlSeat,
        _: <WlSeat as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } => {
                state.windows.insert(toplevel.id(), Pending::default());
                state.order.push(toplevel);
            }
            zwlr_foreign_toplevel_manager_v1::Event::Finished => {
                debug!("Toplevel manager finished");
                state.finished = true;
            }
            _ => {}
        }
    }

    event_created_child!(State, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::Event as E;
        let id = handle.id();
        match event {
            E::Closed => {
                state.windows.remove(&id);
                state.order.retain(|h| h.id() != id);
                handle.destroy();
                state.publish();
            }
            E::Done => state.publish(),
            event => {
                let Some(window) = state.windows.get_mut(&id) else {
                    return;
                };
                match event {
                    E::Title { title } => window.title = title,
                    E::AppId { app_id } => window.app_id = app_id,
                    E::State { state: raw } => {
                        let states: Vec<u32> =
                            raw.as_chunks::<4>().0.iter().map(|c| u32::from_ne_bytes(*c)).collect();
                        window.activated = states.contains(&(WlrState::Activated as u32));
                        window.minimized = states.contains(&(WlrState::Minimized as u32));
                    }
                    _ => {}
                }
            }
        }
    }
}
