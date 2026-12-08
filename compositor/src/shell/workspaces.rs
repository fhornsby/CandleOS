//! Virtual desktops ("workspaces"), the Windows way: every screen switches
//! together; Ctrl+Super+Left/Right go to the neighbouring desktop,
//! Ctrl+Super+D adds one and Ctrl+Super+F4 closes the current one (its
//! windows move next door); Ctrl+Super+Shift+Left/Right take the focused
//! window along.
//!
//! Only the active desktop's windows are in the `Space`. The others wait in
//! `Candle::hidden_windows`, remembering where they were; minimized windows
//! of other desktops wait there too, so the taskbar and Alt+Tab only show
//! the current desktop, as on Windows.

use smithay::{
    desktop::Window,
    utils::{IsAlive, Logical, Point},
};
use tracing::info;

use super::{children_of, initial_location, window_state};
use crate::state::Candle;

/// The desktops, by stable id, in their order.
#[derive(Debug)]
pub struct Workspaces {
    ids: Vec<u32>,
    active: usize,
    next_id: u32,
    /// The desktop on screen at the last sync, and its place then (to
    /// slide the right way when switching).
    shown: (u32, usize),
}

impl Default for Workspaces {
    fn default() -> Self {
        Self { ids: vec![1], active: 0, next_id: 2, shown: (1, 0) }
    }
}

impl Workspaces {
    pub fn ids(&self) -> &[u32] {
        &self.ids
    }

    pub fn active(&self) -> usize {
        self.active
    }

    pub fn active_id(&self) -> u32 {
        self.ids[self.active]
    }

    pub fn index_of(&self, id: u32) -> Option<usize> {
        self.ids.iter().position(|i| *i == id)
    }

    /// "Desktop 2": names follow the order, like Windows.
    pub fn name(&self, index: usize) -> String {
        format!("Desktop {}", index + 1)
    }
}

/// A newly mapped window belongs to the current desktop.
pub fn adopt(candle: &Candle, window: &Window) {
    window_state(window).workspace = Some(candle.workspaces.active_id());
}

pub fn switch_to(candle: &mut Candle, index: usize) {
    if index >= candle.workspaces.ids.len() || index == candle.workspaces.active {
        return;
    }
    info!(desktop = index + 1, "Switching desktop");
    candle.workspaces.active = index;
    sync(candle);
}

/// Go `delta` desktops along; no wrapping, as on Windows.
pub fn switch_by(candle: &mut Candle, delta: isize) {
    let target = candle.workspaces.active as isize + delta;
    if target >= 0 {
        switch_to(candle, target as usize);
    }
}

/// Add a desktop at the end and go to it.
pub fn add(candle: &mut Candle) {
    let id = candle.workspaces.next_id;
    candle.workspaces.next_id += 1;
    candle.workspaces.ids.push(id);
    let index = candle.workspaces.ids.len() - 1;
    candle.workspaces.active = index;
    info!(desktop = index + 1, "New desktop");
    sync(candle);
}

/// Close a desktop; its windows go to the one before it (or after, for the
/// first). The last desktop cannot be closed.
pub fn remove(candle: &mut Candle, index: usize) {
    let workspaces = &mut candle.workspaces;
    if workspaces.ids.len() < 2 || index >= workspaces.ids.len() {
        return;
    }
    let removed = workspaces.ids[index];
    let target = workspaces.ids[if index > 0 { index - 1 } else { 1 }];
    for window in all_windows(candle) {
        let mut state = window_state(&window);
        if state.workspace == Some(removed) {
            state.workspace = Some(target);
        }
    }
    let workspaces = &mut candle.workspaces;
    let active_id = workspaces.active_id();
    workspaces.ids.remove(index);
    let active_id = if active_id == removed { target } else { active_id };
    workspaces.active = workspaces.index_of(active_id).unwrap_or(0);
    info!(desktop = index + 1, "Closed desktop");
    sync(candle);
}

/// Move a window (and its dialogs) `delta` desktops along, and follow it.
pub fn move_window_by(candle: &mut Candle, window: &Window, delta: isize) {
    let target = candle.workspaces.active as isize + delta;
    if target < 0 || target as usize >= candle.workspaces.ids.len() {
        return;
    }
    move_window(candle, window, target as usize);
    let window = window.clone();
    switch_to(candle, target as usize);
    candle.focus_window(&window);
}

