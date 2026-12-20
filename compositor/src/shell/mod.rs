//! Window management policy.
//!
//! Candle is a floating (stacking) window manager, like the desktops
//! Avalonia applications are designed for:
//!
//! * toplevels are mapped when they commit their first buffer, centred on
//!   the output under the pointer (cascading when another window already
//!   sits there), or centred over their parent for transient dialogs;
//! * transient children always stack above their parent, and a modal
//!   dialog receives focus instead of its parent;
//! * maximize/fullscreen remember the previous geometry and restore it;
//!   the window is only moved once the client has acked and committed the
//!   matching configure, so it never jumps before its content resized;
//! * minimized windows leave the space but stay known to the dock through
//!   the foreign-toplevel protocols.

pub mod decorations;
pub mod focus;
pub mod grabs;
pub mod share_picker;
pub mod snap;
pub mod snap_assist;
pub mod switcher;
pub mod welcome;
pub mod window_menu;
pub mod workspaces;

use std::cell::{RefCell, RefMut};

use smithay::{
    backend::renderer::utils::with_renderer_surface_state,
    desktop::{Window, WindowSurface, layer_map_for_output},
    output::{Output, WeakOutput},
    reexports::{
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
            shell::server::xdg_toplevel,
        },
        wayland_server::{Resource, protocol::wl_surface::WlSurface},
    },
    utils::{IsAlive, Logical, Point, Rectangle, Serial, Size},
    wayland::{
        compositor::{get_parent, with_states},
        seat::WaylandFocus,
        shell::xdg::{
            SurfaceCachedState, ToplevelSurface, XdgToplevelSurfaceData, dialog::ToplevelDialogHint,
        },
    },
};
use tracing::{debug, warn};

use crate::{state::Candle, utils::center_in};

pub use grabs::ResizeState;

/// Compositor-side bookkeeping for a window, stored in its user data.
#[derive(Debug, Default)]
pub struct WindowState {
    /// Geometry to return to when leaving maximized/fullscreen.
    pub restore_geometry: Option<Rectangle<i32, Logical>>,
    pub maximized: bool,
    pub fullscreen_output: Option<WeakOutput>,
    pub minimized: bool,
    /// Location of the window when it was minimized.
    pub minimized_location: Option<Point<i32, Logical>>,
    /// Move the window here once the client committed a configure at least
    /// as new as `serial` (maximize/unmaximize/fullscreen transitions).
    pub pending_location: Option<(Serial, Point<i32, Logical>)>,
    pub resize: ResizeState,
    /// Blur requested by an X11 window through `_KDE_NET_WM_BLUR_BEHIND_REGION`.
    pub x11_blur: Option<crate::protocols::blur::BlurRegion>,
    /// Server-side decoration state (hover, cached title bar and shadow).
    pub decoration: decorations::DecorationState,
    /// App ID derived from the client process, for windows without one.
    pub process_app_id: Option<String>,
    /// "Always on top", set from the window menu or by X11 clients.
    pub above: bool,
    /// Snapped to half or a quarter of the screen.
    pub snapped: Option<snap::Zone>,
    /// The desktop the window is on; `None` for windows shown on all
    /// (X11 menus and tooltips).
    pub workspace: Option<u32>,
    /// Where it was when its desktop was hidden.
    pub workspace_location: Option<Point<i32, Logical>>,
}

/// Z-index of always-on-top windows: above normal windows (`Shell`), below
/// panels (`Top`).
const ABOVE_Z: u8 = 35;

/// Whether `window`, or a window it is transient for, is always on top.
fn effective_above(candle: &Candle, window: &Window) -> bool {
    let mut current = window.clone();
    for _ in 0..32 {
        if window_state(&current).above {
            return true;
        }
        match parent_window(candle, &current) {
            Some(parent) => current = parent,
            None => break,
        }
    }
    false
}

