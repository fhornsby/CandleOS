//! Server-side decorations: a Candle title bar with the traffic-light
//! buttons at the top right (the Candle layout, matching Candle apps), an
//! invisible resize border and a soft shadow.
//!
//! Which windows get them:
//! * Wayland windows that negotiate `server_side` through xdg-decoration
//!   (Avalonia asks for it unless the app sets `SystemDecorations` to
//!   something other than `Full`; Qt asks for it too), or that state no
//!   preference while `decorations.default = "server"`;
//! * X11 windows, unless they opt out through `_MOTIF_WM_HINTS` (apps that
//!   draw their own frame do).
//!
//! The window's position in the space stays its content position; the title
//! bar sits above it. Everything is drawn on the CPU with tiny-skia and
//! cosmic-text into memory buffers, re-rendered only when the title, size,
//! focus or hover state changes.

use std::{
    cell::RefCell,
    time::{Duration, Instant},
};

use cosmic_text::{
    Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache, Weight, Wrap,
};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            ImportMem, Renderer, Texture,
            element::{
                Kind,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
            },
        },
    },
    desktop::{Window, WindowSurface},
    reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
    utils::{Logical, Point, Rectangle, Scale, Size, Transform},
    xwayland::xwm::WmWindowType,
};
use tiny_skia::{
    Color, FillRule, Paint, PathBuilder, Pixmap, PremultipliedColorU8, Rect, Stroke, Transform as SkTransform,
};

use smithay::{
    backend::input::ButtonState,
    input::{
        Seat,
        pointer::{
            AxisFrame, ButtonEvent, CursorIcon, CursorImageStatus, GestureHoldBeginEvent,
            GestureHoldEndEvent, GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
            GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent, MotionEvent,
            PointerTarget, RelativeMotionEvent,
        },
    },
    utils::Serial,
};

use super::{WindowExt, grabs::ResizeEdge, window_state};
use crate::{
    config::TitlebarButton,
    state::{Candle, State},
};

/// Title bar height, logical pixels.
pub const TITLEBAR_HEIGHT: i32 = 38;
/// Invisible resize border around decorated windows.
pub const RESIZE_BORDER: i32 = 6;
/// Extra reach of the resize corners along the edges.
const RESIZE_CORNER: i32 = 14;
const CORNER_RADIUS: f32 = 10.0;
const BUTTON_DIAMETER: f32 = 12.0;
const BUTTON_GAP: f32 = 8.0;
const BUTTON_MARGIN: f32 = 18.0;
const TITLE_SIZE: f32 = 13.0;
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// What the pointer is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Button(TitlebarButton),
    Titlebar,
    Resize(ResizeEdge),
}

/// The 8 shadow pieces with their pixel sizes.
type ShadowBuffers = [(MemoryRenderBuffer, (i32, i32)); 8];

/// Per-window decoration state, kept in [`super::WindowState`].
#[derive(Default)]
pub struct DecorationState {
    /// Finger on the title bar, if any.
    touch: Option<TouchPress>,
    pub hover: Option<Part>,
    /// Button pressed and not yet released.
    pub pressed: Option<TitlebarButton>,
    pub last_click: Option<Instant>,
    titlebar: Option<(TitlebarKey, MemoryRenderBuffer)>,
    shadow: Option<(ShadowKey, ShadowBuffers)>,
}

impl std::fmt::Debug for DecorationState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecorationState").field("hover", &self.hover).field("pressed", &self.pressed).finish()
    }
}

// ---------------------------------------------------------------------------
// Policy and geometry
// ---------------------------------------------------------------------------

/// Whether the window is server-side decorated (regardless of fullscreen).
pub fn is_server_side(candle: &Candle, window: &Window) -> bool {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => {
            // What the client acked, so the title bar appears together with
            // the client dropping its own decorations.
            !crate::handlers::decoration::destroyed_by_client(toplevel)
                && toplevel.with_committed_state(|state| state.and_then(|s| s.decoration_mode))
                    == Some(DecorationMode::ServerSide)
        }
        WindowSurface::X11(x11) => {
            candle.config.decorations.x11
                && !x11.is_override_redirect()
                // Smithay's `is_decorated` means "draws its own decorations".
                && !x11.is_decorated()
                && !matches!(
                    x11.window_type(),
                    Some(WmWindowType::Splash | WmWindowType::Notification | WmWindowType::Tooltip)
                )
        }
    }
}

/// Whether the title bar is shown right now (not in fullscreen).
pub fn has_titlebar(candle: &Candle, window: &Window) -> bool {
    is_server_side(candle, window) && window_state(window).fullscreen_output.is_none()
}

/// Height the decorations add above the content.
pub fn top_inset(candle: &Candle, window: &Window) -> i32 {
    if has_titlebar(candle, window) { TITLEBAR_HEIGHT } else { 0 }
}

/// Content geometry plus the title bar, in global coordinates.
pub fn frame_geometry(candle: &Candle, window: &Window) -> Option<Rectangle<i32, Logical>> {
    let mut geo = candle.space.element_geometry(window)?;
    let inset = top_inset(candle, window);
    geo.loc.y -= inset;
    geo.size.h += inset;
    Some(geo)
}

