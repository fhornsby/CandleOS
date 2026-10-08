//! Smithay protocol handler implementations for [`State`].
//!
//! Every protocol global created in [`crate::state::Lindos::new`] needs its
//! handler trait implemented here; `delegate_dispatch2!` then routes all
//! Wayland requests to Smithay's implementations.

mod compositor;
pub mod decoration;
pub mod layer_shell;
pub mod seat;
mod session;
pub mod xdg_shell;

use smithay::{
    delegate_dispatch2,
    output::Output,
    reexports::wayland_server::{
        Client,
        protocol::{wl_output::WlOutput, wl_surface::WlSurface},
    },
    wayland::{
        compositor::{CompositorClientState, get_parent, with_states},
        fractional_scale::FractionalScaleHandler,
        output::OutputHandler,
    },
    xwayland::XWaylandClientData,
};

use crate::state::{ClientState, State};

delegate_dispatch2!(State);

/// Per-client compositor state for both regular clients and Xwayland.
pub fn client_compositor_state(client: &Client) -> &CompositorClientState {
    if let Some(state) = client.get_data::<XWaylandClientData>() {
        return &state.compositor_state;
    }
    if let Some(state) = client.get_data::<ClientState>() {
        return &state.compositor_state;
    }
    panic!("client without Lindos client data");
}

impl OutputHandler for State {
    fn output_bound(&mut self, _output: Output, _wl_output: WlOutput) {}
}

impl FractionalScaleHandler for State {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        // Send the preferred scale right away, before the first buffer, so
        // that clients like Avalonia render their very first frame at the
        // right resolution. Use the output the surface (or its root) will
        // most likely appear on.
        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        let lindos = &self.lindos;
        let output = with_states(&surface, |states| {
            smithay::desktop::utils::surface_primary_scanout_output(&surface, states)
        })
        .or_else(|| {
            lindos
                .mapped_window_for_surface(&root)
                .and_then(|w| lindos.space.outputs_for_element(&w).into_iter().next())
        })
        .or_else(|| lindos.layer_for_surface(&root).map(|(o, _)| o))
        .or_else(|| lindos.active_output());
        if let Some(output) = output {
            with_states(&surface, |states| {
                crate::utils::send_scale_transform_to(&surface, states, &output);
            });
        }
    }
}
