//! Interactive move and resize, for pointer and touch.

use smithay::{
    desktop::{Window, WindowSurface},
    input::{
        Seat,
        pointer::{
            AxisFrame, ButtonEvent, Focus, GestureHoldBeginEvent, GestureHoldEndEvent,
            GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent,
            GestureSwipeEndEvent, GestureSwipeUpdateEvent, GrabStartData as PointerGrabStartData,
            MotionEvent, PointerGrab, PointerInnerHandle, RelativeMotionEvent,
        },
        touch::{GrabStartData as TouchGrabStartData, TouchGrab, TouchInnerHandle},
    },
    output::Output,
    reexports::{wayland_protocols::xdg::shell::server::xdg_toplevel, wayland_server::Resource},
    utils::{IsAlive, Logical, Point, Rectangle, Serial, Size},
    wayland::seat::WaylandFocus,
    xwayland::xwm::ResizeEdge as X11ResizeEdge,
};

use super::{WindowExt, window_state};
use crate::{
    shell::focus::PointerFocusTarget,
    state::{Candle, State},
};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct ResizeEdge: u32 {
        const TOP = 1;
        const BOTTOM = 2;
        const LEFT = 4;
        const RIGHT = 8;
        const TOP_LEFT = Self::TOP.bits() | Self::LEFT.bits();
        const BOTTOM_LEFT = Self::BOTTOM.bits() | Self::LEFT.bits();
        const TOP_RIGHT = Self::TOP.bits() | Self::RIGHT.bits();
        const BOTTOM_RIGHT = Self::BOTTOM.bits() | Self::RIGHT.bits();
    }
}

impl From<xdg_toplevel::ResizeEdge> for ResizeEdge {
    fn from(edge: xdg_toplevel::ResizeEdge) -> Self {
        Self::from_bits_truncate(edge as u32)
    }
}