/// Centres of the title bar buttons relative to the frame's top-left, in
/// configured order (left to right), right-aligned.
fn button_centers(candle: &Candle, width: f32) -> Vec<(TitlebarButton, Point<f64, Logical>)> {
    let buttons = &candle.config.decorations.buttons;
    let step = BUTTON_DIAMETER + BUTTON_GAP;
    let y = TITLEBAR_HEIGHT as f32 / 2.0;
    let last_x = width - BUTTON_MARGIN - BUTTON_DIAMETER / 2.0;
    buttons
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let x = last_x - (buttons.len() - 1 - i) as f32 * step;
            (*b, Point::from((x as f64, y as f64)))
        })
        .collect()
}

/// The decoration part under `pos` (global), if any.
pub fn hit_test(candle: &Candle, window: &Window, pos: Point<f64, Logical>) -> Option<Part> {
    if !has_titlebar(candle, window) {
        return None;
    }
    let frame = frame_geometry(candle, window)?;
    let maximized = window_state(window).maximized;
    let local = pos - frame.loc.to_f64();
    let (w, h) = (frame.size.w as f64, frame.size.h as f64);
    let inside = local.x >= 0.0 && local.y >= 0.0 && local.x < w && local.y < h;

    if !inside {
        if maximized {
            return None;
        }
        let b = RESIZE_BORDER as f64;
        if local.x < -b || local.y < -b || local.x >= w + b || local.y >= h + b {
            return None;
        }
        let c = RESIZE_CORNER as f64;
        let mut edges = ResizeEdge::empty();
        if local.x < c {
            edges |= ResizeEdge::LEFT;
        } else if local.x >= w - c {
            edges |= ResizeEdge::RIGHT;
        }
        if local.y < c {
            edges |= ResizeEdge::TOP;
        } else if local.y >= h - c {
            edges |= ResizeEdge::BOTTOM;
        }
        // Along an edge only the edge itself applies.
        if local.x >= 0.0 && local.x < w {
            edges.remove(ResizeEdge::LEFT | ResizeEdge::RIGHT);
            if local.x < c {
                edges |= ResizeEdge::LEFT;
            } else if local.x >= w - c {
                edges |= ResizeEdge::RIGHT;
            }
            if !(local.x < c || local.x >= w - c) {
                edges &= ResizeEdge::TOP | ResizeEdge::BOTTOM;
            }
        }
        if local.y >= 0.0 && local.y < h && !(local.y < c || local.y >= h - c) {
            edges &= ResizeEdge::LEFT | ResizeEdge::RIGHT;
        }
        return (!edges.is_empty()).then_some(Part::Resize(edges));
    }

    if local.y >= TITLEBAR_HEIGHT as f64 {
        return None;
    }
    let reach = BUTTON_DIAMETER as f64 / 2.0 + 3.0;
    for (button, center) in button_centers(candle, w as f32) {
        let d = local - center;
        if d.x.abs() <= reach && d.y.abs() <= reach {
            return Some(Part::Button(button));
        }
    }
    Some(Part::Titlebar)
}

