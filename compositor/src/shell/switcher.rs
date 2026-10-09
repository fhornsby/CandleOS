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
use crate::state::Lindos;

/// A thumbnail cell: the picture, and the title under it.
const THUMB_W: i32 = 220;
const THUMB_H: i32 = 140;
const LABEL_H: i32 = 30;
const GAP: i32 = 14;
const PAD: i32 = 18;
const RADIUS: f32 = 18.0;

pub type ThumbnailElement<R> = RelocateRenderElement<RescaleRenderElement<WaylandSurfaceRenderElement<R>>>;

pub struct Switcher {
    pub windows: Vec<Window>,
    pub selected: usize,
    output: Output,
    cache: Option<(CacheKey, MemoryRenderBuffer)>,
}

#[derive(Debug, Clone, PartialEq)]
struct CacheKey {
    size: (i32, i32),
    scale_milli: i32,
    selected: usize,
    titles: Vec<String>,
    dark: bool,
}

/// Windows that can be switched to, most recently used first.
fn candidates(lindos: &Lindos) -> Vec<Window> {
    let mut windows: Vec<Window> = lindos
        .space
        .elements()
        .rev()
        .filter(|w| !w.is_x11() || w.x11_surface().is_some_and(|x| !x.is_override_redirect()))
        .cloned()
        .collect();
    windows.extend(lindos.minimized_windows.iter().cloned());
    windows
}

/// Alt+Tab (or Alt+Shift+Tab): open on the next (previous) window, or
/// move along when already open.
pub fn advance(lindos: &mut Lindos, forward: bool) {
    if let Some(switcher) = &mut lindos.switcher {
        let n = switcher.windows.len();
        switcher.selected =
            if forward { (switcher.selected + 1) % n } else { (switcher.selected + n - 1) % n };
    } else {
        let windows = candidates(lindos);
        if windows.len() < 2 {
            return;
        }
        let Some(output) = lindos.active_output() else {
            return;
        };
        let selected = if forward { 1 } else { windows.len() - 1 };
        lindos.switcher = Some(Switcher { windows, selected, output, cache: None });
    }
    lindos.queue_redraw_all();
}

/// Switch to the selected window and close.
pub fn commit(lindos: &mut Lindos) {
    let Some(switcher) = lindos.switcher.take() else {
        return;
    };
    if let Some(window) = switcher.windows.get(switcher.selected).filter(|w| w.alive()).cloned() {
        super::activate_window(lindos, &window);
    }
    lindos.queue_redraw_all();
}

pub fn cancel(lindos: &mut Lindos) {
    if lindos.switcher.take().is_some() {
        lindos.queue_redraw_all();
    }
}

impl Switcher {
    /// The card and the cells, in logical coordinates relative to the output.
    fn layout(
        &self,
        output_size: Size<i32, Logical>,
    ) -> (Rectangle<i32, Logical>, Vec<Rectangle<i32, Logical>>) {
        let n = self.windows.len() as i32;
        let cell = Size::from((THUMB_W, THUMB_H + LABEL_H));
        let max_cols = ((output_size.w - 2 * PAD - 80 + GAP) / (cell.w + GAP)).max(1);
        let cols = n.min(max_cols);
        let rows = (n + cols - 1) / cols;
        let width = cols * cell.w + (cols - 1) * GAP + 2 * PAD;
        let height = rows * cell.h + (rows - 1) * GAP + 2 * PAD;
        let card = Rectangle::new(
            Point::from(((output_size.w - width) / 2, (output_size.h - height) / 2)),
            Size::from((width, height)),
        );
        let cells = (0..n)
            .map(|i| {
                let (row, col) = (i / cols, i % cols);
                // The last row is centred when it is not full.
                let in_row = if row == rows - 1 { n - row * cols } else { cols };
                let offset = (cols - in_row) * (cell.w + GAP) / 2;
                Rectangle::new(
                    card.loc + Point::from((PAD + offset + col * (cell.w + GAP), PAD + row * (cell.h + GAP))),
                    cell,
                )
            })
            .collect();
        (card, cells)
    }
}

/// The card's area on its output, for blurring behind it.
pub fn card_area(lindos: &Lindos, output: &Output) -> Option<Rectangle<i32, Logical>> {
    let switcher = lindos.switcher.as_ref().filter(|s| s.output == *output)?;
    let size = lindos.space.output_geometry(output)?.size;
    Some(switcher.layout(size).0)
}