/// Apply always-on-top as z-indices: such windows, and their dialogs, stay
/// above every other window.
pub fn sync_window_layers(candle: &mut Candle) {
    use smithay::desktop::space::{RenderZindex, SpaceElement};
    let windows: Vec<Window> = candle.space.elements().cloned().collect();
    let mut changed = false;
    for window in windows {
        let current = SpaceElement::z_index(&window);
        // Override-redirect X11 windows keep their own (higher) layer.
        if current > RenderZindex::Top as u8 {
            continue;
        }
        let wanted = if effective_above(candle, &window) { ABOVE_Z } else { RenderZindex::Shell as u8 };
        if current != wanted {
            window.override_z_index(wanted);
            // The space orders by z-index when an element is (re)inserted.
            candle.space.raise_element(&window, false);
            changed = true;
        }
    }
    if changed {
        candle.queue_redraw_all();
    }
}

pub fn set_above(candle: &mut Candle, window: &Window, above: bool) {
    window_state(window).above = above;
    if let Some(x11) = window.x11_surface() {
        let _ = x11.set_above(above);
    }
    sync_window_layers(candle);
    raise_window(candle, window);
}

/// An app ID for a client that did not set one: the program name, or for
/// .NET apps started as `dotnet App.dll`, the assembly name.
fn process_app_id(surface: &WlSurface) -> Option<String> {
    let handle = surface.handle().upgrade()?;
    let client = surface.client()?;
    let handle = smithay::reexports::wayland_server::DisplayHandle::from(handle);
    let pid = client.get_credentials(&handle).ok()?.pid;
    app_id_from_cmdline(&crate::utils::process_cmdline(pid)?)
}

fn app_id_from_cmdline(cmdline: &[u8]) -> Option<String> {
    let args: Vec<String> = cmdline
        .split(|b| *b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    let base = |s: &str| s.rsplit('/').next().unwrap_or(s).to_owned();
    let program = base(args.first()?);
    if (program == "dotnet" || program.starts_with("dotnet-"))
        && let Some(dll) = args.iter().skip(1).find(|a| a.ends_with(".dll"))
    {
        return Some(base(dll).trim_end_matches(".dll").to_owned());
    }
    Some(program)
}

/// Blur region an X11 window asked for, if any.
pub fn x11_blur_region(window: &Window) -> Option<crate::protocols::blur::BlurRegion> {
    window.x11_surface()?;
    window_state(window).x11_blur.clone()
}

pub fn window_state(window: &Window) -> RefMut<'_, WindowState> {
    window.user_data().insert_if_missing(|| RefCell::new(WindowState::default()));
    window.user_data().get::<RefCell<WindowState>>().unwrap().borrow_mut()
}

/// Convenience accessors that work for both xdg and X11 windows.
pub trait WindowExt {
    fn title(&self) -> String;
    fn app_id(&self) -> String;
    fn close(&self);
    fn min_size(&self) -> Size<i32, Logical>;
    fn max_size(&self) -> Size<i32, Logical>;
    fn is_modal(&self) -> bool;
    fn is_activated(&self) -> bool;
}

impl WindowExt for Window {
    fn title(&self) -> String {
        match self.underlying_surface() {
            WindowSurface::Wayland(toplevel) => with_states(toplevel.wl_surface(), |states| {
                states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .and_then(|d| d.lock().unwrap().title.clone())
                    .unwrap_or_default()
            }),
            WindowSurface::X11(x11) => x11.title(),
        }
    }

    fn app_id(&self) -> String {
        match self.underlying_surface() {
            WindowSurface::Wayland(toplevel) => {
                let app_id = with_states(toplevel.wl_surface(), |states| {
                    states
                        .data_map
                        .get::<XdgToplevelSurfaceData>()
                        .and_then(|d| d.lock().unwrap().app_id.clone())
                        .unwrap_or_default()
                });
                if !app_id.is_empty() {
                    return app_id;
                }
                // Some toolkits never set an app_id (Avalonia 12's Wayland
                // backend among them): derive one from the client process so
                // the taskbar and window rules can still recognise the app.
                let mut state = window_state(self);
                state
                    .process_app_id
                    .get_or_insert_with(|| process_app_id(toplevel.wl_surface()).unwrap_or_default())
                    .clone()
            }
            WindowSurface::X11(x11) => x11.class(),
        }
    }

    fn close(&self) {
        match self.underlying_surface() {
            WindowSurface::Wayland(toplevel) => toplevel.send_close(),
            WindowSurface::X11(x11) => {
                if let Err(err) = x11.close() {
                    warn!("Failed to close X11 window: {err}");
                }
            }
        }
    }

