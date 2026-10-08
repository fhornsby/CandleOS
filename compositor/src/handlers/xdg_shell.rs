//! xdg-shell and the protocols that extend xdg toplevels.

use std::time::Duration;

use smithay::{
    desktop::{
        PopupKeyboardGrab, PopupKind, PopupPointerGrab, PopupUngrabStrategy, find_popup_root_surface,
        get_popup_toplevel_coords, layer_map_for_output,
    },
    input::{Seat, pointer::Focus},
    output::Output,
    reexports::{
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
            shell::server::{xdg_toplevel, xdg_toplevel::XdgToplevel},
        },
        wayland_server::{
            Resource,
            protocol::{wl_output::WlOutput, wl_seat::WlSeat, wl_surface::WlSurface},
        },
    },
    utils::{Logical, Rectangle, Serial},
    wayland::{
        compositor::with_states,
        seat::WaylandFocus,
        shell::xdg::{
            Configure, PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
            XdgToplevelSurfaceData,
            decoration::XdgDecorationHandler,
            dialog::{ToplevelDialogHint, XdgDialogHandler},
        },
        xdg_activation::{
            XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
        },
        xdg_foreign::{XdgForeignHandler, XdgForeignState},
        xdg_system_bell::XdgSystemBellHandler,
        xdg_toplevel_icon::XdgToplevelIconHandler,
        xdg_toplevel_tag::XdgToplevelTagHandler,
    },
};
use tracing::{debug, trace, warn};

use crate::{
    shell::{self, focus::KeyboardFocusTarget, grabs},
    state::{Lindos, State},
};

