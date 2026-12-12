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

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    ops::Range,
};

use smithay::{
    backend::renderer::{
        Bind, Color32F, ImportAll, ImportMem, Renderer, RendererSuper, Texture,
        damage::OutputDamageTracker,
        element::{
            AsRenderElements, Kind, RenderElement,
            memory::MemoryRenderBufferRenderElement,
            solid::SolidColorRenderElement,
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
        },
        gles::{GlesRenderer, GlesTexture},
        pixman::PixmanRenderer,
    },
    desktop::{
        LayerSurface, Window, layer_map_for_output,
        space::{RenderZindex, SpaceElement},
    },
    output::Output,
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    render_elements,
    utils::{Buffer as BufferCoords, Logical, Physical, Point, Rectangle, Scale, Size},
    wayland::{seat::WaylandFocus, shell::wlr_layer::Layer},
};

use crate::{
    animation::Look,
    blur::{BlurElement, BlurMask, BlurRequest},
    cursor::RenderCursor,
    protocols::blur::BlurRegion,
    shell::{self, WindowExt},
    state::Candle,
};

/// What the render code needs from a renderer beyond Smithay's traits:
/// OpenGL ES access for effects. Pixman has none and draws no blur.
pub trait CandleRenderer: Renderer + ImportAll + ImportMem + Sized {
    /// Whether blur can be rendered right now.
    fn supports_blur(&self) -> bool;
    /// The OpenGL ES renderer that runs effect shaders.
    fn gles(&mut self) -> Option<&mut GlesRenderer>;
    fn create_gles_texture(&mut self, size: Size<i32, BufferCoords>) -> anyhow::Result<GlesTexture>;
    /// Render `elements` into `target` through `tracker`; returns whether
    /// anything changed.
    fn render_offscreen<E: RenderElement<Self>>(
        &mut self,
        target: &mut GlesTexture,
        tracker: &mut OutputDamageTracker,
        age: usize,
        elements: &[E],
        clear: Color32F,
    ) -> anyhow::Result<bool>;
    /// Use a texture rendered by [`Self::gles`] in this renderer's elements.
    fn import_gles_texture(&mut self, texture: GlesTexture) -> Option<<Self as RendererSuper>::TextureId>;
}

/// Shared implementation of [`CandleRenderer::render_offscreen`].
pub fn render_offscreen_with<R, E>(
    renderer: &mut R,
    target: &mut GlesTexture,
    tracker: &mut OutputDamageTracker,
    age: usize,
    elements: &[E],
    clear: Color32F,
) -> anyhow::Result<bool>
where
    R: Renderer + Bind<GlesTexture>,
    R::TextureId: Texture,
    E: RenderElement<R>,
{
    let mut framebuffer = renderer.bind(target).map_err(|e| anyhow::anyhow!("binding blur target: {e}"))?;
    let result = tracker
        .render_output(renderer, &mut framebuffer, age, elements, clear)
        .map_err(|e| anyhow::anyhow!("rendering blur source: {e:?}"))?;
    Ok(result.damage.is_some())
}

impl CandleRenderer for GlesRenderer {
    fn supports_blur(&self) -> bool {
        true
    }
    fn gles(&mut self) -> Option<&mut GlesRenderer> {
        Some(self)
    }
    fn create_gles_texture(&mut self, size: Size<i32, BufferCoords>) -> anyhow::Result<GlesTexture> {
        crate::blur::create_texture(self, size)
    }
    fn render_offscreen<E: RenderElement<Self>>(
        &mut self,
        target: &mut GlesTexture,
        tracker: &mut OutputDamageTracker,
        age: usize,
        elements: &[E],
        clear: Color32F,
    ) -> anyhow::Result<bool> {
        render_offscreen_with(self, target, tracker, age, elements, clear)
    }
    fn import_gles_texture(&mut self, texture: GlesTexture) -> Option<GlesTexture> {
        Some(texture)
    }
}

