//! Focus targets for the seat.
//!
//! Keyboard focus is assigned to whole windows/layer surfaces (never to a
//! subsurface), pointer and touch focus to the exact surface under the
//! cursor. X11 windows are routed through the X11 window manager so that
//! focus and input follow ICCCM semantics.

use std::{borrow::Cow, sync::Arc};

use smithay::{
    backend::input::{InputTime, KeyState},
    desktop::{LayerSurface, PopupKind, Window, WindowSurface},
    input::{
        Seat,
        dnd::{DndFocus, OfferData, Source},
        keyboard::{KeyboardTarget, KeysymHandle, ModifiersState},
        pointer::{
            AxisFrame, ButtonEvent, GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
            GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent,
            GestureSwipeUpdateEvent, MotionEvent, PointerTarget, RelativeMotionEvent,
        },
        tablet::tool::TabletToolTarget,
        touch::{FrameMarker, TouchTarget},
    },
    reexports::wayland_server::{DisplayHandle, backend::ObjectId, protocol::wl_surface::WlSurface},
    utils::{IsAlive, Logical, Point, Serial},
    wayland::{seat::WaylandFocus, selection::data_device::WlOfferData},
    xwayland::{X11Surface, xwm::XwmOfferData},
};

use super::decorations::DecorationTarget;
use crate::state::State;

#[derive(Debug, Clone, PartialEq)]
pub enum KeyboardFocusTarget {
    Window(Window),
    LayerSurface(LayerSurface),
    Popup(PopupKind),
    LockSurface(WlSurface),
}

impl IsAlive for KeyboardFocusTarget {
    fn alive(&self) -> bool {
        match self {
            Self::Window(w) => w.alive(),
            Self::LayerSurface(l) => l.alive(),
            Self::Popup(p) => p.alive(),
            Self::LockSurface(s) => s.alive(),
        }
    }
}

impl KeyboardFocusTarget {
    fn inner(&self) -> &dyn KeyboardTarget<State> {
        match self {
            Self::Window(w) => match w.underlying_surface() {
                WindowSurface::Wayland(toplevel) => toplevel.wl_surface(),
                WindowSurface::X11(x11) => x11,
            },
            Self::LayerSurface(l) => l.wl_surface(),
            Self::Popup(p) => p.wl_surface(),
            Self::LockSurface(s) => s,
        }
    }
}

impl KeyboardTarget<State> for KeyboardFocusTarget {
    fn enter(&self, seat: &Seat<State>, data: &mut State, keys: Vec<KeysymHandle<'_>>, serial: Serial) {
        self.inner().enter(seat, data, keys, serial)
    }

    fn leave(&self, seat: &Seat<State>, data: &mut State, serial: Serial) {
        self.inner().leave(seat, data, serial)
    }

    fn key(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        key: KeysymHandle<'_>,
        state: KeyState,
        serial: Serial,
        time: InputTime,
    ) {
        self.inner().key(seat, data, key, state, serial, time)
    }

    fn modifiers(&self, seat: &Seat<State>, data: &mut State, modifiers: ModifiersState, serial: Serial) {
        self.inner().modifiers(seat, data, modifiers, serial)
    }
}

impl WaylandFocus for KeyboardFocusTarget {
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        match self {
            Self::Window(w) => w.wl_surface(),
            Self::LayerSurface(l) => Some(Cow::Borrowed(l.wl_surface())),
            Self::Popup(p) => Some(Cow::Borrowed(p.wl_surface())),
            Self::LockSurface(s) => Some(Cow::Borrowed(s)),
        }
    }
}

impl From<Window> for KeyboardFocusTarget {
    fn from(w: Window) -> Self {
        Self::Window(w)
    }
}

impl From<LayerSurface> for KeyboardFocusTarget {
    fn from(l: LayerSurface) -> Self {
        Self::LayerSurface(l)
    }
}

impl From<PopupKind> for KeyboardFocusTarget {
    fn from(p: PopupKind) -> Self {
        Self::Popup(p)
    }
}

