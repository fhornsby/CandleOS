//! The Alt+Tab switcher: live thumbnails of the windows, most recently
//! used first, in a card in the middle of the screen.
//!
//! Alt+Tab opens it on the next window; Tab and Shift+Tab (or the arrow
//! keys) move along while Alt is held; letting go of Alt switches to the
//! selected window, Escape closes it without switching.

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            ImportAll, ImportMem, Renderer, Texture,
            element::{
                AsRenderElements, Kind,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                surface::WaylandSurfaceRenderElement,
                utils::{Relocate, RelocateRenderElement, RescaleRenderElement},
            },
        },
    },
    desktop::Window,
    output::Output,
    utils::{IsAlive, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
};
use tiny_skia::{Color, FillRule, Paint, Pixmap, Stroke, Transform as SkTransform};

use super::{
    WindowExt,
    decorations::{Label, draw_label},
};
use crate::state::Candle;

/// A thumbnail cell: the picture, and the title under it.
const THUMB_W: i32 = 220;
const THUMB_H: i32 = 140;
const LABEL_H: i32 = 30;
pub(super) const GAP: i32 = 14;
pub(super) const PAD: i32 = 18;
const RADIUS: f32 = 18.0;

/// The thumbnail size at full scale.
pub(super) const THUMB: (i32, i32) = (THUMB_W, THUMB_H);

pub type ThumbnailElement<R> = RelocateRenderElement<RescaleRenderElement<WaylandSurfaceRenderElement<R>>>;

pub struct Switcher {
    pub windows: Vec<Window>,
    pub selected: usize,
    output: Output,
    cache: Option<(CacheKey, MemoryRenderBuffer)>,
}

/// What a card of thumbnails looks like, to redraw it only when that changes.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct CacheKey {
    /// The card's size in physical pixels.
    pub size: (i32, i32),
    pub scale_milli: i32,
    pub thumb: (i32, i32),
    pub selected: Option<usize>,
    pub titles: Vec<String>,
    pub dark: bool,
}

/// Windows that can be switched to, most recently used first.
pub(super) fn candidates(candle: &Candle) -> Vec<Window> {
    let mut windows: Vec<Window> = candle
        .space
        .elements()
        .rev()
        .filter(|w| !w.is_x11() || w.x11_surface().is_some_and(|x| !x.is_override_redirect()))
        .cloned()
        .collect();
    windows.extend(candle.minimized_windows.iter().cloned());
    windows
}

/// Alt+Tab (or Alt+Shift+Tab): open on the next (previous) window, or
/// move along when already open.
pub fn advance(candle: &mut Candle, forward: bool) {
    if let Some(switcher) = &mut candle.switcher {
        let n = switcher.windows.len();
        switcher.selected =
            if forward { (switcher.selected + 1) % n } else { (switcher.selected + n - 1) % n };
    } else {
        let windows = candidates(candle);
        if windows.len() < 2 {
            return;
        }
        let Some(output) = candle.active_output() else {
            return;
        };
        let selected = if forward { 1 } else { windows.len() - 1 };
        candle.switcher = Some(Switcher { windows, selected, output, cache: None });
    }
    candle.queue_redraw_all();
}

/// Switch to the selected window and close.
pub fn commit(candle: &mut Candle) {
    let Some(switcher) = candle.switcher.take() else {
        return;
    };
    if let Some(window) = switcher.windows.get(switcher.selected).filter(|w| w.alive()).cloned() {
        super::activate_window(candle, &window);
    }
    candle.queue_redraw_all();
}

pub fn cancel(candle: &mut Candle) {
    if candle.switcher.take().is_some() {
        candle.queue_redraw_all();
    }
}

