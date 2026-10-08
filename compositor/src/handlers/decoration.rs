//! `zxdg_decoration_manager_v1`, implemented here rather than with Smithay's
//! `XdgDecorationState`, which ignores `zxdg_toplevel_decoration_v1.destroy`.
//! Destroying the object means "back to client-side decorations at the next
//! commit", and Avalonia relies on it: a window that draws its own chrome
//! (`WindowDecorations="BorderOnly"` or `"None"`) first asks for server-side
//! decorations, then destroys the object. Without this the window kept the
//! Lindos title bar on top of its own.
//!
//! Clients get the mode they ask for; clients that state no preference get
//! the configured default. Server-side decorations are drawn by
//! `shell::decorations`.

use std::sync::Mutex;

use smithay::{
    reexports::{
        wayland_protocols::xdg::decoration::zv1::server::{
            zxdg_decoration_manager_v1::{self, ZxdgDecorationManagerV1},
            zxdg_toplevel_decoration_v1::{self, Mode, ZxdgToplevelDecorationV1},
        },
        wayland_server::{
            Client, DataInit, DisplayHandle, New, Resource, WEnum, backend::ClientId, backend::GlobalId,
        },
    },
    wayland::{
        Dispatch2, GlobalDispatch2,
        compositor::with_states,
        shell::xdg::{ToplevelSurface, XdgShellHandler},
    },
};
use tracing::trace;

use crate::state::{Lindos, State};

pub fn create_global(dh: &DisplayHandle) -> GlobalId {
    dh.create_global::<State, ZxdgDecorationManagerV1, _>(1, ManagerGlobal)
}

pub struct ManagerGlobal;
pub struct Manager;
/// User data of a `zxdg_toplevel_decoration_v1`.
pub struct Decoration(ToplevelSurface);

/// Per toplevel: the live decoration object (at most one is allowed), and
/// whether the client destroyed one.
#[derive(Default)]
struct Slot(Mutex<SlotState>);

#[derive(Default)]
struct SlotState {
    decoration: Option<ZxdgToplevelDecorationV1>,
    destroyed: bool,
}

fn with_slot<T>(toplevel: &ToplevelSurface, f: impl FnOnce(&mut SlotState) -> T) -> T {
    with_states(toplevel.wl_surface(), |states| {
        let slot = states.data_map.get_or_insert_threadsafe(Slot::default);
        f(&mut slot.0.lock().unwrap())
    })
}

/// Whether the client destroyed its decoration object. That takes effect
/// at the next commit, without a configure round trip: Avalonia acks the
/// earlier server-side configure after destroying the object and may not
/// commit again for a while, so the acked state alone would keep the title
/// bar.
pub fn destroyed_by_client(toplevel: &ToplevelSurface) -> bool {
    with_slot(toplevel, |slot| slot.destroyed)
}

fn default_mode(lindos: &Lindos) -> Mode {
    match lindos.config.decorations.default {
        crate::config::DecorationModeConfig::Server => Mode::ServerSide,
        crate::config::DecorationModeConfig::Client => Mode::ClientSide,
    }
}

/// Switch a toplevel to `mode`. The decoration configure (if the object is
/// still alive) must be followed by an xdg_surface configure; before the
/// initial configure, that is the initial one.
fn set_mode(toplevel: &ToplevelSurface, mode: Mode, decoration: Option<&ZxdgToplevelDecorationV1>) {
    trace!(?mode, "Decoration mode");
    toplevel.with_pending_state(|state| state.decoration_mode = Some(mode));
    if let Some(decoration) = decoration {
        decoration.configure(mode);
    }
    if toplevel.is_initial_configure_sent() {
        toplevel.send_configure();
    }
}

impl GlobalDispatch2<ZxdgDecorationManagerV1, State> for ManagerGlobal {
    fn bind(
        &self,
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZxdgDecorationManagerV1>,
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, Manager);
    }
}

impl Dispatch2<ZxdgDecorationManagerV1, State> for Manager {
    fn request(
        &self,
        state: &mut State,
        _: &Client,
        resource: &ZxdgDecorationManagerV1,
        request: zxdg_decoration_manager_v1::Request,
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        let zxdg_decoration_manager_v1::Request::GetToplevelDecoration { id, toplevel } = request else {
            return;
        };
        let Some(toplevel) = state.xdg_shell_state().get_toplevel(&toplevel) else {
            resource
                .post_error(zxdg_toplevel_decoration_v1::Error::Orphaned, "toplevel is already destroyed");
            return;
        };
        if with_slot(&toplevel, |slot| slot.decoration.as_ref().is_some_and(|d| d.is_alive())) {
            resource.post_error(
                zxdg_toplevel_decoration_v1::Error::AlreadyConstructed,
                "toplevel decoration is already constructed",
            );
            return;
        }
        let decoration = data_init.init(id, Decoration(toplevel.clone()));
        with_slot(&toplevel, |slot| {
            *slot = SlotState { decoration: Some(decoration.clone()), destroyed: false }
        });
        set_mode(&toplevel, default_mode(&state.lindos), Some(&decoration));
    }
}

impl Dispatch2<ZxdgToplevelDecorationV1, State> for Decoration {
    fn request(
        &self,
        state: &mut State,
        _: &Client,
        resource: &ZxdgToplevelDecorationV1,
        request: zxdg_toplevel_decoration_v1::Request,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        use zxdg_toplevel_decoration_v1::Request;
        match request {
            Request::SetMode { mode: WEnum::Value(mode) } => set_mode(&self.0, mode, Some(resource)),
            Request::SetMode { .. } => {
                resource
                    .post_error(zxdg_toplevel_decoration_v1::Error::InvalidMode, "invalid decoration mode");
            }
            Request::UnsetMode => set_mode(&self.0, default_mode(&state.lindos), Some(resource)),
            // Handled in `destroyed`.
            Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(&self, _: &mut State, _: ClientId, resource: &ZxdgToplevelDecorationV1) {
        let ours = with_slot(&self.0, |slot| {
            let ours = slot.decoration.as_ref() == Some(resource);
            if ours {
                *slot = SlotState { decoration: None, destroyed: true };
            }
            ours
        });
        if ours && self.0.alive() {
            set_mode(&self.0, Mode::ClientSide, None);
        }
    }
}