/// How long an activation token stays usable.
const ACTIVATION_TOKEN_LIFETIME: Duration = Duration::from_secs(10);

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.lindos.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        shell::new_toplevel(&mut self.lindos, surface);
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        unconstrain_popup(&self.lindos, &surface);
        if let Err(err) = self.lindos.popups.track_popup(PopupKind::from(surface)) {
            warn!("Failed to track popup: {err}");
        }
    }

    fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32) {
        surface.with_pending_state(|state| {
            state.geometry = positioner.get_geometry();
            state.positioner = positioner;
        });
        unconstrain_popup(&self.lindos, &surface);
        surface.send_repositioned(token);
    }

    fn move_request(&mut self, surface: ToplevelSurface, seat: WlSeat, serial: Serial) {
        let Some(seat) = Seat::<State>::from_resource(&seat) else {
            return;
        };
        let Some(window) = self.lindos.mapped_window_for_surface(surface.wl_surface()) else {
            return;
        };
        grabs::start_move(self, &seat, &window, serial);
    }

    fn show_window_menu(
        &mut self,
        surface: ToplevelSurface,
        _seat: WlSeat,
        _serial: Serial,
        location: smithay::utils::Point<i32, Logical>,
    ) {
        let Some(window) = self.lindos.mapped_window_for_surface(surface.wl_surface()) else {
            return;
        };
        let Some(origin) = self.lindos.space.element_location(&window) else {
            return;
        };
        crate::shell::window_menu::open(self, &window, (origin + location).to_f64());
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        seat: WlSeat,
        serial: Serial,
        edges: xdg_toplevel::ResizeEdge,
    ) {
        let Some(seat) = Seat::<State>::from_resource(&seat) else {
            return;
        };
        let Some(window) = self.lindos.mapped_window_for_surface(surface.wl_surface()) else {
            return;
        };
        grabs::start_resize(self, &seat, &window, edges.into(), serial);
    }

    fn grab(&mut self, surface: PopupSurface, seat: WlSeat, serial: Serial) {
        let Some(seat) = Seat::<State>::from_resource(&seat) else {
            return;
        };
        let kind = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        let lindos = &self.lindos;
        let root_target =
            lindos.mapped_window_for_surface(&root).map(KeyboardFocusTarget::Window).or_else(|| {
                lindos.layer_for_surface(&root).map(|(_, layer)| KeyboardFocusTarget::LayerSurface(layer))
            });
        let Some(root_target) = root_target else {
            // Popups of unmapped or unknown parents must be dismissed.
            let _ = smithay::desktop::PopupManager::dismiss_popup(&root, &kind);
            return;
        };

        let Ok(mut grab) = self.lindos.popups.grab_popup(root_target, kind, &seat, serial) else {
            return;
        };

        if let Some(keyboard) = seat.get_keyboard() {
            if keyboard.is_grabbed()
                && !(keyboard.has_grab(serial) || keyboard.has_grab(grab.previous_serial().unwrap_or(serial)))
            {
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            keyboard.set_focus(self, grab.current_grab(), serial);
            keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        }
        if let Some(pointer) = seat.get_pointer() {
            if pointer.is_grabbed()
                && !(pointer.has_grab(serial)
                    || pointer.has_grab(grab.previous_serial().unwrap_or_else(|| grab.serial())))
            {
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        }
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        let pending = pending_configure_count(&surface);
        match self.lindos.mapped_window_for_surface(surface.wl_surface()) {
            Some(window) => shell::set_maximized(&mut self.lindos, &window, true),
            None => {
                // Not mapped yet: remember it, it is applied when mapping.
                surface.with_pending_state(|state| state.states.set(xdg_toplevel::State::Maximized));
            }
        }
        // The protocol requires a configure in response, even if unchanged.
        answer_with_configure(&surface, pending);
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        let pending = pending_configure_count(&surface);
        match self.lindos.mapped_window_for_surface(surface.wl_surface()) {
            Some(window) => shell::set_maximized(&mut self.lindos, &window, false),
            None => {
                surface.with_pending_state(|state| {
                    state.states.unset(xdg_toplevel::State::Maximized);
                    state.size = None;
                });
            }
        }
        answer_with_configure(&surface, pending);
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, output: Option<WlOutput>) {
        let pending = pending_configure_count(&surface);
        let output = output.as_ref().and_then(Output::from_resource);
        match self.lindos.mapped_window_for_surface(surface.wl_surface()) {
            Some(window) => shell::set_fullscreen(&mut self.lindos, &window, true, output),
            None => {
                surface.with_pending_state(|state| {
                    state.states.set(xdg_toplevel::State::Fullscreen);
                    state.fullscreen_output = output.and_then(|o| {
                        let client = surface.wl_surface().client()?;
                        o.client_outputs(&client).next()
                    });
                });
            }
        }
        answer_with_configure(&surface, pending);
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        let pending = pending_configure_count(&surface);
        match self.lindos.mapped_window_for_surface(surface.wl_surface()) {
            Some(window) => shell::set_fullscreen(&mut self.lindos, &window, false, None),
            None => {
                surface.with_pending_state(|state| {
                    state.states.unset(xdg_toplevel::State::Fullscreen);
                    state.fullscreen_output = None;
                    state.size = None;
                });
            }
        }
        answer_with_configure(&surface, pending);
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        if let Some(window) = self.lindos.mapped_window_for_surface(surface.wl_surface()) {
            shell::minimize(&mut self.lindos, &window);
        }
    }

    fn ack_configure(&mut self, surface: WlSurface, configure: Configure) {
        if let Configure::Toplevel(configure) = configure
            && let Some(window) = self.lindos.window_for_surface(&surface)
        {
            grabs::handle_resize_ack(&window, configure.serial);
        }
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        if let Some(window) = self.lindos.window_for_surface(surface.wl_surface()) {
            debug!("Toplevel destroyed");
            shell::remove_window(&mut self.lindos, &window);
        }
    }

    fn popup_destroyed(&mut self, _surface: PopupSurface) {
        self.lindos.queue_redraw_all();
    }

    fn app_id_changed(&mut self, _surface: ToplevelSurface) {
        self.lindos.foreign_toplevel_refresh();
    }

    fn title_changed(&mut self, _surface: ToplevelSurface) {
        self.lindos.foreign_toplevel_refresh();
    }

    fn parent_changed(&mut self, surface: ToplevelSurface) {
        // Re-establish the "children above parents" invariant.
        if let Some(parent) = surface.parent().and_then(|p| self.lindos.mapped_window_for_surface(&p))
            && self.lindos.focused_window.as_ref() == Some(&parent)
        {
            self.lindos.focus_window(&parent);
        }
    }
}

fn pending_configure_count(surface: &ToplevelSurface) -> usize {
    with_states(surface.wl_surface(), |states| {
        states
            .data_map
            .get::<XdgToplevelSurfaceData>()
            .map(|data| data.lock().unwrap().pending_configures().len())
            .unwrap_or(0)
    })
}

/// xdg-shell requires every state request to be answered with a configure,
/// even when the compositor ignores it or nothing changed. Send one only if
/// handling the request did not already.
fn answer_with_configure(surface: &ToplevelSurface, pending_before: usize) {
    if surface.is_initial_configure_sent() && pending_configure_count(surface) == pending_before {
        surface.send_configure();
    }
}

/// Make a popup fit on screen using its positioner's constraint adjustments.
pub fn unconstrain_popup(lindos: &Lindos, popup: &PopupSurface) {
    let kind = PopupKind::Xdg(popup.clone());
    let Ok(root) = find_popup_root_surface(&kind) else {
        return;
    };

    // Location of the root surface's window geometry and the area the popup
    // should stay within, both in global coordinates.
    let (root_loc, area): (_, Rectangle<i32, Logical>) =
        if let Some(window) = lindos.mapped_window_for_surface(&root) {
            let Some(geo) = lindos.space.element_geometry(&window) else {
                return;
            };
            let outputs = lindos.space.outputs_for_element(&window);
            let area = outputs
                .iter()
                .filter_map(|o| lindos.space.output_geometry(o))
                .reduce(|a, b| a.merge(b))
                .or_else(|| lindos.active_output().and_then(|o| lindos.space.output_geometry(&o)));
            let Some(area) = area else {
                return;
            };
            (geo.loc, area)
        } else if let Some((output, layer)) = lindos.layer_for_surface(&root) {
            let Some(output_geo) = lindos.space.output_geometry(&output) else {
                return;
            };
            let map = layer_map_for_output(&output);
            let Some(layer_geo) = map.layer_geometry(&layer) else {
                return;
            };
            (output_geo.loc + layer_geo.loc, output_geo)
        } else {
            return;
        };

    let mut target = area;
    target.loc -= get_popup_toplevel_coords(&kind);
    target.loc -= root_loc;
    popup.with_pending_state(|state| {
        state.geometry = state.positioner.get_unconstrained_geometry(target);
    });
}

impl XdgDecorationHandler for State {
    // Clients get the mode they ask for: server-side decorations are drawn by
    // `shell::decorations`. Clients that state no preference get the
    // configured default.
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        let mode = default_decoration_mode(&self.lindos);
        toplevel.with_pending_state(|state| state.decoration_mode = Some(mode));
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, mode: DecorationMode) {
        trace!(?mode, "Client requested decoration mode");
        toplevel.with_pending_state(|state| state.decoration_mode = Some(mode));
        if toplevel.is_initial_configure_sent() {
            // Must be answered with a configure even if nothing changed.
            toplevel.send_configure();
        }
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        let mode = default_decoration_mode(&self.lindos);
        toplevel.with_pending_state(|state| state.decoration_mode = Some(mode));
        if toplevel.is_initial_configure_sent() {
            toplevel.send_configure();
        }
    }
}