    fn min_size(&self) -> Size<i32, Logical> {
        match self.underlying_surface() {
            WindowSurface::Wayland(toplevel) => with_states(toplevel.wl_surface(), |states| {
                states.cached_state.get::<SurfaceCachedState>().current().min_size
            }),
            WindowSurface::X11(x11) => x11.min_size().unwrap_or_default(),
        }
    }

    fn max_size(&self) -> Size<i32, Logical> {
        match self.underlying_surface() {
            WindowSurface::Wayland(toplevel) => with_states(toplevel.wl_surface(), |states| {
                states.cached_state.get::<SurfaceCachedState>().current().max_size
            }),
            WindowSurface::X11(x11) => x11.max_size().unwrap_or_default(),
        }
    }

    fn is_modal(&self) -> bool {
        match self.underlying_surface() {
            WindowSurface::Wayland(toplevel) => with_states(toplevel.wl_surface(), |states| {
                states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .is_some_and(|d| d.lock().unwrap().dialog_hint == ToplevelDialogHint::Modal)
            }),
            WindowSurface::X11(x11) => x11.is_modal(),
        }
    }

    fn is_activated(&self) -> bool {
        match self.underlying_surface() {
            WindowSurface::Wayland(toplevel) => {
                toplevel.with_pending_state(|state| state.states.contains(xdg_toplevel::State::Activated))
            }
            WindowSurface::X11(x11) => x11.is_activated(),
        }
    }
}

/// Walk up the subsurface tree to the root surface.
pub fn root_surface(surface: &WlSurface) -> WlSurface {
    let mut root = surface.clone();
    while let Some(parent) = get_parent(&root) {
        root = parent;
    }
    root
}

pub(crate) fn has_buffer(surface: &WlSurface) -> bool {
    with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false)
}

/// The window this window is transient for, if it is known and alive.
pub fn parent_window(candle: &Candle, window: &Window) -> Option<Window> {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => {
            let parent = toplevel.parent()?;
            candle.window_for_surface(&parent)
        }
        WindowSurface::X11(x11) => {
            let parent_id = x11.is_transient_for()?;
            candle
                .space
                .elements()
                .chain(candle.minimized_windows.iter())
                .chain(candle.hidden_windows.iter())
                .find(|w| w.x11_surface().is_some_and(|x| x.window_id() == parent_id))
                .cloned()
        }
    }
}

fn children_of(candle: &Candle, window: &Window) -> Vec<Window> {
    candle
        .space
        .elements()
        .filter(|w| *w != window && parent_window(candle, w).as_ref() == Some(window))
        .cloned()
        .collect()
}

/// The deepest mapped modal dialog of `window`, if any.
pub fn modal_child_of(candle: &Candle, window: &Window) -> Option<Window> {
    let mut current = window.clone();
    let mut found = None;
    // Bounded walk: a malicious client could build a parent cycle.
    for _ in 0..32 {
        let Some(child) = children_of(candle, &current).into_iter().find(|c| c.is_modal()) else {
            break;
        };
        found = Some(child.clone());
        current = child;
    }
    found
}

/// Raise a window and, after it, all its transient children so that dialogs
/// never end up behind their parent.
pub fn raise_window(candle: &mut Candle, window: &Window) {
    let mut stack = vec![window.clone()];
    let mut visited = Vec::new();
    while let Some(window) = stack.pop() {
        if visited.contains(&window) || visited.len() > 64 {
            continue;
        }
        candle.space.raise_element(&window, false);
        if let Some(x11) = window.x11_surface() {
            candle.xwayland.raise_window(x11);
        }
        let mut children = children_of(candle, &window);
        // Keep the children's relative order: raise bottom-most first.
        children.reverse();
        stack.extend(children);
        visited.push(window);
    }
    candle.queue_redraw_all();
}

// -------------------------------------------------------------------------
// Lifecycle
// -------------------------------------------------------------------------

/// A client created a new xdg_toplevel. It is mapped on its first buffer.
pub fn new_toplevel(candle: &mut Candle, toplevel: ToplevelSurface) {
    let window = Window::new_wayland_window(toplevel);
    window_state(&window);
    candle.unmapped_windows.push(window);
}

