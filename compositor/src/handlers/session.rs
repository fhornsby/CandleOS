//! Session-level protocols: screen locking, idle management, sandboxing,
//! toplevel listing and the Xwayland helper protocols.

use std::sync::Arc;

use smithay::{
    output::Output,
    reexports::wayland_server::{
        Resource,
        protocol::{wl_output::WlOutput, wl_surface::WlSurface},
    },
    wayland::{
        foreign_toplevel_list::{ForeignToplevelListHandler, ForeignToplevelListState},
        idle_inhibit::IdleInhibitHandler,
        idle_notify::{IdleNotifierHandler, IdleNotifierState},
        security_context::{SecurityContext, SecurityContextHandler, SecurityContextListenerSource},
        session_lock::{LockSurface, SessionLockHandler, SessionLockManagerState, SessionLocker},
        xwayland_keyboard_grab::XWaylandKeyboardGrabHandler,
        xwayland_shell::{XWaylandShellHandler, XWaylandShellState},
    },
    xwayland::{X11Surface, xwm::XwmId},
};
use tracing::{info, warn};

use crate::{
    shell::focus::KeyboardFocusTarget,
    state::{ClientState, LockState, State},
};

impl SessionLockHandler for State {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.candle.session_lock_state
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        let candle = &mut self.candle;
        match &candle.lock_state {
            LockState::Unlocked => {}
            // A previous lock client died while locked: a new locker may
            // take over (this is how lock screens recover from crashes).
            LockState::Locked(lock) if !lock.is_alive() => {}
            _ => {
                info!("Rejecting lock request: the session is already being locked");
                // Dropping the locker sends `finished`.
                return;
            }
        }
        info!("Locking session");
        let was_locked = candle.lock_state.is_locked();
        candle.lock_state = LockState::Locking(confirmation);
        for state in candle.output_state.values_mut() {
            if !was_locked {
                state.lock_render_state = Default::default();
            }
            state.lock_surface = None;
        }
        if candle.output_state.is_empty() {
            // Nothing to blank: confirm immediately.
            candle.maybe_confirm_lock();
        }
        // Drop any grabs (popups, DnD, move) so no input reaches clients.
        let pointer = candle.pointer.clone();
        let keyboard = candle.keyboard.clone();
        pointer.unset_grab(
            self,
            smithay::utils::SERIAL_COUNTER.next_serial(),
            smithay::backend::input::InputTime::now(),
        );
        keyboard.unset_grab(self);
        self.update_keyboard_focus();
        self.candle.queue_redraw_all();
    }

    fn unlock(&mut self) {
        info!("Unlocking session");
        let candle = &mut self.candle;
        candle.lock_state = LockState::Unlocked;
        for state in candle.output_state.values_mut() {
            state.lock_surface = None;
        }
        // The login screen's job is done: the welcome screen, not an empty
        // desktop, until the session takes over (and shows it too).
        if candle.greeter {
            candle.logged_in = true;
            candle.animations.cover = Some(crate::animation::Cover::welcome());
        }
        candle.queue_redraw_all();
        self.update_keyboard_focus();
    }

    fn new_surface(&mut self, surface: LockSurface, output: WlOutput) {
        let candle = &mut self.candle;
        let Some(output) = Output::from_resource(&output) else {
            return;
        };
        // Only accept surfaces from the client that currently holds the lock.
        let current_lock = match &candle.lock_state {
            LockState::Locking(locker) => Some(locker.ext_session_lock().clone()),
            LockState::Locked(lock) => Some(lock.clone()),
            LockState::Unlocked => None,
        };
        if current_lock.as_ref() != Some(surface.ext_session_lock()) {
            return;
        }
        if let Some(state) = candle.output_state.get_mut(&output) {
            state.lock_surface = Some(surface);
        }
        candle.configure_lock_surface(&output);
        candle.queue_redraw(&output);
    }
}

impl IdleNotifierHandler for State {
    fn idle_notifier_state(&mut self) -> &mut IdleNotifierState<Self> {
        &mut self.candle.idle_notifier_state
    }
}

impl IdleInhibitHandler for State {
    fn inhibit(&mut self, surface: WlSurface) {
        self.candle.idle_inhibitors.insert(surface);
    }

    fn uninhibit(&mut self, surface: WlSurface) {
        self.candle.idle_inhibitors.remove(&surface);
    }
}

impl SecurityContextHandler for State {
    fn context_created(&mut self, source: SecurityContextListenerSource, context: SecurityContext) {
        info!(
            engine = context.sandbox_engine.as_deref().unwrap_or("unknown"),
            app_id = context.app_id.as_deref().unwrap_or("unknown"),
            "New security context"
        );
        let context = Arc::new(context);
        let res = self.candle.loop_handle.insert_source(source, move |stream, _, state| {
            let client_state =
                ClientState { security_context: Some((*context).clone()), ..ClientState::default() };
            if let Err(err) = state.candle.display_handle.insert_client(stream, Arc::new(client_state)) {
                warn!("Failed to accept sandboxed client: {err}");
            }
        });
        if let Err(err) = res {
            warn!("Failed to listen on security context socket: {err}");
        }
    }
}

impl ForeignToplevelListHandler for State {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.candle.foreign_toplevel_list_state
    }
}

impl XWaylandShellHandler for State {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.candle.xwayland_shell_state
    }

    fn surface_associated(&mut self, _xwm: XwmId, _surface: WlSurface, window: X11Surface) {
        // The X11 window now has content; if it was waiting to be mapped,
        // the X11 window manager handles it in map_window_request.
        let _ = window;
        self.candle.queue_redraw_all();
    }
}

impl XWaylandKeyboardGrabHandler for State {
    fn keyboard_focus_for_xsurface(&self, surface: &WlSurface) -> Option<KeyboardFocusTarget> {
        self.candle.mapped_window_for_surface(surface).map(KeyboardFocusTarget::Window)
    }
}