#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum PointerFocusTarget {
    WlSurface(WlSurface),
    X11Surface(X11Surface),
    /// Server-side decorations of a window (title bar, resize border).
    Decoration(DecorationTarget),
}

impl IsAlive for PointerFocusTarget {
    fn alive(&self) -> bool {
        match self {
            Self::WlSurface(s) => s.alive(),
            Self::X11Surface(s) => s.alive(),
            Self::Decoration(d) => d.0.alive(),
        }
    }
}

impl From<WlSurface> for PointerFocusTarget {
    fn from(s: WlSurface) -> Self {
        Self::WlSurface(s)
    }
}

impl From<X11Surface> for PointerFocusTarget {
    fn from(s: X11Surface) -> Self {
        Self::X11Surface(s)
    }
}

impl From<KeyboardFocusTarget> for PointerFocusTarget {
    fn from(target: KeyboardFocusTarget) -> Self {
        match target {
            KeyboardFocusTarget::Window(w) => match w.underlying_surface() {
                WindowSurface::Wayland(t) => Self::WlSurface(t.wl_surface().clone()),
                WindowSurface::X11(x) => Self::X11Surface(x.clone()),
            },
            KeyboardFocusTarget::LayerSurface(l) => Self::WlSurface(l.wl_surface().clone()),
            KeyboardFocusTarget::Popup(p) => Self::WlSurface(p.wl_surface().clone()),
            KeyboardFocusTarget::LockSurface(s) => Self::WlSurface(s),
        }
    }
}

impl WaylandFocus for PointerFocusTarget {
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        match self {
            Self::WlSurface(s) => Some(Cow::Borrowed(s)),
            Self::X11Surface(s) => s.wl_surface().map(Cow::Owned),
            Self::Decoration(_) => None,
        }
    }

    fn same_client_as(&self, object_id: &ObjectId) -> bool {
        match self {
            Self::WlSurface(s) => s.same_client_as(object_id),
            Self::X11Surface(s) => s.same_client_as(object_id),
            Self::Decoration(_) => false,
        }
    }
}

impl PointerFocusTarget {
    fn pointer(&self) -> &dyn PointerTarget<State> {
        match self {
            Self::WlSurface(s) => s,
            Self::X11Surface(s) => s,
            Self::Decoration(d) => d,
        }
    }

    fn touch(&self) -> &dyn TouchTarget<State> {
        match self {
            Self::WlSurface(s) => s,
            Self::X11Surface(s) => s,
            Self::Decoration(_) => &NoTarget,
        }
    }

    fn tablet(&self) -> &dyn TabletToolTarget<State> {
        match self {
            Self::WlSurface(s) => s,
            Self::X11Surface(s) => s,
            Self::Decoration(_) => &NoTarget,
        }
    }
}

