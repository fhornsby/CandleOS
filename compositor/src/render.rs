//! Assembly of the render element list for an output.
//!
//! Elements are produced front-to-back (the first element is drawn on top),
//! which is what Smithay's damage tracker and DRM compositor expect:
//!
//! 1. cursor and drag-and-drop icon
//! 2. lock screen (and nothing else) while the session is locked
//! 3. overlay layer surfaces, override-redirect X11 windows
//! 4. a fullscreen window, if the topmost window on this output is one
//! 5. top layer surfaces (panels, dock)
//! 6. regular windows, topmost first
//! 7. bottom and background layer surfaces (wallpaper)

use smithay::{
    backend::renderer::{
        Color32F, ImportAll, ImportMem, Renderer, Texture,
        element::{
            AsRenderElements, Kind,
            memory::MemoryRenderBufferRenderElement,
            solid::SolidColorRenderElement,
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
        },
    },
    desktop::{
        Window, layer_map_for_output,
        space::{RenderZindex, SpaceElement},
    },
    output::Output,
    render_elements,
    utils::{Logical, Physical, Point, Scale},
    wayland::shell::wlr_layer::Layer,
};

use crate::{cursor::RenderCursor, shell, state::Lindos};

/// Background colour where no wallpaper covers the output.
pub const CLEAR_COLOR: Color32F = Color32F::new(0.11, 0.12, 0.14, 1.0);
const LOCK_COLOR: Color32F = Color32F::new(0.0, 0.0, 0.0, 1.0);

render_elements! {
    pub OutputRenderElement<R> where R: ImportAll + ImportMem;
    Surface = WaylandSurfaceRenderElement<R>,
    Memory = MemoryRenderBufferRenderElement<R>,
    Solid = SolidColorRenderElement,
}

impl<R: Renderer> std::fmt::Debug for OutputRenderElement<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Surface(e) => f.debug_tuple("Surface").field(e).finish(),
            Self::Memory(e) => f.debug_tuple("Memory").field(e).finish(),
            Self::Solid(e) => f.debug_tuple("Solid").field(e).finish(),
            Self::_GenericCatcher(_) => f.write_str("_GenericCatcher"),
        }
    }
}

/// Build the element list for `output`.
///
/// `include_cursor` is false when the backend draws the cursor itself (for
/// example on a hardware cursor plane managed elsewhere, or in screen
/// captures that exclude it).
pub fn output_elements<R>(
    lindos: &mut Lindos,
    renderer: &mut R,
    output: &Output,
    include_cursor: bool,
) -> Vec<OutputRenderElement<R>>
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + Texture + Send + 'static,
{
    let mut elements = Vec::new();
    let Some(output_geo) = lindos.space.output_geometry(output) else {
        return elements;
    };
    let scale = Scale::from(output.current_scale().fractional_scale());

    if include_cursor {
        elements.extend(cursor_elements(lindos, renderer, output));
    }

    if lindos.lock_state.is_locked() {
        let Some(state) = lindos.output_state.get_mut(output) else {
            return elements;
        };
        if let Some(lock) = &state.lock_surface {
            elements.extend(
                render_elements_from_surface_tree(
                    renderer,
                    lock.wl_surface(),
                    Point::<i32, Physical>::from((0, 0)),
                    scale,
                    1.0,
                    Kind::Unspecified,
                )
                .into_iter()
                .map(OutputRenderElement::Surface),
            );
        }
        // Opaque backdrop so nothing of the session can ever show through,
        // even if the lock client is slow, crashed or draws translucently.
        state.lock_backdrop.update(output_geo.size, LOCK_COLOR);
        elements.push(OutputRenderElement::Solid(SolidColorRenderElement::from_buffer(
            &state.lock_backdrop,
            Point::<i32, Physical>::from((0, 0)),
            scale,
            1.0,
            Kind::Unspecified,
        )));
        return elements;
    }

    let map = layer_map_for_output(output);
    let layer_elements = |renderer: &mut R, layer: Layer, out: &mut Vec<OutputRenderElement<R>>| {
        for surface in map.layers_on(layer).rev() {
            let Some(geo) = map.layer_geometry(surface) else {
                continue;
            };
            out.extend(
                AsRenderElements::<R>::render_elements::<WaylandSurfaceRenderElement<R>>(
                    surface,
                    renderer,
                    geo.loc.to_physical_precise_round(scale),
                    scale,
                    1.0,
                )
                .into_iter()
                .map(OutputRenderElement::Surface),
            );
        }
    };

    let window_elements = |renderer: &mut R, window: &Window, out: &mut Vec<OutputRenderElement<R>>| {
        let Some(location) = lindos.space.element_location(window) else {
            return;
        };
        let render_loc: Point<i32, Logical> = location - window.geometry().loc - output_geo.loc;
        out.extend(
            AsRenderElements::<R>::render_elements::<WaylandSurfaceRenderElement<R>>(
                window,
                renderer,
                render_loc.to_physical_precise_round(scale),
                scale,
                1.0,
            )
            .into_iter()
            .map(OutputRenderElement::Surface),
        );
    };

    // Windows on this output, topmost first.
    let windows: Vec<Window> = lindos.space.elements_for_output(output).rev().cloned().collect();
    let (above_layers, normal): (Vec<Window>, Vec<Window>) =
        windows.into_iter().partition(|w| SpaceElement::z_index(w) > RenderZindex::Top as u8);

    layer_elements(renderer, Layer::Overlay, &mut elements);
    for window in &above_layers {
        window_elements(renderer, window, &mut elements);
    }

    let fullscreen = shell::fullscreen_window_on(lindos, output);
    let mut normal = normal.into_iter();
    if let Some(fullscreen) = &fullscreen {
        // The topmost window covers the whole output: draw it above the
        // panels and skip everything it hides.
        if let Some(top) = normal.next() {
            debug_assert!(&top == fullscreen);
            window_elements(renderer, &top, &mut elements);
        }
        return elements;
    }

    layer_elements(renderer, Layer::Top, &mut elements);
    for window in normal {
        window_elements(renderer, &window, &mut elements);
    }
    layer_elements(renderer, Layer::Bottom, &mut elements);
    layer_elements(renderer, Layer::Background, &mut elements);
    elements
}