impl From<X11ResizeEdge> for ResizeEdge {
    fn from(edge: X11ResizeEdge) -> Self {
        match edge {
            X11ResizeEdge::Top => Self::TOP,
            X11ResizeEdge::Bottom => Self::BOTTOM,
            X11ResizeEdge::Left => Self::LEFT,
            X11ResizeEdge::Right => Self::RIGHT,
            X11ResizeEdge::TopLeft => Self::TOP_LEFT,
            X11ResizeEdge::TopRight => Self::TOP_RIGHT,
            X11ResizeEdge::BottomLeft => Self::BOTTOM_LEFT,
            X11ResizeEdge::BottomRight => Self::BOTTOM_RIGHT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResizeData {
    pub edges: ResizeEdge,
    pub initial_location: Point<i32, Logical>,
    pub initial_size: Size<i32, Logical>,
}

/// Interactive resize progress, stored per window.
///
/// While resizing from the top or left edge, the window must move by the
/// amount its size changed, but only once the client committed a buffer of
/// the new size; otherwise the content would jitter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ResizeState {
    #[default]
    NotResizing,
    Resizing(ResizeData),
    /// The grab ended; waiting for the client to ack the final configure.
    WaitingForFinalAck(ResizeData, Serial),
    /// Final configure acked; waiting for the matching commit.
    WaitingForCommit(ResizeData),
}

/// Re-anchor a window being resized from the top/left edge after a commit.
pub fn handle_resize_commit(candle: &mut Candle, window: &Window) {
    let state = window_state(window).resize;
    let data = match state {
        ResizeState::Resizing(data) | ResizeState::WaitingForFinalAck(data, _) => data,
        ResizeState::WaitingForCommit(data) => {
            window_state(window).resize = ResizeState::NotResizing;
            data
        }
        ResizeState::NotResizing => return,
    };
    if !data.edges.intersects(ResizeEdge::TOP_LEFT) {
        return;
    }
    let Some(mut location) = candle.space.element_location(window) else {
        return;
    };
    let size = window.geometry().size;
    if data.edges.intersects(ResizeEdge::LEFT) {
        location.x = data.initial_location.x + (data.initial_size.w - size.w);
    }
    if data.edges.intersects(ResizeEdge::TOP) {
        location.y = data.initial_location.y + (data.initial_size.h - size.h);
    }
    candle.space.relocate_element(window, location);
}

/// The client acked a configure; progress the resize state machine.
pub fn handle_resize_ack(window: &Window, serial: Serial) {
    let mut state = window_state(window);
    if let ResizeState::WaitingForFinalAck(data, final_serial) = state.resize
        && serial.is_no_older_than(&final_serial)
    {
        state.resize = ResizeState::WaitingForCommit(data);
    }
}

fn clamp_size(window: &Window, size: Size<i32, Logical>) -> Size<i32, Logical> {
    let min = window.min_size();
    let max = window.max_size();
    let min_w = min.w.max(1);
    let min_h = min.h.max(1);
    let max_w = if max.w == 0 { i32::MAX } else { max.w.max(min_w) };
    let max_h = if max.h == 0 { i32::MAX } else { max.h.max(min_h) };
    Size::from((size.w.clamp(min_w, max_w), size.h.clamp(min_h, max_h)))
}

fn resize_to(
    candle: &mut Candle,
    window: &Window,
    data: &ResizeData,
    delta: Point<f64, Logical>,
) -> Size<i32, Logical> {
    let mut w = data.initial_size.w as f64;
    let mut h = data.initial_size.h as f64;
    if data.edges.intersects(ResizeEdge::LEFT) {
        w -= delta.x;
    } else if data.edges.intersects(ResizeEdge::RIGHT) {
        w += delta.x;
    }
    if data.edges.intersects(ResizeEdge::TOP) {
        h -= delta.y;
    } else if data.edges.intersects(ResizeEdge::BOTTOM) {
        h += delta.y;
    }
    let size = clamp_size(window, Size::from((w.round() as i32, h.round() as i32)));

    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => {
            toplevel.with_pending_state(|state| {
                state.states.set(xdg_toplevel::State::Resizing);
                state.size = Some(size);
            });
            toplevel.send_pending_configure();
        }
        WindowSurface::X11(x11) => {
            let mut location = candle.space.element_location(window).unwrap_or(data.initial_location);
            if data.edges.intersects(ResizeEdge::LEFT) {
                location.x = data.initial_location.x + (data.initial_size.w - size.w);
            }
            if data.edges.intersects(ResizeEdge::TOP) {
                location.y = data.initial_location.y + (data.initial_size.h - size.h);
            }
            let _ = x11.configure(Rectangle::new(location, size));
            candle.space.relocate_element(window, location);
        }
    }
    size
}

fn finish_resize(
    candle: &mut Candle,
    window: &Window,
    data: ResizeData,
    size: Size<i32, Logical>,
    serial: Serial,
) {
    if !window.alive() {
        return;
    }
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => {
            toplevel.with_pending_state(|state| {
                state.states.unset(xdg_toplevel::State::Resizing);
                state.size = Some(size);
            });
            let final_serial = toplevel.send_pending_configure().unwrap_or(serial);
            window_state(window).resize = ResizeState::WaitingForFinalAck(data, final_serial);
        }
        WindowSurface::X11(_) => {
            window_state(window).resize = ResizeState::NotResizing;
        }
    }
    candle.queue_redraw_all();
}

/// Start an interactive resize if `serial` matches an active implicit grab
/// on `window`.
pub fn start_resize(
    state: &mut State,
    seat: &Seat<State>,
    window: &Window,
    edges: ResizeEdge,
    serial: Serial,
) {
    let candle = &mut state.candle;
    let Some(geometry) = candle.space.element_geometry(window) else {
        return;
    };
    if window_state(window).fullscreen_output.is_some() {
        return;
    }
    let data = ResizeData { edges, initial_location: geometry.loc, initial_size: geometry.size };

    if let Some(touch) = seat.get_touch()
        && touch.has_grab(serial)
        && let Some(start_data) = touch.grab_start_data()
        && grab_focus_matches(&start_data.focus, window)
    {
        window_state(window).resize = ResizeState::Resizing(data);
        let grab = TouchResizeGrab { start_data, window: window.clone(), data, last_size: geometry.size };
        touch.set_grab(state, grab, serial);
        return;
    }

    let Some(pointer) = seat.get_pointer() else {
        return;
    };
    // X11 clients do not have a Wayland serial for the click; Xwayland
    // forwards the request while the button is held, which is what the
    // implicit grab check below verifies for Wayland clients.
    let has_grab = pointer.has_grab(serial) || (window.is_x11() && pointer.is_grabbed());
    let Some(start_data) = pointer.grab_start_data() else {
        return;
    };
    if !has_grab || !grab_focus_matches(&start_data.focus, window) {
        return;
    }
    // A snapped window's inner edge is the divider between the halves.
    let inner = edges.intersects(ResizeEdge::LEFT | ResizeEdge::RIGHT)
        && super::snap::is_inner_edge(window, edges.intersects(ResizeEdge::LEFT));
    let split = inner.then(|| super::output_for_window(&state.candle, window)).flatten();
    if split.is_none() {
        window_state(window).resize = ResizeState::Resizing(data);
    }
    let grab =
        PointerResizeGrab { start_data, window: window.clone(), data, last_size: geometry.size, split };
    pointer.set_grab(state, grab, serial, Focus::Clear);
}