/// Put a window (and its dialogs) on another desktop.
pub fn move_window(candle: &mut Candle, window: &Window, index: usize) {
    let Some(&id) = candle.workspaces.ids.get(index) else {
        return;
    };
    let mut family = vec![window.clone()];
    let mut i = 0;
    while i < family.len() {
        let children = children_of(candle, &family[i]);
        family.extend(children);
        i += 1;
    }
    for member in &family {
        window_state(member).workspace = Some(id);
    }
    sync(candle);
}

/// The index of the desktop a window is on.
pub fn desktop_of(candle: &Candle, window: &Window) -> Option<usize> {
    window_state(window).workspace.and_then(|id| candle.workspaces.index_of(id))
}

fn all_windows(candle: &Candle) -> Vec<Window> {
    candle
        .space
        .elements()
        .chain(candle.minimized_windows.iter())
        .chain(candle.hidden_windows.iter())
        .cloned()
        .collect()
}

fn on_active(candle: &Candle, window: &Window) -> bool {
    // Windows without a desktop (X11 menus and tooltips) are everywhere.
    window_state(window).workspace.is_none_or(|id| id == candle.workspaces.active_id())
}

/// Show the active desktop's windows and hide the rest.
fn sync(candle: &mut Candle) {
    // Switching desktops slides the old one's windows out: note them.
    let (shown_id, shown_index) = candle.workspaces.shown;
    let switching = shown_id != candle.workspaces.active_id();
    let leaving: Vec<(Window, Point<i32, Logical>)> = if switching {
        candle.space.elements().filter_map(|w| Some((w.clone(), candle.space.element_location(w)?))).collect()
    } else {
        Vec::new()
    };
    if switching {
        let to = candle.workspaces.active;
        // A closed desktop gives way to its neighbour on the left.
        let from = candle.workspaces.index_of(shown_id).unwrap_or(shown_index);
        let direction = if to > from { 1 } else { -1 };
        candle.workspaces.shown = (candle.workspaces.active_id(), to);
        let leaving = leaving.into_iter().filter(|(w, _)| !on_active(candle, w)).collect();
        candle.animations.begin_slide(direction, leaving);
    }

    // Hide, bottom to top so the stacking order comes back the same.
    let shown: Vec<Window> = candle.space.elements().cloned().collect();
    for window in shown {
        if on_active(candle, &window) {
            continue;
        }
        let location = candle.space.element_location(&window);
        window_state(&window).workspace_location = location;
        candle.space.unmap_elem(&window);
        if let Some(x11) = window.x11_surface() {
            let _ = x11.set_hidden(true);
        }
        candle.hidden_windows.push(window);
    }
    let minimized: Vec<Window> = candle.minimized_windows.clone();
    for window in minimized {
        if !on_active(candle, &window) {
            candle.minimized_windows.retain(|w| *w != window);
            candle.hidden_windows.push(window);
        }
    }

    // Show.
    let hidden = std::mem::take(&mut candle.hidden_windows);
    for window in hidden {
        if !window.alive() {
            continue;
        }
        if !on_active(candle, &window) {
            candle.hidden_windows.push(window);
            continue;
        }
        if window_state(&window).minimized {
            candle.minimized_windows.push(window);
            continue;
        }
        let location = window_state(&window).workspace_location.take();
        let location = location.unwrap_or_else(|| initial_location(candle, &window));
        if let Some(x11) = window.x11_surface() {
            let _ = x11.set_hidden(false);
        }
        candle.space.map_element(window, location, false);
    }
    super::sync_window_layers(candle);

    // Focus the topmost window of the desktop, if any.
    let focused_here =
        candle.focused_window.as_ref().is_some_and(|w| candle.space.elements().any(|e| e == w));
    if !focused_here {
        let top = candle
            .space
            .elements()
            .rev()
            .find(|w| !w.is_x11() || w.x11_surface().is_some_and(|x| !x.is_override_redirect()))
            .cloned();
        match top {
            Some(window) => candle.focus_window(&window),
            None => candle.focused_window = None,
        }
    }
    candle.window_menu = None;
    candle.switcher = None;
    candle.foreign_toplevel_refresh();
    crate::protocols::workspace::refresh(candle);
    candle.queue_redraw_all();
}