/// Thumbnails (on top) and the card (below them), for `output`.
pub fn elements<R>(
    lindos: &mut Lindos,
    renderer: &mut R,
    output: &Output,
    scale: Scale<f64>,
) -> Option<(Vec<ThumbnailElement<R>>, MemoryRenderBufferRenderElement<R>)>
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + Texture + Send + 'static,
{
    let output_size = lindos.space.output_geometry(output)?.size;
    let dark = lindos.dark;
    let switcher = lindos.switcher.as_mut().filter(|s| s.output == *output)?;
    switcher.windows.retain(|w| w.alive());
    if switcher.windows.is_empty() {
        return None;
    }
    switcher.selected = switcher.selected.min(switcher.windows.len() - 1);
    let (card, cells) = switcher.layout(output_size);

    let mut thumbnails = Vec::new();
    for (window, cell) in switcher.windows.iter().zip(&cells) {
        let geometry = window.geometry();
        if geometry.size.w <= 0 || geometry.size.h <= 0 {
            continue;
        }
        let fit =
            (THUMB_W as f64 / geometry.size.w as f64).min(THUMB_H as f64 / geometry.size.h as f64).min(1.0);
        let shown = geometry.size.to_f64().upscale(fit);
        let thumb_loc = cell.loc.to_f64()
            + Point::from(((THUMB_W as f64 - shown.w) / 2.0, (THUMB_H as f64 - shown.h) / 2.0));
        let target: Point<i32, Physical> = thumb_loc.to_physical(scale).to_i32_round();
        // Render at the origin, shrink around it, then move into the cell.
        let origin: Point<i32, Physical> =
            (Point::from((0, 0)) - geometry.loc).to_physical_precise_round(scale);
        let elements: Vec<WaylandSurfaceRenderElement<R>> =
            AsRenderElements::<R>::render_elements(window, renderer, origin, scale, 1.0);
        thumbnails.extend(elements.into_iter().map(|element| {
            RelocateRenderElement::from_element(
                RescaleRenderElement::from_element(element, Point::from((0, 0)), fit),
                target,
                Relocate::Relative,
            )
        }));
    }

    let physical = card.to_physical_precise_round(scale);
    let key = CacheKey {
        size: (physical.size.w, physical.size.h),
        scale_milli: (scale.x * 1000.0).round() as i32,
        selected: switcher.selected,
        titles: switcher.windows.iter().map(title).collect(),
        dark,
    };
    if switcher.cache.as_ref().is_none_or(|(k, _)| *k != key) {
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
        switcher.cache = Some((key, buffer));
    }
    let (key, buffer) = switcher.cache.as_ref()?;
    let card_element = MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        physical.loc.to_f64(),
        buffer,
        None,
        Some(Rectangle::from_size(Size::from(key.size).to_f64())),
        Some(card.size),
        Kind::Unspecified,
    )
    .ok()?;
    Some((thumbnails, card_element))
}

fn title(window: &Window) -> String {
    let title = window.title();
    if title.is_empty() { window.app_id() } else { title }
}

fn draw_card(key: &CacheKey, cells: &[Rectangle<i32, Logical>], scale: f32) -> Pixmap {
    let (w, h) = (key.size.0.max(1) as u32, key.size.1.max(1) as u32);
    let mut pixmap = Pixmap::new(w, h).expect("non-empty switcher");
    let s = SkTransform::from_scale(scale, scale);
    let (lw, lh) = (w as f32 / scale, h as f32 / scale);
    let rect = super::window_menu::rounded_rect;
    if let Some(path) = rect(0.5, 0.5, lw - 1.0, lh - 1.0, RADIUS) {
        let mut paint = Paint { anti_alias: true, ..Paint::default() };
        paint.set_color(if key.dark {
            Color::from_rgba8(0x26, 0x26, 0x29, 0xd8)
        } else {
            Color::from_rgba8(0xf6, 0xf6, 0xf8, 0xd0)
        });
        pixmap.fill_path(&path, &paint, FillRule::Winding, s, None);
        paint.set_color(if key.dark {
            Color::from_rgba8(0xff, 0xff, 0xff, 0x26)
        } else {
            Color::from_rgba8(0, 0, 0, 0x22)
        });
        pixmap.stroke_path(&path, &paint, &Stroke { width: 1.0 / scale, ..Stroke::default() }, s, None);
    }
    for (i, cell) in cells.iter().enumerate() {
        let (x, y) = (cell.loc.x as f32, cell.loc.y as f32);
        if i == key.selected
            && let Some(path) =
                rect(x - 6.0, y - 6.0, THUMB_W as f32 + 12.0, (THUMB_H + LABEL_H) as f32 + 8.0, 12.0)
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
            &mut pixmap,
            scale,
            &Label {
                text: &key.titles[i],
                size: 12.5,
                weight: if i == key.selected {
                    cosmic_text::Weight::SEMIBOLD
                } else {
                    cosmic_text::Weight::NORMAL
                },
                color,
                max_width: THUMB_W as f32 - 8.0,
                x: x + THUMB_W as f32 / 2.0,
                center_y: y + THUMB_H as f32 + LABEL_H as f32 / 2.0 + 2.0,
                centered: true,
            },
        );
    }
    pixmap
}