/// Register a click on the title bar; true if it completes a double click.
pub fn register_click(window: &Window) -> bool {
    let mut state = window_state(window);
    let now = Instant::now();
    let double = state.decoration.last_click.is_some_and(|t| now.duration_since(t) <= DOUBLE_CLICK);
    state.decoration.last_click = if double { None } else { Some(now) };
    double
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct TitlebarKey {
    size: (i32, i32),
    scale_milli: i32,
    title: String,
    active: bool,
    hover: bool,
    pressed: Option<TitlebarButton>,
    rounded: bool,
    buttons: Vec<TitlebarButton>,
    dark: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ShadowKey {
    active: bool,
    scale: i32,
}

/// Render elements for a decorated window: title bar (topmost first) and
/// shadow pieces (to be drawn below the window).
pub struct DecorationElements<R: Renderer> {
    pub titlebar: Vec<MemoryRenderBufferRenderElement<R>>,
    pub shadow: Vec<MemoryRenderBufferRenderElement<R>>,
}

/// Build the decoration elements of `window` for an output with `scale`.
/// `content_origin` is the window geometry's top-left, output-local.
pub fn elements<R>(
    candle: &Candle,
    renderer: &mut R,
    window: &Window,
    content_origin: Point<i32, Logical>,
    scale: Scale<f64>,
    active: bool,
    alpha: f32,
) -> Option<DecorationElements<R>>
where
    R: Renderer + ImportMem,
    R::TextureId: Clone + Texture + Send + 'static,
{
    if !has_titlebar(candle, window) {
        return None;
    }
    let size = window.geometry().size;
    if size.w <= 0 {
        return None;
    }
    let maximized = window_state(window).maximized;
    let frame = Rectangle::new(
        content_origin - Point::from((0, TITLEBAR_HEIGHT)),
        Size::from((size.w, size.h + TITLEBAR_HEIGHT)),
    );
    let titlebar_logical = Rectangle::new(frame.loc, Size::from((size.w, TITLEBAR_HEIGHT)));
    let titlebar_physical = titlebar_logical.to_physical_precise_round(scale);

    let key = {
        let state = window_state(window);
        TitlebarKey {
            size: (titlebar_physical.size.w, titlebar_physical.size.h),
            scale_milli: (scale.x * 1000.0).round() as i32,
            title: window.title(),
            active,
            hover: matches!(state.decoration.hover, Some(Part::Button(_))),
            pressed: state.decoration.pressed,
            rounded: !maximized,
            buttons: candle.config.decorations.buttons.clone(),
            dark: candle.dark,
        }
    };

    let mut state = window_state(window);
    let deco = &mut state.decoration;
    if deco.titlebar.as_ref().is_none_or(|(k, _)| *k != key) {
        let pixels = draw_titlebar(candle, &key, scale.x as f32);
        let buffer = match deco.titlebar.take() {
            Some((_, mut buffer)) => {
                update_buffer(&mut buffer, &pixels, key.size);
                buffer
            }
            None => MemoryRenderBuffer::from_slice(
                pixels.data(),
                Fourcc::Abgr8888,
                key.size,
                1,
                Transform::Normal,
                None,
            ),
        };
        deco.titlebar = Some((key, buffer));
    }
    let (key, buffer) = deco.titlebar.as_ref().unwrap();
    let key_size = key.size;
    // `src` is in buffer pixels, `size` logical: the buffer was drawn at the
    // output's exact scale, so it maps 1:1 onto physical pixels.
    let titlebar = MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        titlebar_physical.loc.to_f64(),
        buffer,
        Some(alpha),
        Some(Rectangle::from_size(Size::from(key_size).to_f64())),
        Some(titlebar_logical.size),
        Kind::Unspecified,
    )
    .ok()?;

    let mut shadow = Vec::new();
    if !maximized {
        let shadow_key = ShadowKey { active, scale: scale.x.ceil() as i32 };
        if deco.shadow.as_ref().is_none_or(|(k, _)| *k != shadow_key) {
            let pieces = shadow_pieces(shadow_key);
            let buffers = pieces.each_ref().map(|(pixmap, size)| {
                (
                    MemoryRenderBuffer::from_slice(
                        pixmap.data(),
                        Fourcc::Abgr8888,
                        *size,
                        1,
                        Transform::Normal,
                        None,
                    ),
                    *size,
                )
            });
            deco.shadow = Some((shadow_key, buffers));
        }
        let (_, buffers) = deco.shadow.as_ref().unwrap();
        let params = ShadowParams::for_state(active);
        for ((buffer, buffer_size), rect) in buffers.iter().zip(shadow_layout(frame, params)) {
            if rect.size.w <= 0 || rect.size.h <= 0 {
                continue;
            }
            if let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                rect.loc.to_f64().to_physical(scale),
                buffer,
                Some(alpha),
                Some(Rectangle::from_size(Size::from(*buffer_size).to_f64())),
                Some(rect.size),
                Kind::Unspecified,
            ) {
                shadow.push(element);
            }
        }
    }
    Some(DecorationElements { titlebar: vec![titlebar], shadow })
}

fn update_buffer(buffer: &mut MemoryRenderBuffer, pixmap: &Pixmap, size: (i32, i32)) {
    // Replace the contents; a size change needs a fresh allocation.
    *buffer =
        MemoryRenderBuffer::from_slice(pixmap.data(), Fourcc::Abgr8888, size, 1, Transform::Normal, None);
}

// Title bar --------------------------------------------------------------

fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::from_rgba8(r, g, b, 255)
}

/// Title bar colours for light or dark mode.
struct TitlebarColors {
    /// Background when active, when not.
    background: (Color, Color),
    hairline: Color,
    /// Fill and rim of the buttons in a window that is not active.
    idle_button: (Color, Color),
    /// Title when active, when not.
    title: (Color, Color),
}

fn titlebar_colors(dark: bool) -> TitlebarColors {
    if dark {
        TitlebarColors {
            background: (rgb(0x30, 0x30, 0x33), rgb(0x26, 0x26, 0x29)),
            hairline: Color::from_rgba8(0, 0, 0, 0x66),
            idle_button: (rgb(0x4a, 0x4a, 0x4e), rgb(0x3e, 0x3e, 0x42)),
            title: (rgb(0xe5, 0xe5, 0xea), rgb(0x8e, 0x8e, 0x93)),
        }
    } else {
        TitlebarColors {
            background: (rgb(0xf6, 0xf6, 0xf8), rgb(0xee, 0xee, 0xf1)),
            hairline: Color::from_rgba8(0, 0, 0, 26),
            idle_button: (rgb(0xd5, 0xd5, 0xd8), rgb(0xc4, 0xc4, 0xc8)),
            title: (rgb(0x3a, 0x3a, 0x3c), rgb(0xa1, 0xa1, 0xa6)),
        }
    }
}

fn button_colors(button: TitlebarButton) -> (Color, Color, Color) {
    // (fill, rim, glyph), as the Candle apps draw them.
    match button {
        TitlebarButton::Close => (rgb(0xff, 0x5f, 0x57), rgb(0xe2, 0x46, 0x3f), rgb(0x4d, 0x00, 0x00)),
        TitlebarButton::Minimize => (rgb(0xfe, 0xbc, 0x2e), rgb(0xe1, 0xa1, 0x16), rgb(0x99, 0x57, 0x00)),
        TitlebarButton::Maximize => (rgb(0x28, 0xc8, 0x40), rgb(0x14, 0xae, 0x2a), rgb(0x00, 0x65, 0x00)),
    }
}