impl CandleRenderer for PixmanRenderer {
    fn supports_blur(&self) -> bool {
        false
    }
    fn gles(&mut self) -> Option<&mut GlesRenderer> {
        None
    }
    fn create_gles_texture(&mut self, _size: Size<i32, BufferCoords>) -> anyhow::Result<GlesTexture> {
        anyhow::bail!("Pixman has no OpenGL ES")
    }
    fn render_offscreen<E: RenderElement<Self>>(
        &mut self,
        _target: &mut GlesTexture,
        _tracker: &mut OutputDamageTracker,
        _age: usize,
        _elements: &[E],
        _clear: Color32F,
    ) -> anyhow::Result<bool> {
        anyhow::bail!("Pixman has no OpenGL ES")
    }
    fn import_gles_texture(&mut self, _texture: GlesTexture) -> Option<<Self as RendererSuper>::TextureId> {
        None
    }
}

/// Background colour where no wallpaper covers the output.
pub const CLEAR_COLOR: Color32F = Color32F::new(0.11, 0.12, 0.14, 1.0);
const LOCK_COLOR: Color32F = Color32F::new(0.0, 0.0, 0.0, 1.0);

render_elements! {
    pub OutputRenderElement<R> where R: ImportAll + ImportMem;
    Surface = WaylandSurfaceRenderElement<R>,
    Memory = MemoryRenderBufferRenderElement<R>,
    Solid = SolidColorRenderElement,
    Blur = BlurElement<<R as RendererSuper>::TextureId>,
    Thumbnail = crate::shell::switcher::ThumbnailElement<R>,
}

impl<R: Renderer> std::fmt::Debug for OutputRenderElement<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Surface(e) => f.debug_tuple("Surface").field(e).finish(),
            Self::Memory(e) => f.debug_tuple("Memory").field(e).finish(),
            Self::Solid(e) => f.debug_tuple("Solid").field(e).finish(),
            Self::Blur(_) => f.write_str("Blur"),
            Self::Thumbnail(_) => f.write_str("Thumbnail"),
            Self::_GenericCatcher(_) => f.write_str("_GenericCatcher"),
        }
    }
}

/// A blur waiting to be computed once everything below it is known.
struct PendingBlur {
    /// Index in the element list right below the surface's elements.
    insert_at: usize,
    /// The surface's own elements (the mask).
    surface: Range<usize>,
    request: BlurRequest,
}