/// Start an interactive move if `serial` matches an active implicit grab.
pub fn start_move(state: &mut State, seat: &Seat<State>, window: &Window, serial: Serial) {
    if let Some(touch) = seat.get_touch()
        && touch.has_grab(serial)
        && let Some(start_data) = touch.grab_start_data()
        && grab_focus_matches(&start_data.focus, window)
    {
        let initial_location = prepare_move(&mut state.candle, window, start_data.location);
        let grab = TouchMoveGrab { start_data, window: window.clone(), initial_location };
        touch.set_grab(state, grab, serial);
        return;
    }

    let Some(pointer) = seat.get_pointer() else {
        return;
    };
    let has_grab = pointer.has_grab(serial) || (window.is_x11() && pointer.is_grabbed());
    let Some(start_data) = pointer.grab_start_data() else {
        return;
    };
    if !has_grab || !grab_focus_matches(&start_data.focus, window) {
        return;
    }
    let initial_location = prepare_move(&mut state.candle, window, start_data.location);
    let grab = PointerMoveGrab { start_data, window: window.clone(), initial_location, snap: None };
    pointer.set_grab(state, grab, serial, Focus::Clear);
}

fn grab_focus_matches(focus: &Option<(PointerFocusTarget, Point<f64, Logical>)>, window: &Window) -> bool {
    let Some((target, _)) = focus else {
        return false;
    };
    if let PointerFocusTarget::Decoration(decoration) = target {
        return decoration.0 == *window;
    }
    match (target, window.wl_surface()) {
        (_, Some(surface)) => target.same_client_as(&surface.id()),
        _ => matches!(target, PointerFocusTarget::X11Surface(x) if Some(x) == window.x11_surface()),
    }
}

/// Dragging a maximized window un-maximizes it, keeping the grabbed point
/// under the pointer at the same relative position.
fn prepare_move(candle: &mut Candle, window: &Window, pointer: Point<f64, Logical>) -> Point<i32, Logical> {
    let geometry = candle.space.element_geometry(window).unwrap_or_default();
    let (maximized, snapped, fullscreen, restore) = {
        let state = window_state(window);
        (state.maximized, state.snapped.is_some(), state.fullscreen_output.is_some(), state.restore_geometry)
    };
    if fullscreen || !(maximized || snapped) {
        return geometry.loc;
    }
    let restore_size = restore.map(|r| r.size).unwrap_or(geometry.size);
    let fraction = if geometry.size.w > 0 {
        ((pointer.x - geometry.loc.x as f64) / geometry.size.w as f64).clamp(0.0, 1.0)
    } else {
        0.5
    };
    let new_loc =
        Point::from(((pointer.x - fraction * restore_size.w as f64).round() as i32, geometry.loc.y));
    window_state(window).restore_geometry = Some(Rectangle::new(new_loc, restore_size));
    if maximized {
        super::set_maximized(candle, window, false);
    } else {
        super::snap::set_snapped(candle, window, None);
    }
    // The location is applied immediately for the grab; drop the pending
    // move from the unmaximize so it does not snap back later.
    window_state(window).pending_location = None;
    candle.space.relocate_element(window, new_loc);
    new_loc
}