/// Handle a commit on the root surface of an xdg toplevel.
pub fn toplevel_commit(candle: &mut Candle, surface: &WlSurface) {
    if let Some(index) =
        candle.unmapped_windows.iter().position(|w| w.wl_surface().as_deref() == Some(surface))
    {
        let window = candle.unmapped_windows[index].clone();
        let Some(toplevel) = window.toplevel().cloned() else {
            return;
        };
        if !toplevel.is_initial_configure_sent() {
            send_initial_configure(candle, &window, &toplevel);
            return;
        }
        window.on_commit();
        if has_buffer(surface) {
            candle.unmapped_windows.remove(index);
            map_new_window(candle, window);
        }
        return;
    }

    let Some(window) = candle.window_for_surface(surface) else {
        return;
    };
    window.on_commit();

    if !has_buffer(surface) {
        // A null buffer unmaps the toplevel; it may map again later.
        debug!(title = window.title(), "Toplevel unmapped by client");
        candle.space.unmap_elem(&window);
        candle.minimized_windows.retain(|w| w != &window);
        candle.hidden_windows.retain(|w| w != &window);
        candle.unmapped_windows.push(window.clone());
        {
            let mut state = window_state(&window);
            state.minimized = false;
            state.pending_location = None;
        }
        if candle.focused_window.as_ref() == Some(&window) {
            candle.focused_window = None;
        }
        candle.queue_redraw_all();
        return;
    }

    apply_pending_location(candle, &window);
    snap::keep_in_zone(candle, &window);
    grabs::handle_resize_commit(candle, &window);
}

fn send_initial_configure(candle: &mut Candle, window: &Window, toplevel: &ToplevelSurface) {
    let output = parent_window(candle, window)
        .and_then(|p| candle.space.outputs_for_element(&p).into_iter().next())
        .or_else(|| candle.active_output());
    let area = output.as_ref().map(|o| candle.usable_area(o));
    // The activated state is deliberately *not* part of the initial
    // configure, although xdg-shell allows it: Avalonia 12.1 applies the
    // initial configure before its window core subscribes to activation
    // changes and would never report the window as active. Activation is
    // sent right after the window maps instead.
    toplevel.with_pending_state(|state| {
        // Leave room for the title bar when the window will get one.
        let inset = if state.decoration_mode == Some(DecorationMode::ServerSide) {
            decorations::TITLEBAR_HEIGHT
        } else {
            0
        };
        if let Some(area) = area {
            let content = Size::from((area.size.w, (area.size.h - inset).max(1)));
            state.bounds = Some(content);
            if state.states.contains(xdg_toplevel::State::Maximized) {
                state.size = Some(content);
            }
        }
        if state.states.contains(xdg_toplevel::State::Fullscreen)
            && let Some(output) = &output
        {
            state.size = Some(crate::utils::output_logical_size(output));
        }
    });
    toplevel.send_configure();
}

fn map_new_window(candle: &mut Candle, window: Window) {
    let wants_maximized = window
        .toplevel()
        .is_some_and(|t| t.with_pending_state(|s| s.states.contains(xdg_toplevel::State::Maximized)));
    let wants_fullscreen = window
        .toplevel()
        .is_some_and(|t| t.with_pending_state(|s| s.states.contains(xdg_toplevel::State::Fullscreen)));

    let location = initial_location(candle, &window);
    debug!(title = window.title(), app_id = window.app_id(), ?location, "Mapping window");
    workspaces::adopt(candle, &window);
    candle.space.map_element(window.clone(), location, false);
    candle.animations.window_opened(&window);

    if wants_fullscreen {
        let output = window
            .toplevel()
            .and_then(|t| t.with_pending_state(|s| s.fullscreen_output.clone()))
            .and_then(|o| Output::from_resource(&o));
        set_fullscreen(candle, &window, true, output);
    } else if wants_maximized {
        // Remember a sensible geometry to restore to.
        let geo = candle.space.element_geometry(&window).unwrap_or_default();
        window_state(&window).restore_geometry = Some(geo);
        set_maximized(candle, &window, true);
    }

    sync_window_layers(candle);
    candle.focus_window(&window);
    candle.foreign_toplevel_refresh();
}