impl Switcher {
    /// The card and the cells, in logical coordinates relative to the output.
    fn layout(
        &self,
        output_size: Size<i32, Logical>,
    ) -> (Rectangle<i32, Logical>, Vec<Rectangle<i32, Logical>>) {
        let n = self.windows.len() as i32;
        let thumb = Size::from(THUMB);
        let max_cols = ((output_size.w - 2 * PAD - 80 + GAP) / (thumb.w + GAP)).max(1);
        let (size, cells) = grid(n, n.min(max_cols), thumb);
        let card_size = size + Size::from((2 * PAD, 2 * PAD));
        let card = Rectangle::new(
            Point::from(((output_size.w - card_size.w) / 2, (output_size.h - card_size.h) / 2)),
            card_size,
        );
        let offset = card.loc + Point::from((PAD, PAD));
        (card, cells.into_iter().map(|c| Rectangle::new(c.loc + offset, c.size)).collect())
    }
}

/// `n` cells for thumbnails of size `thumb` with their titles, in rows of
/// `cols`, the last row centred: the grid's size and the cells within it.
pub(super) fn grid(
    n: i32,
    cols: i32,
    thumb: Size<i32, Logical>,
) -> (Size<i32, Logical>, Vec<Rectangle<i32, Logical>>) {
    let cols = cols.clamp(1, n.max(1));
    let cell = Size::from((thumb.w, thumb.h + LABEL_H));
    let rows = (n + cols - 1) / cols;
    let size = Size::from((cols * cell.w + (cols - 1) * GAP, rows * cell.h + (rows - 1).max(0) * GAP));
    let cells = (0..n)
        .map(|i| {
            let (row, col) = (i / cols, i % cols);
            let in_row = if row == rows - 1 { n - row * cols } else { cols };
            let offset = (cols - in_row) * (cell.w + GAP) / 2;
            Rectangle::new(Point::from((offset + col * (cell.w + GAP), row * (cell.h + GAP))), cell)
        })
        .collect();
    (size, cells)
}

/// The card's area on its output, for blurring behind it.
pub fn card_area(candle: &Candle, output: &Output) -> Option<Rectangle<i32, Logical>> {
    let switcher = candle.switcher.as_ref().filter(|s| s.output == *output)?;
    let size = candle.space.output_geometry(output)?.size;
    Some(switcher.layout(size).0)
}

/// Thumbnails (on top) and the card (below them), for `output`.
pub fn elements<R>(
    candle: &mut Candle,
    renderer: &mut R,
    output: &Output,
    scale: Scale<f64>,
) -> Option<(Vec<ThumbnailElement<R>>, MemoryRenderBufferRenderElement<R>)>
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + Texture + Send + 'static,
{
    let output_size = candle.space.output_geometry(output)?.size;
    let dark = candle.dark;
    let switcher = candle.switcher.as_mut().filter(|s| s.output == *output)?;
    switcher.windows.retain(|w| w.alive());
    if switcher.windows.is_empty() {
        return None;
    }
    switcher.selected = switcher.selected.min(switcher.windows.len() - 1);
    let (card, cells) = switcher.layout(output_size);

    let thumb = Size::from(THUMB);
    let mut thumbnails = Vec::new();
    for (window, cell) in switcher.windows.iter().zip(&cells) {
        thumbnails.extend(thumbnail(window, renderer, cell.loc, thumb, scale));
    }
    let titles = switcher.windows.iter().map(title).collect();
    let card_element = card_element(
        &mut switcher.cache,
        renderer,
        card,
        &cells,
        thumb,
        Some(switcher.selected),
        titles,
        dark,
        scale,
    )?;
    Some((thumbnails, card_element))
}