fn default_decoration_mode(lindos: &Lindos) -> DecorationMode {
    match lindos.config.decorations.default {
        crate::config::DecorationModeConfig::Server => DecorationMode::ServerSide,
        crate::config::DecorationModeConfig::Client => DecorationMode::ClientSide,
    }
}

impl XdgDialogHandler for State {
    fn dialog_hint_changed(&mut self, toplevel: ToplevelSurface, hint: ToplevelDialogHint) {
        if hint != ToplevelDialogHint::Modal {
            return;
        }
        // A dialog just became modal: if its parent is focused, the dialog
        // takes over.
        if let Some(parent) = toplevel.parent().and_then(|p| self.lindos.mapped_window_for_surface(&p))
            && self.lindos.focused_window.as_ref() == Some(&parent)
        {
            self.lindos.focus_window(&parent);
        }
    }
}

/// Stored in an activation token: whether it may actually activate.
struct TokenValidity(bool);

impl XdgActivationHandler for State {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.lindos.xdg_activation_state
    }

    fn token_created(&mut self, _token: XdgActivationToken, data: XdgActivationTokenData) -> bool {
        // A token is only allowed to steal focus if it was created in
        // response to recent user input on a surface of the requesting
        // client that has keyboard or pointer focus. Other tokens are kept
        // (clients may still pass them on) but cannot activate.
        let lindos = &self.lindos;
        let valid = data.serial.as_ref().is_some_and(|(serial, seat)| {
            if Seat::<State>::from_resource(seat).as_ref() != Some(&lindos.seat) {
                return false;
            }
            let Some(client) = data.client_id.as_ref() else {
                return false;
            };
            let owns = |surface: Option<std::borrow::Cow<'_, WlSurface>>| {
                surface.is_some_and(|s| s.client().is_some_and(|c| c.id() == *client))
            };
            let keyboard_ok = lindos.keyboard.current_focus().is_some_and(|focus| owns(focus.wl_surface()))
                && lindos.keyboard.last_enter().is_some_and(|enter| serial.is_no_older_than(&enter));
            let pointer_ok = lindos.pointer.current_focus().is_some_and(|focus| owns(focus.wl_surface()))
                && lindos.pointer.last_enter().is_some_and(|enter| serial.is_no_older_than(&enter));
            keyboard_ok || pointer_ok
        });
        data.user_data.insert_if_missing(|| TokenValidity(valid));
        debug!(valid, app_id = ?data.app_id, "Activation token created");
        true
    }

    fn request_activation(
        &mut self,
        token: XdgActivationToken,
        token_data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        let valid = token_data.user_data.get::<TokenValidity>().is_some_and(|v| v.0)
            && token_data.timestamp.elapsed() < ACTIVATION_TOKEN_LIFETIME;
        let Some(window) = self.lindos.window_for_surface(&surface) else {
            return;
        };
        if valid {
            debug!("Activating window via xdg-activation");
            shell::activate_window(&mut self.lindos, &window);
        } else {
            debug!("Ignoring activation request with an invalid or stale token");
        }
        self.lindos.xdg_activation_state.remove_token(&token);
    }
}

impl XdgForeignHandler for State {
    fn xdg_foreign_state(&mut self) -> &mut XdgForeignState {
        &mut self.lindos.xdg_foreign_state
    }
}

impl XdgToplevelIconHandler for State {}

impl XdgToplevelTagHandler for State {
    fn set_tag(&mut self, _toplevel: XdgToplevel, tag: String) {
        trace!(tag, "Toplevel tag set");
    }
}

impl XdgSystemBellHandler for State {
    fn ring(&mut self, _surface: Option<WlSurface>) {
        // The bell is a shell concern (sound theme, visual flash); the
        // Lindos shell will subscribe to it through its IPC once available.
        trace!("System bell");
    }
}