/// Map an X11 window that asked to be mapped.
pub fn map_x11_window(candle: &mut Candle, window: Window) {
    let location = initial_location(candle, &window);
    workspaces::adopt(candle, &window);
    candle.space.map_element(window.clone(), location, false);
    // Menus and tooltips (override-redirect) appear at once.
    if window.x11_surface().is_some_and(|x| !x.is_override_redirect()) {
        candle.animations.window_opened(&window);
    }
    if let Some(x11) = window.x11_surface() {
        let geo = Rectangle::new(location, window.geometry().size);
        if let Err(err) = x11.configure(geo) {
            warn!("Failed to configure X11 window: {err}");
        }
    }
    sync_window_layers(candle);
    candle.focus_window(&window);
    candle.foreign_toplevel_refresh();
}

/// Remove every trace of a destroyed or unmapped window.
pub fn remove_window(candle: &mut Candle, window: &Window) {
    candle.space.unmap_elem(window);
    candle.minimized_windows.retain(|w| w != window);
    candle.unmapped_windows.retain(|w| w != window);
    candle.hidden_windows.retain(|w| w != window);
    if candle.focused_window.as_ref() == Some(window) {
        candle.focused_window = None;
        // Give focus back to the parent of a closed dialog.
        if let Some(parent) = parent_window(candle, window)
            && candle.space.elements().any(|w| *w == parent)
        {
            candle.focused_window = Some(parent);
        }
    }
    candle.queue_redraw_all();
    candle.foreign_toplevel_refresh();
}

/// Where to place a newly mapped window (its content; the title bar of a
/// decorated window goes above).
fn initial_location(candle: &Candle, window: &Window) -> Point<i32, Logical> {
    let inset = decoration_inset_for_placement(candle, window);
    let frame_loc = initial_frame_location(candle, window, inset);
    frame_loc + Point::from((0, inset))
}

/// Title bar height a window will have once mapped. Wayland windows may not
/// have acked server-side decorations yet when they are placed.
fn decoration_inset_for_placement(candle: &Candle, window: &Window) -> i32 {
    let server_side = match window.toplevel() {
        Some(toplevel) => {
            toplevel.with_pending_state(|s| s.decoration_mode == Some(DecorationMode::ServerSide))
        }
        None => decorations::is_server_side(candle, window),
    };
    if server_side && window_state(window).fullscreen_output.is_none() {
        decorations::TITLEBAR_HEIGHT
    } else {
        0
    }
}

fn initial_frame_location(candle: &Candle, window: &Window, inset: i32) -> Point<i32, Logical> {
    let size = window.geometry().size + Size::from((0, inset));

    if let Some(parent) = parent_window(candle, window)
        && let Some(parent_geo) = decorations::frame_geometry(candle, &parent)
    {
        let mut loc = center_in(parent_geo, size);
        // Keep the dialog on the parent's output.
        if let Some(output) = candle.space.outputs_for_element(&parent).first() {
            loc = clamp_into(candle.usable_area(output), Rectangle::new(loc, size));
        }
        return loc;
    }

    let Some(output) = candle.active_output() else {
        return Point::from((0, 0));
    };
    let area = candle.usable_area(&output);
    let mut loc = center_in(area, size);
    // Cascade so that windows opened in a row do not stack exactly.
    let step = 32;
    for _ in 0..20 {
        let occupied = candle
            .space
            .elements()
            .filter(|w| *w != window)
            .any(|w| decorations::frame_geometry(candle, w).map(|g| g.loc) == Some(loc));
        if !occupied {
            break;
        }
        loc += Point::from((step, step));
        if loc.x + size.w > area.loc.x + area.size.w || loc.y + size.h > area.loc.y + area.size.h {
            loc = area.loc;
        }
    }
    loc
}

/// Move `rect` so that as much of it as possible lies inside `area`.
pub(crate) fn clamp_into(
    area: Rectangle<i32, Logical>,
    rect: Rectangle<i32, Logical>,
) -> Point<i32, Logical> {
    let max_x = (area.loc.x + area.size.w - rect.size.w).max(area.loc.x);
    let max_y = (area.loc.y + area.size.h - rect.size.h).max(area.loc.y);
    Point::from((rect.loc.x.clamp(area.loc.x, max_x), rect.loc.y.clamp(area.loc.y, max_y)))
}