fn draw_titlebar(candle: &Candle, key: &TitlebarKey, scale: f32) -> Pixmap {
    let (w, h) = (key.size.0.max(1) as u32, key.size.1.max(1) as u32);
    let mut pixmap = Pixmap::new(w, h).expect("non-empty title bar");
    let s = SkTransform::from_scale(scale, scale);
    let lw = w as f32 / scale;
    let lh = h as f32 / scale;

    // Background with rounded top corners and a hairline at the bottom.
    let colors = titlebar_colors(key.dark);
    let radius = if key.rounded { CORNER_RADIUS } else { 0.0 };
    let background = if key.active { colors.background.0 } else { colors.background.1 };
    if let Some(path) = top_rounded_rect(0.0, 0.0, lw, lh, radius) {
        let mut paint = Paint::default();
        paint.set_color(background);
        paint.anti_alias = true;
        pixmap.fill_path(&path, &paint, FillRule::Winding, s, None);
    }
    {
        let mut paint = Paint::default();
        paint.set_color(colors.hairline);
        let hairline = 1.0 / scale;
        if let Some(rect) = Rect::from_xywh(0.0, lh - hairline, lw, hairline) {
            pixmap.fill_rect(rect, &paint, s, None);
        }
    }

    // Traffic lights.
    let centers = button_centers(candle, lw);
    for (button, center) in &centers {
        let (fill, rim, glyph) = button_colors(*button);
        let (mut fill, rim) = if key.active || key.hover { (fill, rim) } else { colors.idle_button };
        if key.pressed == Some(*button) {
            fill = Color::from_rgba(fill.red() * 0.82, fill.green() * 0.82, fill.blue() * 0.82, 1.0)
                .unwrap_or(fill);
        }
        let (cx, cy) = (center.x as f32, center.y as f32);
        let r = BUTTON_DIAMETER / 2.0;
        if let Some(circle) = PathBuilder::from_circle(cx, cy, r) {
            let mut paint = Paint { anti_alias: true, ..Paint::default() };
            paint.set_color(fill);
            pixmap.fill_path(&circle, &paint, FillRule::Winding, s, None);
        }
        if let Some(circle) = PathBuilder::from_circle(cx, cy, r - 0.25) {
            let mut paint = Paint { anti_alias: true, ..Paint::default() };
            paint.set_color(rim);
            let stroke = Stroke { width: 0.5, ..Stroke::default() };
            pixmap.stroke_path(&circle, &paint, &stroke, s, None);
        }
        if key.hover {
            let mut paint = Paint { anti_alias: true, ..Paint::default() };
            paint.set_color(glyph);
            let stroke = Stroke { width: 1.1, line_cap: tiny_skia::LineCap::Round, ..Stroke::default() };
            let mut pb = PathBuilder::new();
            let g = 3.0;
            match button {
                TitlebarButton::Close => {
                    pb.move_to(cx - g, cy - g);
                    pb.line_to(cx + g, cy + g);
                    pb.move_to(cx + g, cy - g);
                    pb.line_to(cx - g, cy + g);
                }
                TitlebarButton::Minimize => {
                    pb.move_to(cx - g - 0.5, cy);
                    pb.line_to(cx + g + 0.5, cy);
                }
                TitlebarButton::Maximize => {
                    pb.move_to(cx - g - 0.5, cy);
                    pb.line_to(cx + g + 0.5, cy);
                    pb.move_to(cx, cy - g - 0.5);
                    pb.line_to(cx, cy + g + 0.5);
                }
            }
            if let Some(path) = pb.finish() {
                pixmap.stroke_path(&path, &paint, &stroke, s, None);
            }
        }
    }

    // Title, centred on the bar but kept clear of the buttons.
    let reserved = centers.first().map(|(_, c)| lw - c.x as f32 + BUTTON_DIAMETER).unwrap_or(BUTTON_MARGIN);
    let max_width = (lw - 2.0 * reserved).max(0.0);
    if max_width > 20.0 && !key.title.is_empty() {
        let color = if key.active { colors.title.0 } else { colors.title.1 };
        draw_text(&mut pixmap, &key.title, max_width, lw, lh, scale, color);
    }
    pixmap
}

fn top_rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let mut pb = PathBuilder::new();
    let r = r.min(w / 2.0).min(h);
    // Cubic approximation of a quarter circle.
    let k = 0.552_284_8 * r;
    pb.move_to(x, y + h);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h);
    pb.close();
    pb.finish()
}

thread_local! {
    static FONTS: RefCell<Option<(FontSystem, SwashCache)>> = const { RefCell::new(None) };
}

/// Font discovery scans every installed font; done on a thread at startup
/// so that the first title bar does not stall the compositor.
static FONT_PRELOAD: std::sync::Mutex<Option<std::thread::JoinHandle<FontSystem>>> =
    std::sync::Mutex::new(None);

pub fn preload_fonts() {
    if let Ok(handle) = std::thread::Builder::new().name("font-scan".into()).spawn(FontSystem::new) {
        *FONT_PRELOAD.lock().unwrap() = Some(handle);
    }
}

fn font_system() -> FontSystem {
    FONT_PRELOAD.lock().unwrap().take().and_then(|handle| handle.join().ok()).unwrap_or_else(FontSystem::new)
}

fn draw_text(pixmap: &mut Pixmap, text: &str, max_width: f32, lw: f32, lh: f32, scale: f32, color: Color) {
    draw_label(
        pixmap,
        scale,
        &Label {
            text,
            size: TITLE_SIZE,
            weight: Weight::SEMIBOLD,
            color,
            max_width,
            x: lw / 2.0,
            center_y: lh / 2.0,
            centered: true,
        },
    );
}