pub struct PointerMoveGrab {
    start_data: PointerGrabStartData<State>,
    window: Window,
    initial_location: Point<i32, Logical>,
    /// The screen edge under the pointer: where the window snaps on release.
    snap: Option<(Output, super::snap::Target)>,
}

impl PointerMoveGrab {
    fn update_snap(&mut self, candle: &mut Candle, pointer: Point<f64, Logical>) {
        let snap = super::snap::target_at(candle, pointer);
        if snap == self.snap {
            return;
        }
        candle.snap_preview = snap.as_ref().map(|(output, target)| {
            super::snap::Preview::new(super::snap::preview_frame(candle, output, *target))
        });
        self.snap = snap;
        candle.queue_redraw_all();
    }
}

impl PointerGrab<State> for PointerMoveGrab {
    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        handle.motion(data, None, event);
        if !self.window.alive() {
            handle.unset_grab(self, data, event.serial, event.time, true);
            return;
        }
        let delta = event.location - self.start_data.location;
        let mut location: Point<i32, Logical> = (self.initial_location.to_f64() + delta).to_i32_round();
        let candle = &mut data.candle;
        // Keep the title bar reachable: never above the top of the layout.
        if let Some(top) =
            candle.space.outputs().filter_map(|o| candle.space.output_geometry(o)).map(|g| g.loc.y).min()
        {
            location.y = location.y.max(top + super::decorations::top_inset(candle, &self.window));
        }
        candle.space.relocate_element(&self.window, location);
        if let Some(x11) = self.window.x11_surface() {
            let _ = x11.configure(Rectangle::new(location, self.window.geometry().size));
        }
        candle.queue_redraw_all();
        self.update_snap(candle, event.location);
    }

    fn relative_motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>, event: &ButtonEvent) {
        handle.button(data, event);
        if handle.current_pressed().is_empty() {
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>, details: AxisFrame) {
        handle.axis(data, details)
    }

    fn frame(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event)
    }
    fn gesture_swipe_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event)
    }
    fn gesture_swipe_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event)
    }
    fn gesture_pinch_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event)
    }
    fn gesture_pinch_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event)
    }
    fn gesture_pinch_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event)
    }
    fn gesture_hold_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event)
    }
    fn gesture_hold_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event)
    }

    fn start_data(&self) -> &PointerGrabStartData<State> {
        &self.start_data
    }

    /// Released over a screen edge: snap there.
    fn unset(&mut self, data: &mut State) {
        let candle = &mut data.candle;
        if candle.snap_preview.take().is_some() {
            candle.queue_redraw_all();
        }
        let Some((_, target)) = self.snap.take() else {
            return;
        };
        if !self.window.alive() {
            return;
        }
        match target {
            super::snap::Target::Maximize => super::set_maximized(candle, &self.window, true),
            super::snap::Target::Zone(zone) => {
                super::snap::set_snapped(candle, &self.window, Some(zone));
                // Offer the other half once this grab is gone.
                let window = self.window.clone();
                candle
                    .loop_handle
                    .insert_idle(move |state| super::snap_assist::offer(state, &window, zone, false));
            }
        }
    }
}

pub struct PointerResizeGrab {
    start_data: PointerGrabStartData<State>,
    window: Window,
    data: ResizeData,
    last_size: Size<i32, Logical>,
    /// Moving the divider between snapped windows on this output, rather
    /// than resizing the one window.
    split: Option<Output>,
}

impl PointerGrab<State> for PointerResizeGrab {
    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        handle.motion(data, None, event);
        if !self.window.alive() {
            handle.unset_grab(self, data, event.serial, event.time, true);
            return;
        }
        if let Some(output) = &self.split {
            super::snap::drag_split(&mut data.candle, output, event.location.x, false);
            return;
        }
        let delta = event.location - self.start_data.location;
        self.last_size = resize_to(&mut data.candle, &self.window, &self.data, delta);
    }

    fn relative_motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>, event: &ButtonEvent) {
        handle.button(data, event);
        if handle.current_pressed().is_empty() {
            handle.unset_grab(self, data, event.serial, event.time, true);
            if let Some(output) = &self.split {
                let x = handle.current_location().x;
                super::snap::drag_split(&mut data.candle, output, x, true);
                return;
            }
            finish_resize(&mut data.candle, &self.window, self.data, self.last_size, event.serial);
        }
    }

    fn axis(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>, details: AxisFrame) {
        handle.axis(data, details)
    }

    fn frame(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event)
    }
    fn gesture_swipe_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event)
    }
    fn gesture_swipe_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event)
    }
    fn gesture_pinch_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event)
    }
    fn gesture_pinch_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event)
    }
    fn gesture_pinch_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event)
    }
    fn gesture_hold_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event)
    }
    fn gesture_hold_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event)
    }

    fn start_data(&self) -> &PointerGrabStartData<State> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut State) {}
}