/// A live picture of `window`, shrunk to fit `thumb` and centred in the
/// thumbnail at `loc` (relative to the output).
pub(super) fn thumbnail<R>(
    window: &Window,
    renderer: &mut R,
    loc: Point<i32, Logical>,
    thumb: Size<i32, Logical>,
    scale: Scale<f64>,
) -> Vec<ThumbnailElement<R>>
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + Texture + Send + 'static,
{
    let geometry = window.geometry();
    if geometry.size.w <= 0 || geometry.size.h <= 0 {
        return Vec::new();
    }
    let fit = (thumb.w as f64 / geometry.size.w as f64).min(thumb.h as f64 / geometry.size.h as f64).min(1.0);
    let shown = geometry.size.to_f64().upscale(fit);
    let thumb_loc =
        loc.to_f64() + Point::from(((thumb.w as f64 - shown.w) / 2.0, (thumb.h as f64 - shown.h) / 2.0));
    let target: Point<i32, Physical> = thumb_loc.to_physical(scale).to_i32_round();
    // Render at the origin, shrink around it, then move into the cell.
    let origin: Point<i32, Physical> = (Point::from((0, 0)) - geometry.loc).to_physical_precise_round(scale);
    let elements: Vec<WaylandSurfaceRenderElement<R>> =
        AsRenderElements::<R>::render_elements(window, renderer, origin, scale, 1.0);
    elements
        .into_iter()
        .map(|element| {
            RelocateRenderElement::from_element(
                RescaleRenderElement::from_element(element, Point::from((0, 0)), fit),
                target,
                Relocate::Relative,
            )
        })
        .collect()
}

/// The card behind the thumbnails, with their titles and the selection,
/// drawn again only when it changes (`cache`). `card` and `cells` are
/// relative to the output.
#[allow(clippy::too_many_arguments)]
pub(super) fn card_element<R>(
    cache: &mut Option<(CacheKey, MemoryRenderBuffer)>,
    renderer: &mut R,
    card: Rectangle<i32, Logical>,
    cells: &[Rectangle<i32, Logical>],
    thumb: Size<i32, Logical>,
    selected: Option<usize>,
    titles: Vec<String>,
    dark: bool,
    scale: Scale<f64>,
) -> Option<MemoryRenderBufferRenderElement<R>>
where
    R: Renderer + ImportMem,
    R::TextureId: Clone + Texture + Send + 'static,
{
    let physical = card.to_physical_precise_round(scale);
    let key = CacheKey {
        size: (physical.size.w, physical.size.h),
        scale_milli: (scale.x * 1000.0).round() as i32,
        thumb: (thumb.w, thumb.h),
        selected,
        titles,
        dark,
    };
    if cache.as_ref().is_none_or(|(k, _)| *k != key) {
        let local_cells: Vec<Rectangle<i32, Logical>> =
            cells.iter().map(|c| Rectangle::new(c.loc - card.loc, c.size)).collect();
        let pixmap = draw_card(&key, &local_cells, scale.x as f32);
        let buffer = MemoryRenderBuffer::from_slice(
            pixmap.data(),
            Fourcc::Abgr8888,
            key.size,
            1,
            Transform::Normal,
            None,
        );
        *cache = Some((key, buffer));
    }
    let (key, buffer) = cache.as_ref()?;
    MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        physical.loc.to_f64(),
        buffer,
        None,
        Some(Rectangle::from_size(Size::from(key.size).to_f64())),
        Some(card.size),
        Kind::Unspecified,
    )
    .ok()
}

pub(super) fn title(window: &Window) -> String {
    let title = window.title();
    if title.is_empty() { window.app_id() } else { title }
}

fn draw_card(key: &CacheKey, cells: &[Rectangle<i32, Logical>], scale: f32) -> Pixmap {
    let (w, h) = (key.size.0.max(1) as u32, key.size.1.max(1) as u32);
    let mut pixmap = Pixmap::new(w, h).expect("non-empty switcher");
    draw_background(&mut pixmap, scale, key.dark);
    draw_cells(&mut pixmap, scale, key, cells);
    pixmap
}