fn apply_pending_location(candle: &mut Candle, window: &Window) {
    let Some(toplevel) = window.toplevel() else {
        return;
    };
    let pending = window_state(window).pending_location;
    let Some((serial, location)) = pending else {
        return;
    };
    let acked = toplevel.with_cached_state(|state| state.last_acked.as_ref().map(|c| c.serial));
    if acked.is_some_and(|acked| !acked.is_no_older_than(&serial)) || acked.is_none() {
        return;
    }
    window_state(window).pending_location = None;
    candle.space.relocate_element(window, location);
    candle.queue_redraw_all();
}

/// Ask the window to take `geometry`. Wayland windows move once the client
/// commits the new size; X11 windows are configured synchronously.
fn configure_geometry(candle: &mut Candle, window: &Window, geometry: Rectangle<i32, Logical>) {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => {
            toplevel.with_pending_state(|state| state.size = Some(geometry.size));
            match toplevel.send_pending_configure() {
                Some(serial) => window_state(window).pending_location = Some((serial, geometry.loc)),
                None => candle.space.relocate_element(window, geometry.loc),
            }
        }
        WindowSurface::X11(x11) => {
            if let Err(err) = x11.configure(geometry) {
                warn!("Failed to configure X11 window: {err}");
            }
            candle.space.relocate_element(window, geometry.loc);
        }
    }
    candle.queue_redraw_all();
}

pub(crate) fn output_for_window(candle: &Candle, window: &Window) -> Option<Output> {
    candle.space.outputs_for_element(window).into_iter().next().or_else(|| candle.active_output())
}

// -------------------------------------------------------------------------
// State changes
// -------------------------------------------------------------------------

pub fn set_maximized(candle: &mut Candle, window: &Window, maximized: bool) {
    if window_state(window).fullscreen_output.is_some() {
        // Remember the request; it applies when leaving fullscreen.
        window_state(window).maximized = maximized;
        return;
    }
    let Some(output) = output_for_window(candle, window) else {
        return;
    };

    if maximized {
        let current = candle.space.element_geometry(window);
        {
            let mut state = window_state(window);
            // A snapped window already keeps its size from before.
            if !state.maximized && state.snapped.is_none() {
                state.restore_geometry = current.or(state.restore_geometry);
            }
            state.maximized = true;
            state.snapped = None;
        }
        if let Some(toplevel) = window.toplevel() {
            toplevel.with_pending_state(|state| {
                use xdg_toplevel::State;
                for edge in [State::TiledLeft, State::TiledRight, State::TiledTop, State::TiledBottom] {
                    state.states.unset(edge);
                }
            });
        }
        let area = maximized_content_area(candle, window, &output);
        match window.underlying_surface() {
            WindowSurface::Wayland(toplevel) => {
                toplevel.with_pending_state(|state| {
                    state.states.set(xdg_toplevel::State::Maximized);
                });
            }
            WindowSurface::X11(x11) => {
                let _ = x11.set_maximized(true);
            }
        }
        configure_geometry(candle, window, area);
    } else {
        let restore = {
            let mut state = window_state(window);
            state.maximized = false;
            state.restore_geometry.take()
        };
        match window.underlying_surface() {
            WindowSurface::Wayland(toplevel) => {
                toplevel.with_pending_state(|state| {
                    state.states.unset(xdg_toplevel::State::Maximized);
                });
            }
            WindowSurface::X11(x11) => {
                let _ = x11.set_maximized(false);
            }
        }
        match restore {
            Some(geometry) => configure_geometry(candle, window, geometry),
            None => {
                if let Some(toplevel) = window.toplevel() {
                    toplevel.with_pending_state(|state| state.size = None);
                    toplevel.send_pending_configure();
                }
            }
        }
    }
    candle.foreign_toplevel_refresh();
}

/// The usable area of `output` minus the title bar, if the window has one.
pub fn maximized_content_area(candle: &Candle, window: &Window, output: &Output) -> Rectangle<i32, Logical> {
    let mut area = candle.usable_area(output);
    let inset = if decorations::is_server_side(candle, window) { decorations::TITLEBAR_HEIGHT } else { 0 };
    area.loc.y += inset;
    area.size.h = (area.size.h - inset).max(1);
    area
}

