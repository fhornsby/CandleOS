//! Seat, selections, drag-and-drop, pointer constraints and text input.

use std::{os::fd::OwnedFd, sync::Arc};

use smithay::{
    backend::input::{InputEvent, TabletToolDescriptor},
    desktop::{PopupKind, PopupManager, space::SpaceElement},
    input::{
        Seat, SeatHandler, SeatState,
        dnd::{DnDGrab, DndGrabHandler, DndTarget, GrabType, Source},
        keyboard::LedState,
        pointer::{CursorImageStatus, Focus, MotionEvent, PointerHandle},
        tablet::TabletSeatHandler,
    },
    reexports::wayland_server::{
        Resource,
        protocol::{wl_pointer::WlPointer, wl_surface::WlSurface},
    },
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Serial},
    wayland::{
        input_method::{InputMethodHandler, PopupSurface as ImePopupSurface},
        keyboard_shortcuts_inhibit::{
            KeyboardShortcutsInhibitHandler, KeyboardShortcutsInhibitState, KeyboardShortcutsInhibitor,
        },
        pointer_constraints::{PointerConstraintsHandler, with_pointer_constraint},
        pointer_warp::PointerWarpHandler,
        seat::WaylandFocus,
        selection::{
            SelectionHandler, SelectionSource, SelectionTarget,
            data_device::{DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler, set_data_device_focus},
            ext_data_control::{
                DataControlHandler as ExtDataControlHandler, DataControlState as ExtDataControlState,
            },
            primary_selection::{PrimarySelectionHandler, PrimarySelectionState, set_primary_focus},
            wlr_data_control::{
                DataControlHandler as WlrDataControlHandler, DataControlState as WlrDataControlState,
            },
        },
        text_input::TextInputActivation,
        virtual_keyboard::{VirtualKeyboardBackend, VirtualKeyboardHandler},
        virtual_pointer::{VirtualPointerBackend, VirtualPointerHandler},
    },
};
use tracing::{debug, warn};

use crate::{
    shell::focus::{KeyboardFocusTarget, PointerFocusTarget},
    state::{DndIcon, State},
};

impl SeatHandler for State {
    type KeyboardFocus = KeyboardFocusTarget;
    type PointerFocus = PointerFocusTarget;
    type TouchFocus = PointerFocusTarget;

    fn seat_state(&mut self) -> &mut SeatState<State> {
        &mut self.candle.seat_state
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&KeyboardFocusTarget>) {
        let dh = &self.candle.display_handle;
        let client =
            focused.and_then(WaylandFocus::wl_surface).and_then(|surface| dh.get_client(surface.id()).ok());
        // Clipboard offers follow keyboard focus, as required by wl_data_device.
        set_data_device_focus(dh, seat, client.clone());
        set_primary_focus(dh, seat, client);
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        self.candle.cursor.set_status(image);
        self.candle.queue_redraw_all();
    }

    fn led_state_changed(&mut self, _seat: &Seat<Self>, led_state: LedState) {
        self.backend.update_led_state(led_state);
    }
}

impl TabletSeatHandler for State {
    type ToolFocus = PointerFocusTarget;

    fn tablet_tool_image(&mut self, _tool: &TabletToolDescriptor, image: CursorImageStatus) {
        self.candle.cursor.set_status(image);
        self.candle.queue_redraw_all();
    }
}

/// What backs a selection the compositor owns.
#[derive(Debug, Clone)]
pub enum SelectionData {
    /// An X11 client's selection; Xwayland transfers the data.
    Xwayland,
    /// A PNG image (screenshots).
    Png(Arc<Vec<u8>>),
}

impl SelectionHandler for State {
    type SelectionUserData = SelectionData;

    fn new_selection(&mut self, ty: SelectionTarget, source: Option<SelectionSource>, _seat: Seat<Self>) {
        // Mirror Wayland selections into X11 so Xwayland clients (including
        // Avalonia apps on its default X11 backend) can paste.
        self.candle.xwayland.new_selection(ty, source.map(|s| s.mime_types()));
    }

    fn send_selection(
        &mut self,
        ty: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
        _seat: Seat<Self>,
        user_data: &Self::SelectionUserData,
    ) {
        match user_data {
            SelectionData::Xwayland => self.candle.xwayland.send_selection(ty, mime_type, fd),
            SelectionData::Png(png) => crate::screenshot::send(png.clone(), fd),
        }
    }
}

impl DataDeviceHandler for State {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.candle.data_device_state
    }
}

impl WaylandDndGrabHandler for State {
    fn dnd_requested<S: Source>(
        &mut self,
        source: S,
        icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: Serial,
        type_: GrabType,
    ) {
        self.candle.dnd_icon = icon.map(|surface| DndIcon { surface, offset: Point::default() });
        let dh = self.candle.display_handle.clone();
        match type_ {
            GrabType::Pointer => {
                let Some(pointer) = seat.get_pointer() else {
                    return;
                };
                let Some(start_data) = pointer.grab_start_data() else {
                    return;
                };
                pointer.set_grab(
                    self,
                    DnDGrab::new_pointer(&dh, start_data, source, seat),
                    serial,
                    Focus::Keep,
                );
            }
            GrabType::Touch => {
                let Some(touch) = seat.get_touch() else {
                    return;
                };
                let Some(start_data) = touch.grab_start_data() else {
                    return;
                };
                touch.set_grab(self, DnDGrab::new_touch(&dh, start_data, source, seat), serial);
            }
        }
    }
}

