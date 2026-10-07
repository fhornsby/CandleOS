//! wlr-layer-shell: panels, docks, notifications, launchers and wallpapers
//! of the Lindos shell (written with iced) are layer surfaces.

use smithay::{
    desktop::{LayerSurface, PopupKind, WindowSurfaceType, layer_map_for_output},
    output::Output,
    reexports::wayland_server::protocol::{wl_output::WlOutput, wl_surface::WlSurface},
    wayland::{
        compositor::with_states,
        shell::{
            wlr_layer::{
                Layer, LayerSurface as WlrLayerSurface, LayerSurfaceData, WlrLayerShellHandler,
                WlrLayerShellState,
            },
            xdg::PopupSurface,
        },
    },
};
use tracing::{debug, warn};

use crate::state::{Lindos, State};

impl WlrLayerShellHandler for State {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.lindos.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        output: Option<WlOutput>,
        layer: Layer,
        namespace: String,
    ) {
        let lindos = &mut self.lindos;
        let output = output.as_ref().and_then(Output::from_resource).or_else(|| lindos.active_output());
        let Some(output) = output else {
            // No outputs at all: the surface cannot be shown anywhere.
            surface.send_close();
            return;
        };
        debug!(namespace, ?layer, output = output.name(), "New layer surface");
        let mut map = layer_map_for_output(&output);
        if let Err(err) = map.map_layer(&LayerSurface::new(surface, namespace)) {
            warn!("Failed to map layer surface: {err}");
        }
    }

    fn new_popup(&mut self, _parent: WlrLayerSurface, popup: PopupSurface) {
        // The popup was tracked in XdgShellHandler::new_popup before its
        // parent was known; position it now relative to the layer surface.
        super::xdg_shell::unconstrain_popup(&self.lindos, &popup);
        if self.lindos.popups.find_popup(popup.wl_surface()).is_none()
            && let Err(err) = self.lindos.popups.track_popup(PopupKind::from(popup))
        {
            warn!("Failed to track layer popup: {err}");
        }
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        let lindos = &mut self.lindos;
        let found = lindos.space.outputs().find_map(|o| {
            let map = layer_map_for_output(o);
            map.layers().find(|l| l.layer_surface() == &surface).cloned().map(|layer| (o.clone(), layer))
        });
        if let Some((output, layer)) = found {
            let zone_before = layer_map_for_output(&output).non_exclusive_zone();
            layer_map_for_output(&output).unmap_layer(&layer);
            if lindos.layer_focus.as_ref() == Some(&layer) {
                lindos.layer_focus = None;
            }
            let zone_after = layer_map_for_output(&output).non_exclusive_zone();
            if zone_before != zone_after {
                crate::shell::fixup_window_positions(lindos);
            }
            lindos.queue_redraw(&output);
        }
    }
}

/// Handle a commit on a (potential) layer surface root.
pub fn layer_commit(lindos: &mut Lindos, surface: &WlSurface) {
    let Some(output) = lindos
        .space
        .outputs()
        .find(|o| layer_map_for_output(o).layer_for_surface(surface, WindowSurfaceType::TOPLEVEL).is_some())
        .cloned()
    else {
        return;
    };

    let initial_configure_sent = with_states(surface, |states| {
        states
            .data_map
            .get::<LayerSurfaceData>()
            .map(|data| data.lock().unwrap().initial_configure_sent)
            .unwrap_or(true)
    });

    let (zone_before, zone_after) = {
        let mut map = layer_map_for_output(&output);
        let before = map.non_exclusive_zone();
        // Arranging sends configures to every surface whose size changed,
        // including the initial configure of this one.
        map.arrange();
        if !initial_configure_sent
            && let Some(layer) = map.layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
        {
            layer.layer_surface().send_configure();
        }
        (before, map.non_exclusive_zone())
    };

    if zone_before != zone_after {
        // A panel or dock appeared, disappeared or resized: refit
        // maximized windows and keep everything reachable.
        crate::shell::fixup_window_positions(lindos);
    }
    lindos.queue_redraw(&output);
}