/// Build the element list for `output`.
///
/// `include_cursor` is false when the backend draws the cursor itself (for
/// example on a hardware cursor plane managed elsewhere, or in screen
/// captures that exclude it).
pub fn output_elements<R>(
    candle: &mut Candle,
    renderer: &mut R,
    output: &Output,
    include_cursor: bool,
) -> Vec<OutputRenderElement<R>>
where
    R: CandleRenderer,
    R::TextureId: Clone + Texture + Send + 'static,
{
    let mut elements = Vec::new();
    let Some(output_geo) = candle.space.output_geometry(output) else {
        return elements;
    };
    let scale = Scale::from(output.current_scale().fractional_scale());

    // The startup cover, over everything (the pointer too).
    let welcome = candle.animations.cover.is_some_and(|c| c.welcome);
    if candle.animations.cover.is_none() {
        candle.welcome = None;
    }
    if welcome && let Some(alpha) = candle.animations.cover_alpha() {
        let welcome = candle.welcome.get_or_insert_with(crate::shell::welcome::Welcome::new);
        elements.extend(
            welcome
                .elements(renderer, output, output_geo.size, scale, alpha)
                .into_iter()
                .map(OutputRenderElement::Memory),
        );
    } else if let Some(alpha) = candle.animations.cover_alpha()
        && let Some(state) = candle.output_state.get_mut(output)
    {
        state.cover.update(output_geo.size, Color32F::new(0.0, 0.0, 0.0, alpha));
        elements.push(OutputRenderElement::Solid(SolidColorRenderElement::from_buffer(
            &state.cover,
            Point::<i32, Physical>::from((0, 0)),
            scale,
            1.0,
            Kind::Unspecified,
        )));
    }

    if include_cursor {
        elements.extend(cursor_elements(candle, renderer, output));
    }

    if candle.lock_state.is_locked() {
        let Some(state) = candle.output_state.get_mut(output) else {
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

    let mut blurs: Vec<PendingBlur> = Vec::new();
    // The window menu, above everything but the cursor, with blur behind.
    let menu_geometry = candle.window_menu.as_ref().map(|m| m.geometry());
    if let Some(menu_geometry) = menu_geometry
        && let Some(element) = crate::shell::window_menu::element(candle, renderer, output_geo.loc, scale)
    {
        let start = elements.len();
        elements.push(OutputRenderElement::Memory(element));
        if candle.blur_enabled() {
            let area = Rectangle::new(menu_geometry.loc - output_geo.loc, menu_geometry.size)
                .to_physical_precise_round(scale);
            let request = BlurRequest {
                key: u64::MAX,
                area,
                mask: BlurMask { alpha_low: 0.5, alpha_high: 0.7, rects: Vec::new() },
                alpha: 1.0,
            };
            blurs.push(PendingBlur { insert_at: elements.len(), surface: start..elements.len(), request });
        }
    }
    // The Alt+Tab switcher, above the windows and panels, blurred behind.
    let card_area = crate::shell::switcher::card_area(candle, output);
    if let Some((thumbnails, card)) = crate::shell::switcher::elements(candle, renderer, output, scale) {
        elements.extend(thumbnails.into_iter().map(OutputRenderElement::Thumbnail));
        let start = elements.len();
        elements.push(OutputRenderElement::Memory(card));
        if candle.blur_enabled()
            && let Some(area) = card_area
        {
            let request = BlurRequest {
                key: u64::MAX - 1,
                area: area.to_physical_precise_round(scale),
                mask: BlurMask { alpha_low: 0.5, alpha_high: 0.7, rects: Vec::new() },
                alpha: 1.0,
            };
            blurs.push(PendingBlur { insert_at: elements.len(), surface: start..elements.len(), request });
        }
    }

    // The share picker, above everything else, blurred behind.
    let picker_area = crate::shell::share_picker::card_area(candle, output);
    if let Some((thumbnails, pictures, card)) =
        crate::shell::share_picker::elements(candle, renderer, output, scale)
    {
        elements.extend(thumbnails.into_iter().map(OutputRenderElement::Thumbnail));
        elements.extend(pictures.into_iter().map(OutputRenderElement::Memory));
        let start = elements.len();
        elements.push(OutputRenderElement::Memory(card));
        if candle.blur_enabled()
            && let Some(area) = picker_area
        {
            let request = BlurRequest {
                key: u64::MAX - 3,
                area: area.to_physical_precise_round(scale),
                mask: BlurMask { alpha_low: 0.5, alpha_high: 0.7, rects: Vec::new() },
                alpha: 1.0,
            };
            blurs.push(PendingBlur { insert_at: elements.len(), surface: start..elements.len(), request });
        }
    }

    // Snap assist: the other windows in the free half, blurred behind.
    let assist_area = crate::shell::snap_assist::card_area(candle, output);
    if let Some((thumbnails, card)) = crate::shell::snap_assist::elements(candle, renderer, output, scale) {
        elements.extend(thumbnails.into_iter().map(OutputRenderElement::Thumbnail));
        let start = elements.len();
        elements.push(OutputRenderElement::Memory(card));
        if candle.blur_enabled()
            && let Some(area) = assist_area
        {
            let request = BlurRequest {
                key: u64::MAX - 2,
                area: area.to_physical_precise_round(scale),
                mask: BlurMask { alpha_low: 0.5, alpha_high: 0.7, rects: Vec::new() },
                alpha: 1.0,
            };
            blurs.push(PendingBlur { insert_at: elements.len(), surface: start..elements.len(), request });
        }
    }

    // Where a dragged window would snap: under the dragged (topmost)
    // window, over the others.
    let snap_preview = candle
        .snap_preview
        .as_ref()
        .is_some_and(|p| p.frame.overlaps(output_geo))
        .then(|| crate::shell::snap::preview_element(candle, renderer, output_geo.loc, scale))
        .flatten();
    candle.animations.prune();
    {
        let map = layer_map_for_output(output);
        // How each popup is drawn while it opens.
        let layer_looks: std::collections::HashMap<_, crate::animation::Look> =
            map.layers().map(|l| (l.wl_surface().id(), candle.animations.layer(l))).collect();
        let layer_elements = |renderer: &mut R,
                              layer: Layer,
                              out: &mut Vec<OutputRenderElement<R>>,
                              blurs: &mut Vec<PendingBlur>| {
            for surface in map.layers_on(layer).rev() {
                let Some(mut geo) = map.layer_geometry(surface) else {
                    continue;
                };
                let look = layer_looks.get(&surface.wl_surface().id()).copied().unwrap_or_else(Look::still);
                geo.loc += look.offset;
                let start = out.len();
                out.extend(
                    AsRenderElements::<R>::render_elements::<WaylandSurfaceRenderElement<R>>(
                        surface,
                        renderer,
                        geo.loc.to_physical_precise_round(scale),
                        scale,
                        look.alpha,
                    )
                    .into_iter()
                    .map(OutputRenderElement::Surface),
                );
                if let Some(mut request) = layer_blur(candle, surface, geo, scale) {
                    request.alpha = look.alpha;
                    blurs.push(PendingBlur { insert_at: out.len(), surface: start..out.len(), request });
                }
            }
        };

        // A window at `location` (global), drawn moved and faded by `look`.
        let window_elements_at = |renderer: &mut R,
                                  window: &Window,
                                  location: Point<i32, Logical>,
                                  look: Look,
                                  out: &mut Vec<OutputRenderElement<R>>,
                                  blurs: &mut Vec<PendingBlur>| {
            let location = location + look.offset;
            let render_loc: Point<i32, Logical> = location - window.geometry().loc - output_geo.loc;
            let start = out.len();
            out.extend(
                AsRenderElements::<R>::render_elements::<WaylandSurfaceRenderElement<R>>(
                    window,
                    renderer,
                    render_loc.to_physical_precise_round(scale),
                    scale,
                    look.alpha,
                )
                .into_iter()
                .map(OutputRenderElement::Surface),
            );
            let surface = start..out.len();
            // Front to back: window, title bar, blur, shadow.
            let decorations = shell::decorations::elements(
                candle,
                renderer,
                window,
                location - output_geo.loc,
                scale,
                window.is_activated(),
                look.alpha,
            );
            let mut shadow = Vec::new();
            if let Some(decorations) = decorations {
                out.extend(decorations.titlebar.into_iter().map(OutputRenderElement::Memory));
                shadow = decorations.shadow;
            }
            // Faded with the window: as it opens, the frost behind it comes in with it, rather
            // than showing first, at full strength, round a window that's barely there
            if let Some(mut request) = window_blur(candle, window, render_loc, scale) {
                request.alpha = look.alpha;
                blurs.push(PendingBlur { insert_at: out.len(), surface, request });
            }
            out.extend(shadow.into_iter().map(OutputRenderElement::Memory));
        };
        let width = output_geo.size.w;
        let window_elements = |renderer: &mut R,
                               window: &Window,
                               out: &mut Vec<OutputRenderElement<R>>,
                               blurs: &mut Vec<PendingBlur>| {
            let Some(location) = candle.space.element_location(window) else {
                return;
            };
            let look = candle.animations.window(window, width);
            window_elements_at(renderer, window, location, look, out, blurs);
        };
        // The desktop being left, sliding out under the new one.
        let outgoing_elements =
            |renderer: &mut R, out: &mut Vec<OutputRenderElement<R>>, blurs: &mut Vec<PendingBlur>| {
                let (Some(look), Some(slide)) = (candle.animations.outgoing(width), &candle.animations.slide)
                else {
                    return;
                };
                for (window, location) in slide.outgoing.iter().rev() {
                    let frame = Rectangle::new(*location, window.geometry().size);
                    if frame.overlaps(output_geo) {
                        window_elements_at(renderer, window, *location, look, out, blurs);
                    }
                }
            };

        // Windows on this output, topmost first.
        let windows: Vec<Window> = candle.space.elements_for_output(output).rev().cloned().collect();
        let (above_layers, normal): (Vec<Window>, Vec<Window>) =
            windows.into_iter().partition(|w| SpaceElement::z_index(w) > RenderZindex::Top as u8);

        layer_elements(renderer, Layer::Overlay, &mut elements, &mut blurs);
        for window in &above_layers {
            window_elements(renderer, window, &mut elements, &mut blurs);
        }

        let fullscreen = shell::fullscreen_window_on(candle, output);
        let mut normal = normal.into_iter();
        if let Some(fullscreen) = &fullscreen {
            // The topmost window covers the whole output: draw it above the
            // panels and skip everything it hides.
            if let Some(top) = normal.next() {
                debug_assert!(&top == fullscreen);
                window_elements(renderer, &top, &mut elements, &mut blurs);
            }
        } else {
            layer_elements(renderer, Layer::Top, &mut elements, &mut blurs);
            let mut snap_preview = snap_preview;
            for window in normal {
                window_elements(renderer, &window, &mut elements, &mut blurs);
                if let Some(preview) = snap_preview.take() {
                    elements.push(OutputRenderElement::Memory(preview));
                }
            }
            if let Some(preview) = snap_preview {
                elements.push(OutputRenderElement::Memory(preview));
            }
            outgoing_elements(renderer, &mut elements, &mut blurs);
            layer_elements(renderer, Layer::Bottom, &mut elements, &mut blurs);
            layer_elements(renderer, Layer::Background, &mut elements, &mut blurs);
        }
    }

    apply_blurs(candle, renderer, output, &mut elements, blurs);
    elements
}

/// Compute the pending blurs, bottom-most first so that blurs higher up see
/// the ones below them, and insert them under their surfaces.
fn apply_blurs<R>(
    candle: &mut Candle,
    renderer: &mut R,
    output: &Output,
    elements: &mut Vec<OutputRenderElement<R>>,
    mut blurs: Vec<PendingBlur>,
) where
    R: CandleRenderer,
    R::TextureId: Clone + Texture + Send + 'static,
{
    let Some(mode) = output.current_mode() else {
        return;
    };
    let output_size = output.current_transform().transform_size(mode.size);
    let scale = Scale::from(output.current_scale().fractional_scale());
    let config = candle.config.blur.clone();
    let Some(state) = candle.output_state.get_mut(output) else {
        return;
    };
    state.blur.begin_frame();
    blurs.sort_by_key(|b| std::cmp::Reverse(b.insert_at));
    for blur in blurs {
        let (above, below) = elements.split_at(blur.insert_at);
        let element = crate::blur::blur_element(
            renderer,
            &mut state.blur,
            &config,
            &blur.request,
            below,
            &above[blur.surface.clone()],
            output_size,
            scale,
        );
        if let Some(element) = element {
            elements.insert(blur.insert_at, element);
        }
    }
    state.blur.end_frame();
}

fn surface_key(surface: &WlSurface) -> u64 {
    let mut hasher = DefaultHasher::new();
    surface.id().hash(&mut hasher);
    hasher.finish()
}

/// Blur for a surface drawn with its origin at `origin` (output-local,
/// logical) and bounding box `bbox` (relative to the origin): the region it
/// asked for through a protocol, else policy blur with the alpha threshold
/// in `policy`, if set.
fn surface_blur(
    candle: &Candle,
    surface: &WlSurface,
    region: Option<BlurRegion>,
    origin: Point<i32, Logical>,
    bbox: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    policy: Option<f32>,
) -> Option<BlurRequest> {
    if !candle.blur_enabled() {
        return None;
    }
    let to_output = |r: Rectangle<i32, Logical>| -> Rectangle<i32, Physical> {
        Rectangle::new(origin + r.loc, r.size).to_physical_precise_round(scale)
    };
    let area = to_output(bbox);
    let (area, mask) = match region {
        Some(BlurRegion::Whole) => (area, BlurMask { alpha_low: 0.0, alpha_high: 0.004, rects: Vec::new() }),
        Some(BlurRegion::Rects(rects)) => {
            let rects: Vec<_> =
                rects.into_iter().filter_map(|r| r.intersection(bbox)).map(to_output).collect();
            let bounds = rects.iter().copied().reduce(|a, b| a.merge(b))?;
            (bounds, BlurMask { alpha_low: 0.0, alpha_high: 0.004, rects })
        }
        None => {
            let t = policy?;
            (
                area,
                BlurMask { alpha_low: (t - 0.1).max(0.0), alpha_high: (t + 0.1).min(1.0), rects: Vec::new() },
            )
        }
    };
    Some(BlurRequest { key: surface_key(surface), area, mask, alpha: 1.0 })
}

fn layer_blur(
    candle: &Candle,
    layer: &LayerSurface,
    geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
) -> Option<BlurRequest> {
    let surface = layer.wl_surface();
    let config = &candle.config.blur;
    let policy = config
        .layer_namespaces
        .iter()
        .any(|n| n == layer.namespace())
        .then_some(config.layer_alpha_threshold);
    let bbox = Rectangle::from_size(geo.size);
    surface_blur(candle, surface, crate::protocols::blur::current(surface), geo.loc, bbox, scale, policy)
}

fn window_blur(
    candle: &Candle,
    window: &Window,
    origin: Point<i32, Logical>,
    scale: Scale<f64>,
) -> Option<BlurRequest> {
    let surface = window.wl_surface()?;
    let app_id = window.app_id();
    let config = &candle.config.blur;
    let listed = !app_id.is_empty() && config.app_ids.iter().any(|a| a.eq_ignore_ascii_case(&app_id));
    // Or the app asked over D-Bus (RequestBlur).
    let asked = !candle.blur_pids.is_empty()
        && surface
            .client()
            .and_then(|c| c.get_credentials(&candle.display_handle).ok())
            .is_some_and(|c| u32::try_from(c.pid).is_ok_and(|pid| candle.blur_pids.contains(&pid)));
    let policy = (listed || asked).then_some(config.window_alpha_threshold);
    let region = crate::protocols::blur::current(&surface).or_else(|| shell::x11_blur_region(window));
    // The surface itself, without popups or subsurfaces sticking out.
    let size = smithay::wayland::compositor::with_states(&surface, |states| {
        states
            .data_map
            .get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>()
            .and_then(|d| d.lock().unwrap().surface_size())
    })?;
    surface_blur(candle, &surface, region, origin, Rectangle::from_size(size), scale, policy)
}

fn cursor_elements<R>(candle: &Candle, renderer: &mut R, output: &Output) -> Vec<OutputRenderElement<R>>
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + Texture + Send + 'static,
{
    let mut elements = Vec::new();
    let Some(output_geo) = candle.space.output_geometry(output) else {
        return elements;
    };
    let pointer_pos = candle.pointer.current_location();
    let scale = Scale::from(output.current_scale().fractional_scale());
    let int_scale = output.current_scale().integer_scale();
    let local = pointer_pos - output_geo.loc.to_f64();

    // Drag icon follows the pointer even when the cursor itself is hidden.
    if let Some(icon) = &candle.dnd_icon {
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

    match candle.cursor.render_cursor(int_scale) {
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
            let elapsed = candle.start_time.elapsed();
            let (idx, image) = cursor.frame(elapsed);
            let hotspot = Point::<f64, Logical>::from((
                image.xhot as f64 / cursor_scale as f64,
                image.yhot as f64 / cursor_scale as f64,
            ));
            let buffer = candle.cursor.buffer(icon, cursor_scale, idx, image);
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
