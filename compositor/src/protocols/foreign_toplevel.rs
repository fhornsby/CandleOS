//! Toplevel management for the Candle shell.
//!
//! Two protocols expose the window list:
//!
//! * `ext-foreign-toplevel-list-v1` (Smithay): read-only list, also used to
//!   identify toplevels for screen capture;
//! * `wlr-foreign-toplevel-management-v1` (implemented here): the list plus
//!   state and control (activate, minimize, maximize, fullscreen, close).
//!   This is what docks and taskbars, including the iced-based Candle dock,
//!   bind.
//!
//! Both are privileged: sandboxed clients cannot see other windows.

use std::collections::{HashMap, HashSet};

use smithay::{
    desktop::Window,
    output::Output,
    reexports::{
        wayland_protocols_wlr::foreign_toplevel::v1::server::{
            zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
            zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
        },
        wayland_server::{
            Client, DataInit, DisplayHandle, GlobalDispatch, New, Resource, Weak,
            backend::{ClientId, GlobalId},
            protocol::wl_output::WlOutput,
        },
    },
    utils::IsAlive,
    wayland::{Dispatch2, GlobalDispatch2, foreign_toplevel_list::ForeignToplevelHandle},
};
use tracing::{debug, trace};

use crate::{
    shell::{self, WindowExt, window_state},
    state::{Candle, State},
};

const VERSION: u32 = 3;

pub struct ForeignToplevelManagerState {
    global: GlobalId,
    managers: Vec<ZwlrForeignToplevelManagerV1>,
    toplevels: HashMap<usize, ToplevelEntry>,
}

/// What was last sent to clients for one window.
struct ToplevelEntry {
    window: Window,
    title: String,
    app_id: String,
    states: Vec<u32>,
    parent: Option<usize>,
    ext_handle: ForeignToplevelHandle,
    /// wlr handle per manager instance, with the wl_outputs it was told about.
    handles: Vec<(ZwlrForeignToplevelHandleV1, HashSet<Weak<WlOutput>>)>,
}

pub struct ManagerGlobalData {
    filter: Box<dyn Fn(&Client) -> bool + Send + Sync>,
}

pub struct ManagerData;

/// User data of a `zwlr_foreign_toplevel_handle_v1`: the window it controls.
pub struct HandleData {
    window_id: usize,
}

impl ForeignToplevelManagerState {
    pub fn new<D, F>(dh: &DisplayHandle, filter: F) -> Self
    where
        D: GlobalDispatch<ZwlrForeignToplevelManagerV1, ManagerGlobalData> + 'static,
        F: Fn(&Client) -> bool + Send + Sync + 'static,
    {
        let global = dh.create_global::<D, ZwlrForeignToplevelManagerV1, _>(
            VERSION,
            ManagerGlobalData { filter: Box::new(filter) },
        );
        Self { global, managers: Vec::new(), toplevels: HashMap::new() }
    }

    #[allow(dead_code)]
    pub fn global(&self) -> GlobalId {
        self.global.clone()
    }
}

fn wlr_states(window: &Window) -> Vec<u32> {
    use zwlr_foreign_toplevel_handle_v1::State as S;
    let state = window_state(window);
    let mut states = Vec::new();
    if state.maximized {
        states.push(S::Maximized as u32);
    }
    if state.minimized {
        states.push(S::Minimized as u32);
    }
    if state.fullscreen_output.is_some() {
        states.push(S::Fullscreen as u32);
    }
    drop(state);
    if window.is_activated() {
        states.push(S::Activated as u32);
    }
    states
}

fn encode_states(states: &[u32]) -> Vec<u8> {
    states.iter().flat_map(|s| s.to_ne_bytes()).collect()
}

/// The outputs a window is shown on, as seen by `client`.
fn client_outputs(candle: &Candle, window: &Window, client: &Client) -> HashSet<Weak<WlOutput>> {
    let outputs: Vec<Output> = candle.space.outputs_for_element(window);
    outputs.iter().flat_map(|o| o.client_outputs(client)).map(|o| o.downgrade()).collect()
}

fn send_full_state(
    candle: &Candle,
    handle: &ZwlrForeignToplevelHandleV1,
    entry: &ToplevelEntry,
    outputs: &mut HashSet<Weak<WlOutput>>,
) {
    handle.title(entry.title.clone());
    handle.app_id(entry.app_id.clone());
    handle.state(encode_states(&entry.states));
    if let Some(client) = handle.client() {
        let current = client_outputs(candle, &entry.window, &client);
        for output in current.iter().filter_map(|o| o.upgrade().ok()) {
            handle.output_enter(&output);
        }
        *outputs = current;
    }
    if handle.version() >= 3 {
        let parent = entry.parent.and_then(|id| {
            candle
                .foreign_toplevel_manager_state
                .toplevels
                .get(&id)
                .and_then(|p| p.handles.iter().find(|(h, _)| h.client() == handle.client()))
                .map(|(h, _)| h.clone())
        });
        handle.parent(parent.as_ref());
    }
    handle.done();
}