pub struct TouchMoveGrab {
    start_data: TouchGrabStartData<State>,
    window: Window,
    initial_location: Point<i32, Logical>,
}

impl TouchGrab<State> for TouchMoveGrab {
    fn down(
        &mut self,
        _data: &mut State,
        _handle: &mut TouchInnerHandle<'_, State>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        _event: &smithay::input::touch::DownEvent,
    ) {
    }

    fn up(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        event: &smithay::input::touch::UpEvent,
    ) {
        if event.slot != self.start_data.slot {
            return;
        }
        handle.up(data, event);
        handle.unset_grab(self, data);
    }

    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &smithay::input::touch::MotionEvent,
    ) {
        if event.slot != self.start_data.slot {
            return;
        }
        if !self.window.alive() {
            handle.unset_grab(self, data);
            return;
        }
        let delta = event.location - self.start_data.location;
        let location = (self.initial_location.to_f64() + delta).to_i32_round();
        data.candle.space.relocate_element(&self.window, location);
        if let Some(x11) = self.window.x11_surface() {
            let _ = x11.configure(Rectangle::new(location, self.window.geometry().size));
        }
        data.candle.queue_redraw_all();
    }

    fn frame(&mut self, _data: &mut State, _handle: &mut TouchInnerHandle<'_, State>) {}

    fn cancel(&mut self, data: &mut State, handle: &mut TouchInnerHandle<'_, State>) {
        handle.cancel(data);
        handle.unset_grab(self, data);
    }

    fn shape(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        event: &smithay::input::touch::ShapeEvent,
    ) {
        handle.shape(data, event)
    }

    fn orientation(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        event: &smithay::input::touch::OrientationEvent,
    ) {
        handle.orientation(data, event)
    }

    fn start_data(&self) -> &TouchGrabStartData<State> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut State) {}
}

pub struct TouchResizeGrab {
    start_data: TouchGrabStartData<State>,
    window: Window,
    data: ResizeData,
    last_size: Size<i32, Logical>,
}

impl TouchGrab<State> for TouchResizeGrab {
    fn down(
        &mut self,
        _data: &mut State,
        _handle: &mut TouchInnerHandle<'_, State>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        _event: &smithay::input::touch::DownEvent,
    ) {
    }

    fn up(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        event: &smithay::input::touch::UpEvent,
    ) {
        if event.slot != self.start_data.slot {
            return;
        }
        handle.unset_grab(self, data);
        finish_resize(&mut data.candle, &self.window, self.data, self.last_size, event.serial);
    }

    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &smithay::input::touch::MotionEvent,
    ) {
        if event.slot != self.start_data.slot {
            return;
        }
        if !self.window.alive() {
            handle.unset_grab(self, data);
            return;
        }
        let delta = event.location - self.start_data.location;
        self.last_size = resize_to(&mut data.candle, &self.window, &self.data, delta);
    }

    fn frame(&mut self, _data: &mut State, _handle: &mut TouchInnerHandle<'_, State>) {}

    fn cancel(&mut self, data: &mut State, handle: &mut TouchInnerHandle<'_, State>) {
        handle.cancel(data);
        handle.unset_grab(self, data);
        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
        finish_resize(&mut data.candle, &self.window, self.data, self.last_size, serial);
    }

    fn shape(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        event: &smithay::input::touch::ShapeEvent,
    ) {
        handle.shape(data, event)
    }

    fn orientation(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        event: &smithay::input::touch::OrientationEvent,
    ) {
        handle.orientation(data, event)
    }

    fn start_data(&self) -> &TouchGrabStartData<State> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut State) {}
}