impl PointerTarget<State> for PointerFocusTarget {
    fn enter(&self, seat: &Seat<State>, data: &mut State, event: &MotionEvent) {
        self.pointer().enter(seat, data, event)
    }
    fn motion(&self, seat: &Seat<State>, data: &mut State, event: &MotionEvent) {
        self.pointer().motion(seat, data, event)
    }
    fn relative_motion(&self, seat: &Seat<State>, data: &mut State, event: &RelativeMotionEvent) {
        self.pointer().relative_motion(seat, data, event)
    }
    fn button(&self, seat: &Seat<State>, data: &mut State, event: &ButtonEvent) {
        self.pointer().button(seat, data, event)
    }
    fn axis(&self, seat: &Seat<State>, data: &mut State, frame: AxisFrame) {
        self.pointer().axis(seat, data, frame)
    }
    fn frame(&self, seat: &Seat<State>, data: &mut State) {
        self.pointer().frame(seat, data)
    }
    fn leave(&self, seat: &Seat<State>, data: &mut State, serial: Serial, time: InputTime) {
        self.pointer().leave(seat, data, serial, time)
    }
    fn gesture_swipe_begin(&self, seat: &Seat<State>, data: &mut State, event: &GestureSwipeBeginEvent) {
        self.pointer().gesture_swipe_begin(seat, data, event)
    }
    fn gesture_swipe_update(&self, seat: &Seat<State>, data: &mut State, event: &GestureSwipeUpdateEvent) {
        self.pointer().gesture_swipe_update(seat, data, event)
    }
    fn gesture_swipe_end(&self, seat: &Seat<State>, data: &mut State, event: &GestureSwipeEndEvent) {
        self.pointer().gesture_swipe_end(seat, data, event)
    }
    fn gesture_pinch_begin(&self, seat: &Seat<State>, data: &mut State, event: &GesturePinchBeginEvent) {
        self.pointer().gesture_pinch_begin(seat, data, event)
    }
    fn gesture_pinch_update(&self, seat: &Seat<State>, data: &mut State, event: &GesturePinchUpdateEvent) {
        self.pointer().gesture_pinch_update(seat, data, event)
    }
    fn gesture_pinch_end(&self, seat: &Seat<State>, data: &mut State, event: &GesturePinchEndEvent) {
        self.pointer().gesture_pinch_end(seat, data, event)
    }
    fn gesture_hold_begin(&self, seat: &Seat<State>, data: &mut State, event: &GestureHoldBeginEvent) {
        self.pointer().gesture_hold_begin(seat, data, event)
    }
    fn gesture_hold_end(&self, seat: &Seat<State>, data: &mut State, event: &GestureHoldEndEvent) {
        self.pointer().gesture_hold_end(seat, data, event)
    }
}

impl TouchTarget<State> for PointerFocusTarget {
    fn down(&self, seat: &Seat<State>, data: &mut State, event: &smithay::input::touch::DownEvent) {
        self.touch().down(seat, data, event)
    }
    fn up(&self, seat: &Seat<State>, data: &mut State, event: &smithay::input::touch::UpEvent) {
        self.touch().up(seat, data, event)
    }
    fn motion(&self, seat: &Seat<State>, data: &mut State, event: &smithay::input::touch::MotionEvent) {
        self.touch().motion(seat, data, event)
    }
    fn frame(&self, seat: &Seat<State>, data: &mut State, marker: FrameMarker) {
        self.touch().frame(seat, data, marker)
    }
    fn cancel(&self, seat: &Seat<State>, data: &mut State, marker: FrameMarker) {
        self.touch().cancel(seat, data, marker)
    }
    fn shape(&self, seat: &Seat<State>, data: &mut State, event: &smithay::input::touch::ShapeEvent) {
        self.touch().shape(seat, data, event)
    }
    fn orientation(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        event: &smithay::input::touch::OrientationEvent,
    ) {
        self.touch().orientation(seat, data, event)
    }
    fn last_frame(&self, seat: &Seat<State>, data: &mut State) -> Option<FrameMarker> {
        self.touch().last_frame(seat, data)
    }
}

impl TabletToolTarget<State> for PointerFocusTarget {
    fn proximity_in(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        tool: &smithay::backend::input::TabletToolDescriptor,
        tablet: &smithay::input::tablet::Tablet,
        serial: Serial,
    ) {
        self.tablet().proximity_in(seat, data, tool, tablet, serial)
    }
    fn proximity_out(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        tool: &smithay::backend::input::TabletToolDescriptor,
    ) {
        self.tablet().proximity_out(seat, data, tool)
    }
    fn down(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        tool: &smithay::backend::input::TabletToolDescriptor,
        event: &smithay::input::tablet::tool::DownEvent,
    ) {
        self.tablet().down(seat, data, tool, event)
    }
    fn up(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        tool: &smithay::backend::input::TabletToolDescriptor,
        event: &smithay::input::tablet::tool::UpEvent,
    ) {
        self.tablet().up(seat, data, tool, event)
    }
    fn motion(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        tool: &smithay::backend::input::TabletToolDescriptor,
        event: &smithay::input::tablet::tool::MotionEvent,
    ) {
        self.tablet().motion(seat, data, tool, event)
    }
    fn button(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        tool: &smithay::backend::input::TabletToolDescriptor,
        event: &smithay::input::tablet::tool::ButtonEvent,
    ) {
        self.tablet().button(seat, data, tool, event)
    }
    fn axis(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        tool: &smithay::backend::input::TabletToolDescriptor,
        frame: smithay::input::tablet::tool::AxisFrame,
    ) {
        self.tablet().axis(seat, data, tool, frame)
    }
    fn frame(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        tool: &smithay::backend::input::TabletToolDescriptor,
        time: InputTime,
    ) {
        self.tablet().frame(seat, data, tool, time)
    }
}