fn create_handle(
    dh: &DisplayHandle,
    manager: &ZwlrForeignToplevelManagerV1,
    window_id: usize,
) -> Option<ZwlrForeignToplevelHandleV1> {
    let client = manager.client()?;
    let handle = client
        .create_resource::<ZwlrForeignToplevelHandleV1, _, State>(
            dh,
            manager.version(),
            HandleData { window_id },
        )
        .ok()?;
    manager.toplevel(&handle);
    Some(handle)
}

/// Bring both toplevel protocols in sync with the window list.
pub fn refresh(candle: &mut Candle) {
    let windows: Vec<Window> = candle
        .space
        .elements()
        .chain(candle.minimized_windows.iter())
        .filter(|w| w.alive())
        .cloned()
        .collect();
    let live_ids: HashSet<usize> = windows.iter().map(Window::id).collect();

    // Windows that went away.
    let removed: Vec<usize> = candle
        .foreign_toplevel_manager_state
        .toplevels
        .keys()
        .filter(|id| !live_ids.contains(id))
        .copied()
        .collect();
    for id in removed {
        if let Some(entry) = candle.foreign_toplevel_manager_state.toplevels.remove(&id) {
            trace!(title = entry.title, "Foreign toplevel closed");
            for (handle, _) in &entry.handles {
                handle.closed();
            }
            entry.ext_handle.send_closed();
            candle.foreign_toplevel_list_state.remove_toplevel(&entry.ext_handle);
        }
    }

    let dh = candle.display_handle.clone();
    for window in &windows {
        let id = window.id();
        let title = window.title();
        let app_id = window.app_id();
        let states = wlr_states(window);
        let parent = shell::parent_window(candle, window).map(|p| p.id());

        if !candle.foreign_toplevel_manager_state.toplevels.contains_key(&id) {
            let ext_handle =
                candle.foreign_toplevel_list_state.new_toplevel::<State>(title.clone(), app_id.clone());
            let entry = ToplevelEntry {
                window: window.clone(),
                title,
                app_id,
                states,
                parent,
                ext_handle,
                handles: Vec::new(),
            };
            candle.foreign_toplevel_manager_state.toplevels.insert(id, entry);

            let managers = candle.foreign_toplevel_manager_state.managers.clone();
            let mut handles = Vec::new();
            for manager in &managers {
                let Some(handle) = create_handle(&dh, manager, id) else {
                    continue;
                };
                let mut outputs = HashSet::new();
                send_full_state(
                    candle,
                    &handle,
                    &candle.foreign_toplevel_manager_state.toplevels[&id],
                    &mut outputs,
                );
                handles.push((handle, outputs));
            }
            candle.foreign_toplevel_manager_state.toplevels.get_mut(&id).unwrap().handles = handles;
            continue;
        }

        // Existing window: send only what changed.
        let mut entry = candle.foreign_toplevel_manager_state.toplevels.remove(&id).unwrap();
        let title_changed = entry.title != title;
        let app_id_changed = entry.app_id != app_id;
        let states_changed = entry.states != states;
        let parent_changed = entry.parent != parent;
        if title_changed {
            entry.title = title;
            entry.ext_handle.send_title(&entry.title);
        }
        if app_id_changed {
            entry.app_id = app_id;
            entry.ext_handle.send_app_id(&entry.app_id);
        }
        if title_changed || app_id_changed {
            entry.ext_handle.send_done();
        }
        entry.states = states;
        entry.parent = parent;

        for (handle, sent_outputs) in entry.handles.iter_mut() {
            let mut changed = false;
            if title_changed {
                handle.title(entry.title.clone());
                changed = true;
            }
            if app_id_changed {
                handle.app_id(entry.app_id.clone());
                changed = true;
            }
            if states_changed {
                handle.state(encode_states(&entry.states));
                changed = true;
            }
            if let Some(client) = handle.client() {
                let current = client_outputs(candle, &entry.window, &client);
                for gone in sent_outputs.difference(&current) {
                    if let Ok(output) = gone.upgrade() {
                        handle.output_leave(&output);
                    }
                    changed = true;
                }
                for new in current.difference(sent_outputs) {
                    if let Ok(output) = new.upgrade() {
                        handle.output_enter(&output);
                    }
                    changed = true;
                }
                *sent_outputs = current;
            }
            if parent_changed && handle.version() >= 3 {
                let parent_handle = entry.parent.and_then(|pid| {
                    candle
                        .foreign_toplevel_manager_state
                        .toplevels
                        .get(&pid)
                        .and_then(|p| p.handles.iter().find(|(h, _)| h.client() == handle.client()))
                        .map(|(h, _)| h.clone())
                });
                handle.parent(parent_handle.as_ref());
                changed = true;
            }
            if changed {
                handle.done();
            }
        }
        candle.foreign_toplevel_manager_state.toplevels.insert(id, entry);
    }

    candle.foreign_toplevel_list_state.cleanup_closed_handles();
}

