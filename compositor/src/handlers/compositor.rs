//! wl_compositor, wl_shm, linux-dmabuf and explicit sync.

use smithay::{
    backend::{allocator::dmabuf::Dmabuf, renderer::utils::on_commit_buffer_handler},
    desktop::{PopupKind, layer_map_for_output},
    input::pointer::{CursorImageStatus, CursorImageSurfaceData},
    reexports::{
        calloop::Interest,
        wayland_server::{
            Client, Resource,
            protocol::{wl_buffer::WlBuffer, wl_surface::WlSurface},
        },
    },
    wayland::{
        buffer::BufferHandler,
        commit_timing::CommitTimerStateUserData,
        compositor::{
            BufferAssignment, CompositorClientState, CompositorHandler, CompositorState, SurfaceAttributes,
            add_blocker, add_pre_commit_hook, get_role, is_sync_subsurface, with_states,
        },
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier, get_dmabuf},
        drm_syncobj::{DrmSyncobjCachedState, DrmSyncobjHandler, DrmSyncobjState},
        fifo::FifoCachedState,
        shell::xdg::XDG_TOPLEVEL_ROLE,
        shm::{ShmHandler, ShmState},
    },
};
use tracing::trace;

use crate::{shell, state::State};

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.candle.shm_state
    }
}

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.candle.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        super::client_compositor_state(client)
    }

    fn new_surface(&mut self, surface: &WlSurface) {
        // Delay applying a commit until the GPU finished rendering into its
        // dmabuf (implicit sync) or the explicit-sync acquire point
        // signalled. Otherwise we could sample a half-rendered buffer.
        add_pre_commit_hook::<Self, _>(surface, |state, _dh, surface| {
            // A commit that waits for a FIFO barrier or a commit-timing
            // deadline is only released by a repaint of its output, so make
            // sure one happens even if nothing else on screen changes.
            let waits_for_repaint = with_states(surface, |states| {
                states.cached_state.get::<FifoCachedState>().pending().wait_barrier
                    || states
                        .data_map
                        .get::<CommitTimerStateUserData>()
                        .is_some_and(|timer| timer.borrow().timestamp.is_some())
            });
            if waits_for_repaint {
                state.candle.queue_redraw_for_surface(surface);
            }

            let (dmabuf, acquire_point) = with_states(surface, |states| {
                let acquire =
                    states.cached_state.get::<DrmSyncobjCachedState>().pending().acquire_point.clone();
                let dmabuf =
                    states.cached_state.get::<SurfaceAttributes>().pending().buffer.as_ref().and_then(
                        |assignment| match assignment {
                            BufferAssignment::NewBuffer(buffer) => get_dmabuf(buffer).cloned().ok(),
                            _ => None,
                        },
                    );
                (dmabuf, acquire)
            });
            let Some(dmabuf) = dmabuf else {
                return;
            };
            let Some(client) = surface.client() else {
                return;
            };

            if let Some(acquire_point) = acquire_point
                && let Ok((blocker, source)) = acquire_point.generate_blocker()
            {
                let client = client.clone();
                let res = state.candle.loop_handle.insert_source(source, move |_, _, state| {
                    let dh = state.candle.display_handle.clone();
                    state.client_compositor_state(&client).blocker_cleared(state, &dh);
                    Ok(())
                });
                if res.is_ok() {
                    add_blocker(surface, blocker);
                    return;
                }
            }

            if let Ok((blocker, source)) = dmabuf.generate_blocker(Interest::READ) {
                let res = state.candle.loop_handle.insert_source(source, move |_, _, state| {
                    let dh = state.candle.display_handle.clone();
                    state.client_compositor_state(&client).blocker_cleared(state, &dh);
                    Ok(())
                });
                if res.is_ok() {
                    add_blocker(surface, blocker);
                }
            }
        });
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        crate::protocols::blur::commit(surface);
        self.backend.early_import(surface);

        if is_sync_subsurface(surface) {
            // Applied together with the parent's next commit.
            return;
        }
        let root = shell::root_surface(surface);
        let candle = &mut self.candle;

        if root == *surface && get_role(surface) == Some(XDG_TOPLEVEL_ROLE) {
            shell::toplevel_commit(candle, surface);
        } else if let Some(window) = candle.window_for_surface(&root) {
            // Subsurface of a window, or an Xwayland window surface.
            window.on_commit();
            if window.is_x11() {
                shell::grabs::handle_resize_commit(candle, &window);
            }
        }

        // Popups: send the initial configure on their first commit.
        candle.popups.commit(surface);
        if let Some(PopupKind::Xdg(popup)) = candle.popups.find_popup(surface)
            && !popup.is_initial_configure_sent()
        {
            // The initial configure is always allowed and cannot fail.
            let _ = popup.send_configure();
        }

        super::layer_shell::layer_commit(candle, &root);

        // Cursor surfaces: apply buffer offsets to the hotspot.
        if matches!(candle.cursor.status(), CursorImageStatus::Surface(s) if *s == *surface) {
            with_states(surface, |states| {
                let delta = states.cached_state.get::<SurfaceAttributes>().current().buffer_delta.take();
                if let (Some(delta), Some(attrs)) = (delta, states.data_map.get::<CursorImageSurfaceData>()) {
                    trace!(?delta, "Moving cursor hotspot");
                    attrs.lock().unwrap().hotspot -= delta;
                }
            });
        }

        if let Some(icon) = candle.dnd_icon.as_mut()
            && icon.surface == *surface
        {
            with_states(surface, |states| {
                let delta = states
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .current()
                    .buffer_delta
                    .take()
                    .unwrap_or_default();
                icon.offset += delta;
            });
        }

        candle.queue_redraw_for_surface(surface);
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        // A destroyed lock surface must stop being drawn immediately; the
        // session stays locked (black) until a new lock client takes over.
        for state in self.candle.output_state.values_mut() {
            if state.lock_surface.as_ref().is_some_and(|l| l.wl_surface() == surface) {
                state.lock_surface = None;
            }
        }
        let outputs: Vec<_> = self.candle.space.outputs().cloned().collect();
        for output in outputs {
            if layer_map_for_output(&output).layers().any(|l| l.wl_surface() == surface) {
                self.candle.queue_redraw(&output);
            }
        }
    }
}

impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.candle.dmabuf_state
    }

    fn dmabuf_imported(&mut self, _global: &DmabufGlobal, dmabuf: Dmabuf, notifier: ImportNotifier) {
        if self.backend.import_dmabuf(&dmabuf) {
            let _ = notifier.successful::<State>();
        } else {
            notifier.failed();
        }
    }
}

impl DrmSyncobjHandler for State {
    fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState> {
        self.candle.syncobj_state.as_mut()
    }
}