fn cursor_elements<R>(lindos: &Lindos, renderer: &mut R, output: &Output) -> Vec<OutputRenderElement<R>>
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + Texture + Send + 'static,
{
    let mut elements = Vec::new();
    let Some(output_geo) = lindos.space.output_geometry(output) else {
        return elements;
    };
    let pointer_pos = lindos.pointer.current_location();
    let scale = Scale::from(output.current_scale().fractional_scale());
    let int_scale = output.current_scale().integer_scale();
    let local = pointer_pos - output_geo.loc.to_f64();

    // Drag icon follows the pointer even when the cursor itself is hidden.
    if let Some(icon) = &lindos.dnd_icon {
        let loc = (local + icon.offset.to_f64()).to_physical(scale).to_i32_round();
        elements.extend(
            render_elements_from_surface_tree(renderer, &icon.surface, loc, scale, 1.0, Kind::Unspecified)
                .into_iter()
                .map(OutputRenderElement::Surface),
        );
    }

    if !output_geo.to_f64().contains(pointer_pos) {
        return elements;
    }

    match lindos.cursor.render_cursor(int_scale) {
        RenderCursor::Hidden => {}
        RenderCursor::Surface { surface, hotspot } => {
            let loc = (local - hotspot.to_f64()).to_physical(scale).to_i32_round();
            let cursor: Vec<OutputRenderElement<R>> =
                render_elements_from_surface_tree(renderer, &surface, loc, scale, 1.0, Kind::Cursor)
                    .into_iter()
                    .map(OutputRenderElement::Surface)
                    .collect();
            // The cursor goes above the drag icon.
            elements.splice(0..0, cursor);
        }
        RenderCursor::Named { icon, scale: cursor_scale, cursor } => {
            let elapsed = lindos.start_time.elapsed();
            let (idx, image) = cursor.frame(elapsed);
            let hotspot = Point::<f64, Logical>::from((
                image.xhot as f64 / cursor_scale as f64,
                image.yhot as f64 / cursor_scale as f64,
            ));
            let buffer = lindos.cursor.buffer(icon, cursor_scale, idx, image);
            let loc = (local - hotspot).to_physical(scale);
            if let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                loc,
                &buffer,
                None,
                None,
                None,
                Kind::Cursor,
            ) {
                elements.insert(0, OutputRenderElement::Memory(element));
            }
        }
    }
    elements
}