/// A single line of text to draw into a pixmap (logical coordinates).
pub(super) struct Label<'a> {
    pub text: &'a str,
    pub size: f32,
    pub weight: Weight,
    pub color: Color,
    /// Longer text is shortened with an ellipsis.
    pub max_width: f32,
    /// Left edge, or the centre when `centered`.
    pub x: f32,
    pub center_y: f32,
    pub centered: bool,
}

/// Draw a line of Inter text, shaped and rasterised by cosmic-text.
pub(super) fn draw_label(pixmap: &mut Pixmap, scale: f32, label: &Label<'_>) {
    FONTS.with_borrow_mut(|fonts| {
        let (font_system, cache) = fonts.get_or_insert_with(|| (font_system(), SwashCache::new()));
        // cosmic-text panics shaping text without any font at all; draw
        // none rather than lose the session (font-less VMs, bare installs).
        if font_system.db().is_empty() {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                tracing::warn!("No fonts are installed; window titles and labels are left blank")
            });
            return;
        }
        let line_height = label.size * 1.3 * scale;
        let metrics = Metrics::new(label.size * scale, line_height);
        let attrs = Attrs::new().family(Family::Name("Inter")).weight(label.weight);
        let mut buffer = Buffer::new(font_system, metrics);
        buffer.set_wrap(font_system, Wrap::None);
        buffer.set_size(font_system, None, None);

        let measure = |buffer: &mut Buffer, font_system: &mut FontSystem, s: &str| {
            buffer.set_text(font_system, s, &attrs, Shaping::Advanced, None);
            buffer.shape_until_scroll(font_system, false);
            buffer.layout_runs().map(|run| run.line_w).fold(0.0, f32::max)
        };
        let max_px = label.max_width * scale;
        let mut width = measure(&mut buffer, font_system, label.text);
        if width > max_px {
            // Shorten with an ellipsis until it fits.
            let chars: Vec<char> = label.text.chars().collect();
            let (mut lo, mut hi) = (0usize, chars.len());
            while lo < hi {
                let mid = (lo + hi).div_ceil(2);
                let candidate: String = chars[..mid].iter().collect::<String>().trim_end().to_owned() + "…";
                if measure(&mut buffer, font_system, &candidate) <= max_px {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            let shown = chars[..lo].iter().collect::<String>().trim_end().to_owned() + "…";
            width = measure(&mut buffer, font_system, &shown);
        }

        let x0 = if label.centered { label.x * scale - width / 2.0 } else { label.x * scale }.round() as i32;
        let y0 = (label.center_y * scale - line_height / 2.0).round() as i32;
        let (pw, ph) = (pixmap.width() as i32, pixmap.height() as i32);
        let color = label.color;
        let base = TextColor::rgba(
            (color.red() * 255.0) as u8,
            (color.green() * 255.0) as u8,
            (color.blue() * 255.0) as u8,
            255,
        );
        let pixels = pixmap.pixels_mut();
        buffer.draw(font_system, cache, base, |x, y, w, h, c| {
            let a = c.a() as u32;
            if a == 0 {
                return;
            }
            for dy in 0..h as i32 {
                for dx in 0..w as i32 {
                    let (px, py) = (x0 + x + dx, y0 + y + dy);
                    if px < 0 || py < 0 || px >= pw || py >= ph {
                        continue;
                    }
                    let dst = &mut pixels[(py * pw + px) as usize];
                    // Source-over in premultiplied space.
                    let inv = 255 - a;
                    let blend = |s: u8, d: u8| ((s as u32 * a + d as u32 * inv) / 255) as u8;
                    let alpha = (a + dst.alpha() as u32 * inv / 255).min(255) as u8;
                    if let Some(p) = PremultipliedColorU8::from_rgba(
                        blend(c.r(), dst.red()).min(alpha),
                        blend(c.g(), dst.green()).min(alpha),
                        blend(c.b(), dst.blue()).min(alpha),
                        alpha,
                    ) {
                        *dst = p;
                    }
                }
            }
        });
    });
}

// Shadow ------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct ShadowParams {
    /// Blur reach outside the frame (logical px).
    extent: i32,
    offset_y: i32,
    sigma: f32,
    alpha: f32,
}

impl ShadowParams {
    fn for_state(active: bool) -> Self {
        if active {
            Self { extent: 36, offset_y: 10, sigma: 12.0, alpha: 0.30 }
        } else {
            Self { extent: 24, offset_y: 5, sigma: 8.0, alpha: 0.18 }
        }
    }
}

/// Complementary error function (Abramowitz and Stegun 7.1.26).
fn erfc(x: f32) -> f32 {
    let z = x.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * z);
    let y = t
        * (0.254_829_6 + t * (-0.284_496_7 + t * (1.421_413_7 + t * (-1.453_152 + t * 1.061_405_4))))
        * (-z * z).exp();
    if x >= 0.0 { y } else { 2.0 - y }
}

/// Shadow alpha at `p` for a rounded rectangle whose top-left corner region
/// is at the origin and that extends far towards +x/+y.
fn corner_alpha(p: (f32, f32), params: ShadowParams) -> f32 {
    let r = CORNER_RADIUS;
    // Signed distance to the rounded corner.
    let qx = r - p.0;
    let qy = r - p.1;
    let d = if qx > 0.0 && qy > 0.0 { (qx * qx + qy * qy).sqrt() - r } else { qx.max(qy) - r };
    params.alpha * 0.5 * erfc(d / (params.sigma * std::f32::consts::SQRT_2))
}