/// The card itself: translucent (blurred behind), rounded, with a hairline.
pub(super) fn draw_background(pixmap: &mut Pixmap, scale: f32, dark: bool) {
    let s = SkTransform::from_scale(scale, scale);
    let (lw, lh) = (pixmap.width() as f32 / scale, pixmap.height() as f32 / scale);
    let rect = super::window_menu::rounded_rect;
    if let Some(path) = rect(0.5, 0.5, lw - 1.0, lh - 1.0, RADIUS) {
        let mut paint = Paint { anti_alias: true, ..Paint::default() };
        paint.set_color(if dark {
            Color::from_rgba8(0x26, 0x26, 0x29, 0xd8)
        } else {
            Color::from_rgba8(0xf6, 0xf6, 0xf8, 0xd0)
        });
        pixmap.fill_path(&path, &paint, FillRule::Winding, s, None);
        paint.set_color(if dark {
            Color::from_rgba8(0xff, 0xff, 0xff, 0x26)
        } else {
            Color::from_rgba8(0, 0, 0, 0x22)
        });
        pixmap.stroke_path(&path, &paint, &Stroke { width: 1.0 / scale, ..Stroke::default() }, s, None);
    }
}

/// The selection and the titles under the thumbnails, at `cells` (relative
/// to the card).
pub(super) fn draw_cells(pixmap: &mut Pixmap, scale: f32, key: &CacheKey, cells: &[Rectangle<i32, Logical>]) {
    let (thumb_w, thumb_h) = key.thumb;
    let s = SkTransform::from_scale(scale, scale);
    let rect = super::window_menu::rounded_rect;
    for (i, cell) in cells.iter().enumerate() {
        let (x, y) = (cell.loc.x as f32, cell.loc.y as f32);
        if key.selected == Some(i)
            && let Some(path) =
                rect(x - 6.0, y - 6.0, thumb_w as f32 + 12.0, (thumb_h + LABEL_H) as f32 + 8.0, 12.0)
        {
            let mut paint = Paint { anti_alias: true, ..Paint::default() };
            paint.set_color(if key.dark {
                Color::from_rgba8(0xff, 0xff, 0xff, 0x1c)
            } else {
                Color::from_rgba8(0, 0, 0, 0x12)
            });
            pixmap.fill_path(&path, &paint, FillRule::Winding, s, None);
            paint.set_color(Color::from_rgba8(0x0a, 0x84, 0xff, 0xff));
            pixmap.stroke_path(&path, &paint, &Stroke { width: 2.5, ..Stroke::default() }, s, None);
        }
        let color = if key.dark {
            Color::from_rgba8(0xf5, 0xf5, 0xf7, 0xff)
        } else {
            Color::from_rgba8(0x1d, 0x1d, 0x1f, 0xff)
        };
        draw_label(
            pixmap,
            scale,
            &Label {
                text: &key.titles[i],
                size: 12.5,
                weight: if key.selected == Some(i) {
                    cosmic_text::Weight::SEMIBOLD
                } else {
                    cosmic_text::Weight::NORMAL
                },
                color,
                max_width: thumb_w as f32 - 8.0,
                x: x + thumb_w as f32 / 2.0,
                center_y: y + thumb_h as f32 + LABEL_H as f32 / 2.0 + 2.0,
                centered: true,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_centres_the_last_row() {
        let thumb = Size::from((100, 60));
        let (size, cells) = grid(5, 3, thumb);
        let cell_h = 60 + LABEL_H;
        assert_eq!(size, Size::from((3 * 100 + 2 * GAP, 2 * cell_h + GAP)));
        assert_eq!(cells[0].loc, Point::from((0, 0)));
        assert_eq!(cells[2].loc, Point::from((2 * (100 + GAP), 0)));
        // Two cells in the last row, half a cell in from the left.
        assert_eq!(cells[3].loc, Point::from(((100 + GAP) / 2, cell_h + GAP)));
        let (one, cells) = grid(1, 4, thumb);
        assert_eq!(one, Size::from((100, cell_h)));
        assert_eq!(cells.len(), 1);
    }
}