pub fn set_fullscreen(candle: &mut Candle, window: &Window, fullscreen: bool, output: Option<Output>) {
    if fullscreen {
        let Some(output) = output.or_else(|| output_for_window(candle, window)) else {
            return;
        };
        let Some(output_geo) = candle.space.output_geometry(&output) else {
            return;
        };
        {
            let current = candle.space.element_geometry(window);
            let mut state = window_state(window);
            if state.fullscreen_output.is_none() && !state.maximized {
                state.restore_geometry = current.or(state.restore_geometry);
            }
            state.fullscreen_output = Some(output.downgrade());
        }
        match window.underlying_surface() {
            WindowSurface::Wayland(toplevel) => {
                let client = candle.display_handle.get_client(toplevel.wl_surface().id()).ok();
                let wl_output = client.and_then(|c| output.client_outputs(&c).next());
                toplevel.with_pending_state(|state| {
                    state.states.set(xdg_toplevel::State::Fullscreen);
                    state.fullscreen_output = wl_output;
                });
            }
            WindowSurface::X11(x11) => {
                let _ = x11.set_fullscreen(true);
            }
        }
        configure_geometry(candle, window, output_geo);
        raise_window(candle, window);
    } else {
        let (was_fullscreen, maximized) = {
            let mut state = window_state(window);
            (state.fullscreen_output.take().is_some(), state.maximized)
        };
        if !was_fullscreen {
            if let Some(toplevel) = window.toplevel() {
                // Still must answer with a configure.
                toplevel.send_pending_configure();
            }
            return;
        }
        match window.underlying_surface() {
            WindowSurface::Wayland(toplevel) => {
                toplevel.with_pending_state(|state| {
                    state.states.unset(xdg_toplevel::State::Fullscreen);
                    state.fullscreen_output = None;
                });
            }
            WindowSurface::X11(x11) => {
                let _ = x11.set_fullscreen(false);
            }
        }
        if maximized {
            window_state(window).maximized = false;
            set_maximized(candle, window, true);
        } else {
            let restore = window_state(window).restore_geometry.take();
            match restore {
                Some(geometry) => configure_geometry(candle, window, geometry),
                None => {
                    if let Some(toplevel) = window.toplevel() {
                        toplevel.with_pending_state(|state| state.size = None);
                        toplevel.send_pending_configure();
                    }
                }
            }
        }
    }
    candle.foreign_toplevel_refresh();
}

pub fn minimize(candle: &mut Candle, window: &Window) {
    let Some(location) = candle.space.element_location(window) else {
        return;
    };
    {
        let mut state = window_state(window);
        state.minimized = true;
        state.minimized_location = Some(location);
    }
    if let Some(x11) = window.x11_surface() {
        let _ = x11.set_hidden(true);
    }
    candle.space.unmap_elem(window);
    if !candle.minimized_windows.contains(window) {
        candle.minimized_windows.push(window.clone());
    }
    if candle.focused_window.as_ref() == Some(window) {
        candle.focused_window = None;
    }
    candle.queue_redraw_all();
    candle.foreign_toplevel_refresh();
}

/// Bring a window to the front, restoring it if it was minimized.
pub fn activate_window(candle: &mut Candle, window: &Window) {
    // A window on another desktop: go there, as Windows does.
    if candle.hidden_windows.contains(window)
        && let Some(index) = workspaces::desktop_of(candle, window)
    {
        workspaces::switch_to(candle, index);
    }
    if let Some(index) = candle.minimized_windows.iter().position(|w| w == window) {
        candle.minimized_windows.remove(index);
        let location = {
            let mut state = window_state(window);
            state.minimized = false;
            state.minimized_location.take()
        };
        if let Some(x11) = window.x11_surface() {
            let _ = x11.set_hidden(false);
        }
        let location = location.unwrap_or_else(|| initial_location(candle, window));
        candle.space.map_element(window.clone(), location, false);
    }
    if candle.space.elements().any(|w| w == window) {
        candle.focus_window(window);
    }
}

pub fn toggle_maximized(candle: &mut Candle, window: &Window) {
    let maximized = window_state(window).maximized;
    set_maximized(candle, window, !maximized);
}

pub fn toggle_fullscreen(candle: &mut Candle, window: &Window) {
    let fullscreen = window_state(window).fullscreen_output.is_some();
    set_fullscreen(candle, window, !fullscreen, None);
}