/// Pixel pieces: 4 corners (TL, TR, BL, BR), then edges (top, bottom,
/// left, right) as 1-pixel strips that get stretched.
fn shadow_pieces(key: ShadowKey) -> [(Pixmap, (i32, i32)); 8] {
    let params = ShadowParams::for_state(key.active);
    let s = key.scale as f32;
    let tile = ((params.extent as f32 + CORNER_RADIUS) * s).round() as u32;
    let e = params.extent as f32;
    let corner = |flip_x: bool, flip_y: bool| {
        let mut pixmap = Pixmap::new(tile, tile).unwrap();
        let w = pixmap.width();
        for (i, px) in pixmap.pixels_mut().iter_mut().enumerate() {
            let (x, y) = ((i as u32 % w) as f32 + 0.5, (i as u32 / w) as f32 + 0.5);
            let (mut lx, mut ly) = (x / s - e, y / s - e);
            if flip_x {
                lx = (tile as f32 / s) - x / s - e;
            }
            if flip_y {
                ly = (tile as f32 / s) - y / s - e;
            }
            let a = (corner_alpha((lx, ly), params) * 255.0).round() as u8;
            *px = PremultipliedColorU8::from_rgba(0, 0, 0, a).unwrap();
        }
        (pixmap, (tile as i32, tile as i32))
    };
    let edge = |horizontal: bool, flip: bool| {
        let (w, h) = if horizontal { (1, tile) } else { (tile, 1) };
        let mut pixmap = Pixmap::new(w, h).unwrap();
        for (i, px) in pixmap.pixels_mut().iter_mut().enumerate() {
            let t = i as f32 + 0.5;
            let mut d = t / s - e;
            if flip {
                d = tile as f32 / s - t / s - e;
            }
            // Distance outside a straight edge.
            let a = params.alpha * 0.5 * erfc(-d / (params.sigma * std::f32::consts::SQRT_2));
            *px = PremultipliedColorU8::from_rgba(0, 0, 0, (a * 255.0).round() as u8).unwrap();
        }
        (pixmap, (w as i32, h as i32))
    };
    [
        corner(false, false),
        corner(true, false),
        corner(false, true),
        corner(true, true),
        edge(true, false),
        edge(true, true),
        edge(false, false),
        edge(false, true),
    ]
}

/// Where the 8 shadow pieces go around `frame` (same order as
/// [`shadow_pieces`]).
fn shadow_layout(frame: Rectangle<i32, Logical>, params: ShadowParams) -> [Rectangle<i32, Logical>; 8] {
    let e = params.extent;
    let t = e + CORNER_RADIUS as i32;
    let mut f = frame;
    f.loc.y += params.offset_y;
    let (x0, y0) = (f.loc.x - e, f.loc.y - e);
    let (x1, y1) = (f.loc.x + f.size.w + e - t, f.loc.y + f.size.h + e - t);
    let inner_w = (x1 - (x0 + t)).max(0);
    let inner_h = (y1 - (y0 + t)).max(0);
    let r = |x: i32, y: i32, w: i32, h: i32| Rectangle::new(Point::from((x, y)), Size::from((w, h)));
    [
        r(x0, y0, t, t),
        r(x1, y0, t, t),
        r(x0, y1, t, t),
        r(x1, y1, t, t),
        r(x0 + t, y0, inner_w, t),
        r(x0 + t, y1, inner_w, t),
        r(x0, y0 + t, t, inner_h),
        r(x1, y0 + t, t, inner_h),
    ]
}

// ---------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------

/// Pointer focus on a window's decorations. Smithay delivers enter, motion,
/// button and leave events here like for any surface, which keeps grabs and
/// focus handling uniform.
#[derive(Debug, Clone, PartialEq)]
pub struct DecorationTarget(pub Window);

impl smithay::utils::IsAlive for DecorationTarget {
    fn alive(&self) -> bool {
        self.0.alive()
    }
}

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;

fn cursor_for(part: Option<Part>) -> CursorIcon {
    match part {
        Some(Part::Resize(edges)) => {
            let top = edges.contains(ResizeEdge::TOP);
            let bottom = edges.contains(ResizeEdge::BOTTOM);
            let left = edges.contains(ResizeEdge::LEFT);
            let right = edges.contains(ResizeEdge::RIGHT);
            match (top, bottom, left, right) {
                (true, _, true, _) => CursorIcon::NwResize,
                (true, _, _, true) => CursorIcon::NeResize,
                (_, true, true, _) => CursorIcon::SwResize,
                (_, true, _, true) => CursorIcon::SeResize,
                (true, ..) => CursorIcon::NResize,
                (_, true, ..) => CursorIcon::SResize,
                (_, _, true, _) => CursorIcon::WResize,
                _ => CursorIcon::EResize,
            }
        }
        _ => CursorIcon::Default,
    }
}