impl GlobalDispatch2<ZwlrForeignToplevelManagerV1, State> for ManagerGlobalData {
    fn bind(
        &self,
        state: &mut State,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrForeignToplevelManagerV1>,
        data_init: &mut DataInit<'_, State>,
    ) {
        let manager = data_init.init(resource, ManagerData);
        let candle = &mut state.candle;
        let dh = candle.display_handle.clone();

        // Announce every existing window to the new manager.
        let ids: Vec<usize> = candle.foreign_toplevel_manager_state.toplevels.keys().copied().collect();
        for id in ids {
            let Some(handle) = create_handle(&dh, &manager, id) else {
                continue;
            };
            let mut outputs = HashSet::new();
            let entry = &candle.foreign_toplevel_manager_state.toplevels[&id];
            send_full_state(candle, &handle, entry, &mut outputs);
            candle
                .foreign_toplevel_manager_state
                .toplevels
                .get_mut(&id)
                .unwrap()
                .handles
                .push((handle, outputs));
        }
        candle.foreign_toplevel_manager_state.managers.push(manager);
    }

    fn can_view(&self, client: &Client) -> bool {
        (self.filter)(client)
    }
}

impl Dispatch2<ZwlrForeignToplevelManagerV1, State> for ManagerData {
    fn request(
        &self,
        state: &mut State,
        _client: &Client,
        resource: &ZwlrForeignToplevelManagerV1,
        request: zwlr_foreign_toplevel_manager_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
        match request {
            zwlr_foreign_toplevel_manager_v1::Request::Stop => {
                state.candle.foreign_toplevel_manager_state.managers.retain(|m| m != resource);
                resource.finished();
            }
            _ => unreachable!(),
        }
    }

    fn destroyed(&self, state: &mut State, _client: ClientId, resource: &ZwlrForeignToplevelManagerV1) {
        state.candle.foreign_toplevel_manager_state.managers.retain(|m| m != resource);
    }
}

impl Dispatch2<ZwlrForeignToplevelHandleV1, State> for HandleData {
    fn request(
        &self,
        state: &mut State,
        _client: &Client,
        _resource: &ZwlrForeignToplevelHandleV1,
        request: zwlr_foreign_toplevel_handle_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::Request;

        let candle = &mut state.candle;
        let Some(window) = candle
            .foreign_toplevel_manager_state
            .toplevels
            .get(&self.window_id)
            .map(|e| e.window.clone())
            .filter(IsAlive::alive)
        else {
            return;
        };

        match request {
            Request::Activate { .. } => {
                debug!(title = window.title(), "Dock activated window");
                shell::activate_window(candle, &window);
            }
            Request::Close => window.close(),
            Request::SetMaximized => {
                shell::activate_window(candle, &window);
                shell::set_maximized(candle, &window, true);
            }
            Request::UnsetMaximized => shell::set_maximized(candle, &window, false),
            Request::SetMinimized => shell::minimize(candle, &window),
            Request::UnsetMinimized => shell::activate_window(candle, &window),
            Request::SetFullscreen { output } => {
                let output = output.as_ref().and_then(Output::from_resource);
                shell::activate_window(candle, &window);
                shell::set_fullscreen(candle, &window, true, output);
            }
            Request::UnsetFullscreen => shell::set_fullscreen(candle, &window, false, None),
            // Used for minimize animations; Candle has none yet.
            Request::SetRectangle { .. } => {}
            Request::Destroy => {}
            _ => {}
        }
        candle.foreign_toplevel_refresh();
    }

    fn destroyed(&self, state: &mut State, _client: ClientId, resource: &ZwlrForeignToplevelHandleV1) {
        if let Some(entry) = state.candle.foreign_toplevel_manager_state.toplevels.get_mut(&self.window_id) {
            entry.handles.retain(|(h, _)| h != resource);
        }
    }
}