/// Touch and tablet input on decorations is ignored for now (title bar
/// dragging is pointer-only).
#[derive(Debug)]
struct NoTarget;

impl IsAlive for NoTarget {
    fn alive(&self) -> bool {
        true
    }
}

impl TouchTarget<State> for NoTarget {
    fn down(&self, _: &Seat<State>, _: &mut State, _: &smithay::input::touch::DownEvent) {}
    fn up(&self, _: &Seat<State>, _: &mut State, _: &smithay::input::touch::UpEvent) {}
    fn motion(&self, _: &Seat<State>, _: &mut State, _: &smithay::input::touch::MotionEvent) {}
    fn frame(&self, _: &Seat<State>, _: &mut State, _: FrameMarker) {}
    fn cancel(&self, _: &Seat<State>, _: &mut State, _: FrameMarker) {}
    fn shape(&self, _: &Seat<State>, _: &mut State, _: &smithay::input::touch::ShapeEvent) {}
    fn orientation(&self, _: &Seat<State>, _: &mut State, _: &smithay::input::touch::OrientationEvent) {}
    fn last_frame(&self, _: &Seat<State>, _: &mut State) -> Option<FrameMarker> {
        None
    }
}

impl TabletToolTarget<State> for NoTarget {
    fn proximity_in(
        &self,
        _: &Seat<State>,
        _: &mut State,
        _: &smithay::backend::input::TabletToolDescriptor,
        _: &smithay::input::tablet::Tablet,
        _: Serial,
    ) {
    }
    fn proximity_out(
        &self,
        _: &Seat<State>,
        _: &mut State,
        _: &smithay::backend::input::TabletToolDescriptor,
    ) {
    }
    fn down(
        &self,
        _: &Seat<State>,
        _: &mut State,
        _: &smithay::backend::input::TabletToolDescriptor,
        _: &smithay::input::tablet::tool::DownEvent,
    ) {
    }
    fn up(
        &self,
        _: &Seat<State>,
        _: &mut State,
        _: &smithay::backend::input::TabletToolDescriptor,
        _: &smithay::input::tablet::tool::UpEvent,
    ) {
    }
    fn motion(
        &self,
        _: &Seat<State>,
        _: &mut State,
        _: &smithay::backend::input::TabletToolDescriptor,
        _: &smithay::input::tablet::tool::MotionEvent,
    ) {
    }
    fn button(
        &self,
        _: &Seat<State>,
        _: &mut State,
        _: &smithay::backend::input::TabletToolDescriptor,
        _: &smithay::input::tablet::tool::ButtonEvent,
    ) {
    }
    fn axis(
        &self,
        _: &Seat<State>,
        _: &mut State,
        _: &smithay::backend::input::TabletToolDescriptor,
        _: smithay::input::tablet::tool::AxisFrame,
    ) {
    }
    fn frame(
        &self,
        _: &Seat<State>,
        _: &mut State,
        _: &smithay::backend::input::TabletToolDescriptor,
        _: InputTime,
    ) {
    }
}