impl DecorationTarget {
    /// `local` is relative to the frame's top-left (Smithay passes focus
    /// coordinates relative to the origin `surface_under` reported).
    fn update_hover(&self, state: &mut State, local: Point<f64, Logical>) {
        let Some(frame) = frame_geometry(&state.candle, &self.0) else {
            return;
        };
        let part = hit_test(&state.candle, &self.0, frame.loc.to_f64() + local);
        let changed = {
            let mut window_state = window_state(&self.0);
            let changed = window_state.decoration.hover != part;
            window_state.decoration.hover = part;
            changed
        };
        state.candle.cursor.set_status(CursorImageStatus::Named(cursor_for(part)));
        if changed {
            state.candle.queue_redraw_all();
        }
    }
}

impl PointerTarget<State> for DecorationTarget {
    fn enter(&self, _seat: &Seat<State>, data: &mut State, event: &MotionEvent) {
        self.update_hover(data, event.location);
    }

    fn motion(&self, _seat: &Seat<State>, data: &mut State, event: &MotionEvent) {
        self.update_hover(data, event.location);
    }

    fn relative_motion(&self, _seat: &Seat<State>, _data: &mut State, _event: &RelativeMotionEvent) {}

    fn button(&self, seat: &Seat<State>, data: &mut State, event: &ButtonEvent) {
        if event.button == BTN_RIGHT && event.state == ButtonState::Pressed {
            let hover = window_state(&self.0).decoration.hover;
            if matches!(hover, Some(Part::Titlebar | Part::Button(_))) {
                let window = self.0.clone();
                // The pointer is locked while it dispatches this event; read
                // its position afterwards.
                data.candle.loop_handle.insert_idle(move |state| {
                    let at = state.candle.pointer.current_location();
                    super::window_menu::open(state, &window, at);
                });
            }
            return;
        }
        if event.button != BTN_LEFT {
            return;
        }
        let window = self.0.clone();
        let hover = window_state(&window).decoration.hover;
        let seat = seat.clone();
        let serial = event.serial;
        // Grabs and window state changes must not happen while the pointer
        // is dispatching this event; run them right after.
        let handle = data.candle.loop_handle.clone();
        match (event.state, hover) {
            (ButtonState::Pressed, Some(Part::Button(button))) => {
                window_state(&window).decoration.pressed = Some(button);
                data.candle.queue_redraw_all();
            }
            (ButtonState::Pressed, Some(Part::Titlebar)) => {
                if register_click(&window) {
                    handle.insert_idle(move |state| super::toggle_maximized(&mut state.candle, &window));
                } else {
                    handle.insert_idle(move |state| super::grabs::start_move(state, &seat, &window, serial));
                }
            }
            (ButtonState::Pressed, Some(Part::Resize(edges))) => {
                handle.insert_idle(move |state| {
                    super::grabs::start_resize(state, &seat, &window, edges, serial)
                });
            }
            (ButtonState::Released, _) => {
                let pressed = window_state(&window).decoration.pressed.take();
                if let Some(button) = pressed {
                    data.candle.queue_redraw_all();
                    if hover == Some(Part::Button(button)) {
                        handle.insert_idle(move |state| run_button(&mut state.candle, &window, button));
                    }
                }
            }
            _ => {}
        }
    }

    fn axis(&self, _seat: &Seat<State>, _data: &mut State, _frame: AxisFrame) {}

    fn frame(&self, _seat: &Seat<State>, _data: &mut State) {}

    fn leave(
        &self,
        _seat: &Seat<State>,
        data: &mut State,
        _serial: Serial,
        _time: smithay::backend::input::InputTime,
    ) {
        {
            let mut state = window_state(&self.0);
            state.decoration.hover = None;
            state.decoration.pressed = None;
        }
        data.candle.queue_redraw_all();
    }

    fn gesture_swipe_begin(&self, _: &Seat<State>, _: &mut State, _: &GestureSwipeBeginEvent) {}
    fn gesture_swipe_update(&self, _: &Seat<State>, _: &mut State, _: &GestureSwipeUpdateEvent) {}
    fn gesture_swipe_end(&self, _: &Seat<State>, _: &mut State, _: &GestureSwipeEndEvent) {}
    fn gesture_pinch_begin(&self, _: &Seat<State>, _: &mut State, _: &GesturePinchBeginEvent) {}
    fn gesture_pinch_update(&self, _: &Seat<State>, _: &mut State, _: &GesturePinchUpdateEvent) {}
    fn gesture_pinch_end(&self, _: &Seat<State>, _: &mut State, _: &GesturePinchEndEvent) {}
    fn gesture_hold_begin(&self, _: &Seat<State>, _: &mut State, _: &GestureHoldBeginEvent) {}
    fn gesture_hold_end(&self, _: &Seat<State>, _: &mut State, _: &GestureHoldEndEvent) {}
}

// ---------------------------------------------------------------------------
// Touch
// ---------------------------------------------------------------------------

/// Distance a finger may move before a press on the title bar becomes a drag.
const TOUCH_SLOP: f64 = 8.0;
/// Holding this long without moving opens the window menu.
const LONG_PRESS: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
struct TouchPress {
    slot: smithay::backend::input::TouchSlot,
    part: Part,
    start: Point<f64, Logical>,
    last: Point<f64, Logical>,
    serial: Serial,
    /// Dragging (or the long press fired): no tap any more.
    done: bool,
    id: u64,
}