impl DndGrabHandler for State {
    fn dropped(
        &mut self,
        _target: Option<DndTarget<'_, Self>>,
        _validated: bool,
        _seat: Seat<Self>,
        _location: Point<f64, Logical>,
    ) {
        self.candle.dnd_icon = None;
        self.candle.queue_redraw_all();
    }

    fn cancelled(&mut self, _seat: Seat<Self>, _location: Point<f64, Logical>) {
        self.candle.dnd_icon = None;
        self.candle.queue_redraw_all();
    }
}

impl PrimarySelectionHandler for State {
    fn primary_selection_state(&mut self) -> &mut PrimarySelectionState {
        &mut self.candle.primary_selection_state
    }
}

impl WlrDataControlHandler for State {
    fn data_control_state(&mut self) -> &mut WlrDataControlState {
        &mut self.candle.wlr_data_control_state
    }
}

impl ExtDataControlHandler for State {
    fn data_control_state(&mut self) -> &mut ExtDataControlState {
        &mut self.candle.ext_data_control_state
    }
}

impl KeyboardShortcutsInhibitHandler for State {
    fn keyboard_shortcuts_inhibit_state(&mut self) -> &mut KeyboardShortcutsInhibitState {
        &mut self.candle.keyboard_shortcuts_inhibit_state
    }

    fn new_inhibitor(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        // Remote desktop clients and VMs need all keys. The inhibitor only
        // takes effect while its surface has keyboard focus, and VT
        // switching can never be inhibited (see input.rs).
        inhibitor.activate();
    }
}

impl PointerConstraintsHandler for State {
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        // Activate right away if the pointer is already over the surface.
        let focused = pointer.current_focus().and_then(|f| f.wl_surface().map(|s| s.into_owned()));
        if focused.as_ref() == Some(surface) {
            crate::input::maybe_activate_pointer_constraint(self, surface);
        }
    }

    fn cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        pointer: &PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        let active = with_pointer_constraint(surface, pointer, |c| c.is_some_and(|c| c.is_active()));
        if active {
            self.candle.pointer_hint = Some((surface.clone(), location));
        }
    }

    fn remove_constraint(
        &mut self,
        surface: &WlSurface,
        pointer: &PointerHandle<Self>,
        _constraint_remove: smithay::wayland::pointer_constraints::ConstraintRemove,
    ) {
        // When a locked pointer is released, honour the client's position
        // hint so the cursor reappears where the client drew it.
        let Some((hint_surface, hint)) = self.candle.pointer_hint.take() else {
            return;
        };
        if hint_surface != *surface {
            return;
        }
        let Some(origin) = crate::input::surface_global_location(&self.candle, surface) else {
            return;
        };
        let target = origin + hint;
        pointer.set_location(target);
        self.candle.queue_redraw_all();
    }
}

impl PointerWarpHandler for State {
    fn warp_pointer(
        &mut self,
        surface: WlSurface,
        _pointer: WlPointer,
        pos: Point<f64, Logical>,
        serial: Serial,
    ) {
        let pointer = self.candle.pointer.clone();
        // Only the client with pointer focus may warp, and only with the
        // serial of its latest enter.
        let has_focus = pointer
            .current_focus()
            .and_then(|f| f.wl_surface().map(|s| s.into_owned()))
            .is_some_and(|s| s.client() == surface.client());
        if !has_focus || pointer.last_enter() != Some(serial) {
            debug!("Rejecting pointer warp from a client without pointer focus");
            return;
        }
        let Some(origin) = crate::input::surface_global_location(&self.candle, &surface) else {
            return;
        };
        let size =
            smithay::backend::renderer::utils::with_renderer_surface_state(&surface, |s| s.surface_size())
                .flatten();
        if let Some(size) = size
            && !Rectangle::from_size(size).to_f64().contains(pos)
        {
            return;
        }
        let location = origin + pos;
        let under = crate::input::surface_under(&self.candle, location);
        pointer.motion(
            self,
            under,
            &MotionEvent {
                location,
                serial: SERIAL_COUNTER.next_serial(),
                time: smithay::backend::input::InputTime::now(),
            },
        );
        pointer.frame(self);
        self.candle.queue_redraw_all();
    }
}

impl TextInputActivation for State {}

impl InputMethodHandler for State {
    fn new_popup(&mut self, surface: ImePopupSurface) {
        if let Err(err) = self.candle.popups.track_popup(PopupKind::from(surface)) {
            warn!("Failed to track input method popup: {err}");
        }
    }

    fn popup_repositioned(&mut self, _surface: ImePopupSurface) {
        self.candle.queue_redraw_all();
    }

    fn dismiss_popup(&mut self, surface: ImePopupSurface) {
        if let Some(parent) = surface.get_parent().map(|parent| parent.surface.clone()) {
            let _ = PopupManager::dismiss_popup(&parent, &PopupKind::from(surface));
        }
    }

    fn parent_geometry(&self, parent: &WlSurface) -> Rectangle<i32, Logical> {
        self.candle.mapped_window_for_surface(parent).map(|w| SpaceElement::geometry(&w)).unwrap_or_default()
    }
}

impl VirtualKeyboardHandler for State {
    fn process_virtual_keyboard_event(&mut self, event: InputEvent<VirtualKeyboardBackend>) {
        crate::input::process_virtual_keyboard_event(self, event);
    }
}

impl VirtualPointerHandler for State {
    fn process_virtual_pointer_event(&mut self, event: InputEvent<VirtualPointerBackend>) {
        crate::input::process_input_event(self, event);
    }
}