/// Drag-and-drop offer data for either a Wayland or an X11 drop target, so
/// that DnD works in every direction between Wayland and Xwayland clients.
pub enum LindosOfferData<S: Source> {
    Wayland(WlOfferData<S>),
    X11(XwmOfferData<S>),
}

impl<S: Source> OfferData for LindosOfferData<S> {
    fn disable(&self) {
        match self {
            Self::Wayland(data) => data.disable(),
            Self::X11(data) => data.disable(),
        }
    }

    fn drop(&self) {
        match self {
            Self::Wayland(data) => data.drop(),
            Self::X11(data) => data.drop(),
        }
    }

    fn validated(&self) -> bool {
        match self {
            Self::Wayland(data) => data.validated(),
            Self::X11(data) => data.validated(),
        }
    }
}

impl DndFocus<State> for PointerFocusTarget {
    type OfferData<S>
        = LindosOfferData<S>
    where
        S: Source;

    fn enter<S: Source>(
        &self,
        data: &mut State,
        dh: &DisplayHandle,
        source: Arc<S>,
        seat: &Seat<State>,
        location: Point<f64, Logical>,
        serial: &Serial,
    ) -> Option<LindosOfferData<S>> {
        match self {
            Self::WlSurface(surface) => DndFocus::enter(surface, data, dh, source, seat, location, serial)
                .map(LindosOfferData::Wayland),
            Self::X11Surface(surface) => {
                DndFocus::enter(surface, data, dh, source, seat, location, serial).map(LindosOfferData::X11)
            }
            // Nothing can be dropped on a title bar.
            Self::Decoration(_) => None,
        }
    }

    fn motion<S: Source>(
        &self,
        data: &mut State,
        offer: Option<&mut LindosOfferData<S>>,
        seat: &Seat<State>,
        location: Point<f64, Logical>,
        time: InputTime,
    ) {
        match (self, offer) {
            (Self::WlSurface(surface), Some(LindosOfferData::Wayland(offer))) => {
                DndFocus::motion(surface, data, Some(offer), seat, location, time)
            }
            (Self::WlSurface(surface), None) => {
                DndFocus::<State>::motion::<S>(surface, data, None, seat, location, time)
            }
            (Self::X11Surface(surface), Some(LindosOfferData::X11(offer))) => {
                DndFocus::motion(surface, data, Some(offer), seat, location, time)
            }
            (Self::X11Surface(surface), None) => {
                DndFocus::<State>::motion::<S>(surface, data, None, seat, location, time)
            }
            _ => {}
        }
    }

    fn leave<S: Source>(&self, data: &mut State, offer: Option<&mut LindosOfferData<S>>, seat: &Seat<State>) {
        match (self, offer) {
            (Self::WlSurface(surface), Some(LindosOfferData::Wayland(offer))) => {
                DndFocus::leave(surface, data, Some(offer), seat)
            }
            (Self::WlSurface(surface), None) => DndFocus::<State>::leave::<S>(surface, data, None, seat),
            (Self::X11Surface(surface), Some(LindosOfferData::X11(offer))) => {
                DndFocus::leave(surface, data, Some(offer), seat)
            }
            (Self::X11Surface(surface), None) => DndFocus::<State>::leave::<S>(surface, data, None, seat),
            _ => {}
        }
    }

    fn drop<S: Source>(&self, data: &mut State, offer: Option<&mut LindosOfferData<S>>, seat: &Seat<State>) {
        match (self, offer) {
            (Self::WlSurface(surface), Some(LindosOfferData::Wayland(offer))) => {
                DndFocus::drop(surface, data, Some(offer), seat)
            }
            (Self::WlSurface(surface), None) => DndFocus::<State>::drop::<S>(surface, data, None, seat),
            (Self::X11Surface(surface), Some(LindosOfferData::X11(offer))) => {
                DndFocus::drop(surface, data, Some(offer), seat)
            }
            (Self::X11Surface(surface), None) => DndFocus::<State>::drop::<S>(surface, data, None, seat),
            _ => {}
        }
    }
}