fn next_press_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn run_button(candle: &mut Candle, window: &Window, button: TitlebarButton) {
    match button {
        TitlebarButton::Close => window.close(),
        TitlebarButton::Minimize => super::minimize(candle, window),
        TitlebarButton::Maximize => super::toggle_maximized(candle, window),
    }
}

impl smithay::input::touch::TouchTarget<State> for DecorationTarget {
    fn down(&self, seat: &Seat<State>, data: &mut State, event: &smithay::input::touch::DownEvent) {
        let Some(frame) = frame_geometry(&data.candle, &self.0) else {
            return;
        };
        let global = frame.loc.to_f64() + event.location;
        let Some(part) = hit_test(&data.candle, &self.0, global) else {
            return;
        };
        let window = self.0.clone();
        let handle = data.candle.loop_handle.clone();
        let press = TouchPress {
            slot: event.slot,
            part,
            start: global,
            last: global,
            serial: event.serial,
            done: false,
            id: next_press_id(),
        };
        match part {
            Part::Button(button) => {
                window_state(&window).decoration.pressed = Some(button);
                window_state(&window).decoration.touch = Some(press);
                data.candle.queue_redraw_all();
            }
            Part::Titlebar => {
                if register_click(&window) {
                    handle.insert_idle(move |state| super::toggle_maximized(&mut state.candle, &window));
                    return;
                }
                let id = press.id;
                window_state(&window).decoration.touch = Some(press);
                // Long press: the window menu, unless the finger moved.
                let timer = smithay::reexports::calloop::timer::Timer::from_duration(LONG_PRESS);
                let _ = handle.insert_source(timer, move |_, _, state| {
                    let at = {
                        let mut ws = window_state(&window);
                        match ws.decoration.touch.as_mut() {
                            Some(p) if p.id == id && !p.done => {
                                p.done = true;
                                Some(p.last)
                            }
                            _ => None,
                        }
                    };
                    if let Some(at) = at {
                        super::window_menu::open(state, &window, at);
                    }
                    smithay::reexports::calloop::timer::TimeoutAction::Drop
                });
            }
            Part::Resize(edges) => {
                let seat = seat.clone();
                let serial = event.serial;
                handle.insert_idle(move |state| {
                    super::grabs::start_resize(state, &seat, &window, edges, serial)
                });
            }
        }
    }

    fn up(&self, _seat: &Seat<State>, data: &mut State, event: &smithay::input::touch::UpEvent) {
        let press = {
            let mut state = window_state(&self.0);
            match &state.decoration.touch {
                Some(p) if p.slot == event.slot => {
                    state.decoration.pressed = None;
                    state.decoration.touch.take()
                }
                _ => None,
            }
        };
        let Some(press) = press else {
            return;
        };
        data.candle.queue_redraw_all();
        if let Part::Button(button) = press.part
            && hit_test(&data.candle, &self.0, press.last) == Some(Part::Button(button))
        {
            let window = self.0.clone();
            data.candle.loop_handle.insert_idle(move |state| run_button(&mut state.candle, &window, button));
        }
    }

    fn motion(&self, seat: &Seat<State>, data: &mut State, event: &smithay::input::touch::MotionEvent) {
        let Some(frame) = frame_geometry(&data.candle, &self.0) else {
            return;
        };
        let global = frame.loc.to_f64() + event.location;
        let start_move = {
            let mut state = window_state(&self.0);
            let Some(press) = state.decoration.touch.as_mut().filter(|p| p.slot == event.slot) else {
                return;
            };
            press.last = global;
            let d = global - press.start;
            let far = (d.x * d.x + d.y * d.y).sqrt() > TOUCH_SLOP;
            if press.part == Part::Titlebar && !press.done && far {
                press.done = true;
                Some(press.serial)
            } else {
                None
            }
        };
        if let Some(serial) = start_move {
            let window = self.0.clone();
            let seat = seat.clone();
            data.candle
                .loop_handle
                .insert_idle(move |state| super::grabs::start_move(state, &seat, &window, serial));
        }
    }

    fn frame(&self, _seat: &Seat<State>, _data: &mut State, _marker: smithay::input::touch::FrameMarker) {}

    fn cancel(&self, _seat: &Seat<State>, data: &mut State, _marker: smithay::input::touch::FrameMarker) {
        let mut state = window_state(&self.0);
        state.decoration.touch = None;
        state.decoration.pressed = None;
        drop(state);
        data.candle.queue_redraw_all();
    }

    fn shape(&self, _: &Seat<State>, _: &mut State, _: &smithay::input::touch::ShapeEvent) {}

    fn orientation(&self, _: &Seat<State>, _: &mut State, _: &smithay::input::touch::OrientationEvent) {}

    fn last_frame(&self, _: &Seat<State>, _: &mut State) -> Option<smithay::input::touch::FrameMarker> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A system without any fonts (a bare VM) gets labels without text
    /// rather than a compositor that panics on its first title bar.
    #[test]
    fn no_fonts_installed() {
        let empty = FontSystem::new_with_locale_and_db("en-US".into(), cosmic_text::fontdb::Database::new());
        FONTS.with_borrow_mut(|fonts| *fonts = Some((empty, SwashCache::new())));
        let mut pixmap = Pixmap::new(200, 40).unwrap();
        draw_text(&mut pixmap, "Untitled window", 180.0, 200.0, 40.0, 1.0, Color::BLACK);
        assert!(pixmap.pixels().iter().all(|p| p.alpha() == 0));
    }
}