pub fn is_fullscreen_on(window: &Window, output: &Output) -> bool {
    window_state(window).fullscreen_output.as_ref().is_some_and(|o| o == output)
}

// -------------------------------------------------------------------------
// Periodic maintenance
// -------------------------------------------------------------------------

/// Send configures that accumulated during this loop iteration (activation
/// changes, size changes). Runs last, after focus was updated.
pub fn send_pending_configures(candle: &Candle) {
    for window in candle
        .space
        .elements()
        .chain(candle.minimized_windows.iter())
        .chain(candle.unmapped_windows.iter())
        .chain(candle.hidden_windows.iter())
    {
        if let Some(toplevel) = window.toplevel()
            && toplevel.is_initial_configure_sent()
        {
            toplevel.send_pending_configure();
        }
    }
}

/// Drop windows whose client went away.
pub fn refresh_windows(candle: &mut Candle) {
    candle.minimized_windows.retain(IsAlive::alive);
    candle.unmapped_windows.retain(IsAlive::alive);
    candle.hidden_windows.retain(IsAlive::alive);
    if candle.focused_window.as_ref().is_some_and(|w| !w.alive()) {
        candle.focused_window = None;
    }
}

/// Keep windows reachable after the output layout changed.
pub fn fixup_window_positions(candle: &mut Candle) {
    let windows: Vec<Window> = candle.space.elements().cloned().collect();
    let output_areas: Vec<(Output, Rectangle<i32, Logical>)> =
        candle.space.outputs().map(|o| (o.clone(), candle.usable_area(o))).collect();

    for window in windows {
        let (fullscreen, maximized) = {
            let state = window_state(&window);
            (state.fullscreen_output.clone(), state.maximized)
        };
        if let Some(weak) = fullscreen {
            match weak.upgrade() {
                Some(output) if candle.space.output_geometry(&output).is_some() => {
                    let geo = candle.space.output_geometry(&output).unwrap();
                    if candle.space.element_geometry(&window) != Some(geo) {
                        configure_geometry(candle, &window, geo);
                    }
                }
                _ => set_fullscreen(candle, &window, false, None),
            }
            continue;
        }
        if maximized {
            if let Some(output) = output_for_window(candle, &window) {
                let area = maximized_content_area(candle, &window, &output);
                if candle.space.element_geometry(&window) != Some(area) {
                    configure_geometry(candle, &window, area);
                }
            }
            continue;
        }
        if snap::is_snapped(&window) {
            snap::refit(candle, &window);
            continue;
        }
        let Some(geo) = decorations::frame_geometry(candle, &window) else {
            continue;
        };
        // A window is reachable if its title-bar area is on some output.
        let grab_area = Rectangle::new(geo.loc, Size::from((geo.size.w, geo.size.h.min(48))));
        let visible = output_areas.iter().any(|(_, area)| area.overlaps(grab_area));
        if !visible && let Some((_, area)) = output_areas.first() {
            let inset = decorations::top_inset(candle, &window);
            let loc = center_in(*area, geo.size) + Point::from((0, inset));
            candle.space.relocate_element(&window, loc);
            if let Some(x11) = window.x11_surface() {
                let _ = x11.configure(Rectangle::new(loc, window.geometry().size));
            }
        }
    }

    for (output, _) in output_areas {
        layer_map_for_output(&output).arrange();
    }
}

/// The topmost window on `output`, if it is fullscreen there. Such a window
/// is drawn above top-layer surfaces (panels, docks).
pub fn fullscreen_window_on(candle: &Candle, output: &Output) -> Option<Window> {
    let top = candle.space.elements_for_output(output).last()?;
    is_fullscreen_on(top, output).then(|| top.clone())
}

#[cfg(test)]
mod tests {
    use super::app_id_from_cmdline;

    #[test]
    fn process_app_ids() {
        assert_eq!(
            app_id_from_cmdline(b"/usr/bin/dotnet\0/opt/app/Settings.dll\0--x\0").as_deref(),
            Some("Settings")
        );
        assert_eq!(
            app_id_from_cmdline(b"/usr/lib/candle/DesktopSettings\0").as_deref(),
            Some("DesktopSettings")
        );
        assert_eq!(app_id_from_cmdline(b"").as_deref(), None);
    }
}
