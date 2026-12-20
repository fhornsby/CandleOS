//! Window snapping, as on Windows: drag a window to the left or right edge
//! of a screen to fill that half, into a corner for a quarter, to the top
//! to maximize; Super+arrows do the same from the keyboard. Dragging a
//! snapped window away gives it back its old size.
//!
//! Snapped windows on a screen share one divider between the halves:
//! dragging a snapped window's inner edge moves it, resizing the windows on
//! both sides together. Snapping into a half offers the other windows for
//! the other half ([`super::snap_assist`]).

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
    output::Output,
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel,
    utils::{Logical, Point, Rectangle, Scale, Size, Transform},
};
use tiny_skia::{Color, FillRule, Paint, Pixmap, Stroke, Transform as SkTransform};

use super::{WindowExt, configure_geometry, decorations, output_for_window, window_state};
use crate::state::Candle;

/// How close to a screen edge the pointer must be to snap. Generous: in a
/// virtual machine (GNOME Boxes, VirtualBox) the pointer stops moving where
/// it leaves the VM's window, which after a quick drag can be well short of
/// the edge.
const EDGE: f64 = 24.0;
/// Along a side edge, this close to the top or bottom gives a quarter.
const CORNER: f64 = 80.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// Where a dragged window would go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Zone(Zone),
    Maximize,
}

/// The divider can't go nearer an edge than this fraction of the screen.
const SPLIT_MIN: f64 = 0.2;

impl Zone {
    pub fn is_left(self) -> bool {
        matches!(self, Zone::Left | Zone::TopLeft | Zone::BottomLeft)
    }

    /// The half on the other side.
    pub fn opposite_half(self) -> Zone {
        if self.is_left() { Zone::Right } else { Zone::Left }
    }
}

/// Where the divider between the left and right zones is on `output`, as a
/// fraction of its width.
pub fn split(candle: &Candle, output: &Output) -> f64 {
    candle.snap_splits.get(&output.name()).copied().unwrap_or(0.5)
}

/// The part of the usable area a zone covers, title bar included, with the
/// divider at `split`.
fn zone_frame(area: Rectangle<i32, Logical>, zone: Zone, split: f64) -> Rectangle<i32, Logical> {
    let half_w = (area.size.w as f64 * split).round() as i32;
    let half_h = area.size.h / 2;
    let (x, w) = match zone {
        Zone::Left | Zone::TopLeft | Zone::BottomLeft => (area.loc.x, half_w),
        _ => (area.loc.x + half_w, area.size.w - half_w),
    };
    let (y, h) = match zone {
        Zone::Left | Zone::Right => (area.loc.y, area.size.h),
        Zone::TopLeft | Zone::TopRight => (area.loc.y, half_h),
        Zone::BottomLeft | Zone::BottomRight => (area.loc.y + half_h, area.size.h - half_h),
    };
    Rectangle::new(Point::from((x, y)), Size::from((w, h)))
}

/// The window's content rectangle in a zone (below its title bar).
fn zone_content(candle: &Candle, window: &Window, output: &Output, zone: Zone) -> Rectangle<i32, Logical> {
    let mut frame = zone_frame(candle.usable_area(output), zone, split(candle, output));
    if decorations::is_server_side(candle, window) {
        frame.loc.y += decorations::TITLEBAR_HEIGHT;
        frame.size.h = (frame.size.h - decorations::TITLEBAR_HEIGHT).max(1);
    }
    frame
}

/// The snap target for the pointer at `pointer`, if it is at an edge.
pub fn target_at(candle: &Candle, pointer: Point<f64, Logical>) -> Option<(Output, Target)> {
    let output = candle.space.output_under(pointer).next()?.clone();
    let geo = candle.space.output_geometry(&output)?.to_f64();
    let (left, top) = (geo.loc.x, geo.loc.y);
    let (right, bottom) = (left + geo.size.w - 1.0, top + geo.size.h - 1.0);
    // An edge shared with another screen is not a screen edge.
    let open = |x: f64, y: f64| candle.space.output_under(Point::from((x, y))).next().is_none();
    let at_left = pointer.x <= left + EDGE && open(left - 1.0, pointer.y);
    let at_right = pointer.x >= right - EDGE && open(right + 1.0, pointer.y);
    let at_top = pointer.y <= top + EDGE && open(pointer.x, top - 1.0);
    let near_top = pointer.y <= top + CORNER;
    let near_bottom = pointer.y >= bottom - CORNER;
    let target = match (at_left, at_right) {
        (true, _) if near_top => Target::Zone(Zone::TopLeft),
        (true, _) if near_bottom => Target::Zone(Zone::BottomLeft),
        (true, _) => Target::Zone(Zone::Left),
        (_, true) if near_top => Target::Zone(Zone::TopRight),
        (_, true) if near_bottom => Target::Zone(Zone::BottomRight),
        (_, true) => Target::Zone(Zone::Right),
        _ if at_top => Target::Maximize,
        _ => return None,
    };
    Some((output, target))
}

/// The outline shown while dragging over a snap target.
pub fn preview_frame(candle: &Candle, output: &Output, target: Target) -> Rectangle<i32, Logical> {
    let area = candle.usable_area(output);
    match target {
        Target::Zone(zone) => zone_frame(area, zone, split(candle, output)),
        Target::Maximize => area,
    }
}

pub fn is_snapped(window: &Window) -> bool {
    window_state(window).snapped.is_some()
}

/// The part of `output` a zone covers (title bar included).
pub fn zone_area(candle: &Candle, output: &Output, zone: Zone) -> Rectangle<i32, Logical> {
    zone_frame(candle.usable_area(output), zone, split(candle, output))
}

/// The snapped windows on `output`.
pub fn snapped_on(candle: &Candle, output: &Output) -> Vec<(Window, Zone)> {
    candle
        .space
        .elements()
        .filter_map(|w| Some((w.clone(), window_state(w).snapped?)))
        .filter(|(w, _)| output_for_window(candle, w).as_ref() == Some(output))
        .collect()
}

/// Snap `window` into `zone`, or (`None`) give it back its size from
/// before it was snapped.
pub fn set_snapped(candle: &mut Candle, window: &Window, zone: Option<Zone>) {
    let Some(output) = output_for_window(candle, window) else {
        return;
    };
    snap_on(candle, window, zone, &output);
}

/// [`set_snapped`], on `output` (which the window may not be on yet).
pub fn snap_on(candle: &mut Candle, window: &Window, zone: Option<Zone>, output: &Output) {
    if window_state(window).fullscreen_output.is_some() {
        return;
    }
    let output = output.clone();
    match zone {
        Some(zone) => {
            // The first window snapped on a screen starts from the middle.
            if snapped_on(candle, &output).iter().all(|(w, _)| w == window) {
                candle.snap_splits.remove(&output.name());
            }
            let current = candle.space.element_geometry(window);
            let was_maximized = {
                let mut state = window_state(window);
                // Keep the size from before snapping or maximizing.
                if state.snapped.is_none() && !state.maximized {
                    state.restore_geometry = current.or(state.restore_geometry);
                }
                state.snapped = Some(zone);
                std::mem::replace(&mut state.maximized, false)
            };
            set_tiled_states(window, Some(zone), was_maximized);
            let area = zone_content(candle, window, &output, zone);
            configure_geometry(candle, window, area);
        }
        None => {
            let restore = {
                let mut state = window_state(window);
                if state.snapped.take().is_none() {
                    return;
                }
                state.restore_geometry.take()
            };
            set_tiled_states(window, None, false);
            match restore {
                Some(geometry) => configure_geometry(candle, window, geometry),
                None => {
                    if let Some(toplevel) = window.toplevel() {
                        toplevel.with_pending_state(|state| state.size = None);
                        toplevel.send_pending_configure();
                    }
                }
            }
        }
    }
    candle.foreign_toplevel_refresh();
}

/// Whether resizing `window` from `left_edge` (or its right edge) moves the
/// divider: a snapped window's inner edge.
pub fn is_inner_edge(window: &Window, left_edge: bool) -> bool {
    window_state(window).snapped.is_some_and(|zone| zone.is_left() != left_edge)
}

/// Move the divider on `output` to `x` (global), as far as the snapped
/// windows' minimum sizes allow, and fit them to it. `done` ends the drag.
pub fn drag_split(candle: &mut Candle, output: &Output, x: f64, done: bool) {
    let area = candle.usable_area(output);
    let width = area.size.w.max(1) as f64;
    let windows = snapped_on(candle, output);
    let min_left =
        windows.iter().filter(|(_, z)| z.is_left()).map(|(w, _)| w.min_size().w).max().unwrap_or(0);
    let min_right =
        windows.iter().filter(|(_, z)| !z.is_left()).map(|(w, _)| w.min_size().w).max().unwrap_or(0);
    let low = SPLIT_MIN.max(min_left as f64 / width);
    let high = (1.0 - SPLIT_MIN).min(1.0 - min_right as f64 / width);
    let split = ((x - area.loc.x as f64) / width).clamp(low, high.max(low));
    candle.snap_splits.insert(output.name(), split);
    for (window, zone) in windows {
        if let Some(toplevel) = window.toplevel() {
            toplevel.with_pending_state(|state| {
                if done {
                    state.states.unset(xdg_toplevel::State::Resizing);
                } else {
                    state.states.set(xdg_toplevel::State::Resizing);
                }
            });
        }
        let area = zone_content(candle, &window, output, zone);
        configure_geometry(candle, &window, area);
    }
}

/// Tell the client which of its edges touch others, so it can square off
/// those corners and drop their shadows.
fn set_tiled_states(window: &Window, zone: Option<Zone>, was_maximized: bool) {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => toplevel.with_pending_state(|state| {
            use xdg_toplevel::State;
            if was_maximized {
                state.states.unset(State::Maximized);
            }
            for edge in [State::TiledLeft, State::TiledRight, State::TiledTop, State::TiledBottom] {
                state.states.unset(edge);
            }
            let edges: &[State] = match zone {
                None => &[],
                Some(Zone::Left) => {
                    &[State::TiledRight, State::TiledTop, State::TiledBottom, State::TiledLeft]
                }
                Some(Zone::Right) => {
                    &[State::TiledLeft, State::TiledTop, State::TiledBottom, State::TiledRight]
                }
                Some(Zone::TopLeft) => {
                    &[State::TiledTop, State::TiledLeft, State::TiledRight, State::TiledBottom]
                }
                Some(Zone::TopRight) => {
                    &[State::TiledTop, State::TiledRight, State::TiledLeft, State::TiledBottom]
                }
                Some(Zone::BottomLeft) => {
                    &[State::TiledBottom, State::TiledLeft, State::TiledRight, State::TiledTop]
                }
                Some(Zone::BottomRight) => {
                    &[State::TiledBottom, State::TiledRight, State::TiledLeft, State::TiledTop]
                }
            };
            for edge in edges {
                state.states.set(*edge);
            }
        }),
        WindowSurface::X11(x11) => {
            if was_maximized {
                let _ = x11.set_maximized(false);
            }
        }
    }
}

/// Keep a snapped window filling its zone when the screen changes.
pub fn refit(candle: &mut Candle, window: &Window) {
    let Some(zone) = window_state(window).snapped else {
        return;
    };
    if let Some(output) = output_for_window(candle, window) {
        let area = zone_content(candle, window, &output, zone);
        if candle.space.element_geometry(window) != Some(area) {
            configure_geometry(candle, window, area);
        }
    }
}

/// Where a window of frame size `size` goes in `zone` (`frame`, inside `area`). One that fits is
/// at the zone's corner. Bigger than it on a side -- a window can't be made smaller than its own
/// minimum, and a quarter of a small screen can be smaller than that -- it lines up with the zone's
/// outer edge on that side instead, the screen's, and is kept inside `area`: so a bottom zone's
/// sits on the taskbar, not under it.
fn place_in_zone(
    area: Rectangle<i32, Logical>,
    frame: Rectangle<i32, Logical>,
    zone: Zone,
    size: Size<i32, Logical>,
) -> Point<i32, Logical> {
    let bottom = matches!(zone, Zone::BottomLeft | Zone::BottomRight);
    let x = if size.w > frame.size.w && !zone.is_left() {
        frame.loc.x + frame.size.w - size.w
    } else {
        frame.loc.x
    };
    let y = if size.h > frame.size.h && bottom { frame.loc.y + frame.size.h - size.h } else { frame.loc.y };
    super::clamp_into(area, Rectangle::new(Point::from((x, y)), size))
}

/// A snapped window too big for its zone, kept on the screen's usable area (see
/// [`place_in_zone`]). Run as it commits, once it has taken any size it was asked for; not while
/// it's being resized, which places it itself.
pub fn keep_in_zone(candle: &mut Candle, window: &Window) {
    let zone = {
        let state = window_state(window);
        match state.snapped {
            Some(zone)
                if state.pending_location.is_none()
                    && matches!(state.resize, super::grabs::ResizeState::NotResizing) =>
            {
                zone
            }
            _ => return,
        }
    };
    let (Some(output), Some(frame)) =
        (output_for_window(candle, window), decorations::frame_geometry(candle, window))
    else {
        return;
    };
    let area = candle.usable_area(&output);
    let zone_frame = zone_frame(area, zone, split(candle, &output));
    if frame.size.w <= zone_frame.size.w && frame.size.h <= zone_frame.size.h {
        return;
    }
    let loc = place_in_zone(area, zone_frame, zone, frame.size);
    if loc != frame.loc {
        let inset = decorations::top_inset(candle, window);
        candle.space.relocate_element(window, loc + Point::from((0, inset)));
        candle.queue_redraw_all();
    }
}

/// Super+Left and Super+Right, like Windows: snap to that half; from the
/// other half, go back to the old size.
pub fn snap_side(candle: &mut Candle, window: &Window, left: bool) {
    let current = window_state(window).snapped;
    let next = match (current, left) {
        (Some(Zone::Right | Zone::TopRight | Zone::BottomRight), true)
        | (Some(Zone::Left | Zone::TopLeft | Zone::BottomLeft), false) => None,
        (_, true) => Some(Zone::Left),
        (_, false) => Some(Zone::Right),
    };
    set_snapped(candle, window, next);
}

/// Super+Up: a half becomes the top quarter; anything else maximizes.
pub fn snap_up(candle: &mut Candle, window: &Window) {
    // Read first: the arms borrow the state again.
    let snapped = window_state(window).snapped;
    match snapped {
        Some(Zone::Left) => set_snapped(candle, window, Some(Zone::TopLeft)),
        Some(Zone::Right) => set_snapped(candle, window, Some(Zone::TopRight)),
        Some(Zone::BottomLeft) => set_snapped(candle, window, Some(Zone::Left)),
        Some(Zone::BottomRight) => set_snapped(candle, window, Some(Zone::Right)),
        Some(Zone::TopLeft | Zone::TopRight) => {}
        None => super::set_maximized(candle, window, true),
    }
}

/// Super+Down: a half becomes the bottom quarter, a maximized window goes
/// back to its size, and a plain one is minimized.
pub fn snap_down(candle: &mut Candle, window: &Window) {
    let (snapped, maximized) = {
        let state = window_state(window);
        (state.snapped, state.maximized)
    };
    match snapped {
        Some(Zone::Left) => set_snapped(candle, window, Some(Zone::BottomLeft)),
        Some(Zone::Right) => set_snapped(candle, window, Some(Zone::BottomRight)),
        Some(Zone::TopLeft) => set_snapped(candle, window, Some(Zone::Left)),
        Some(Zone::TopRight) => set_snapped(candle, window, Some(Zone::Right)),
        Some(Zone::BottomLeft | Zone::BottomRight) => super::minimize(candle, window),
        None if maximized => super::set_maximized(candle, window, false),
        None => super::minimize(candle, window),
    }
}

/// The preview while dragging over a snap target: a translucent accent
/// rectangle with rounded corners.
pub struct Preview {
    pub frame: Rectangle<i32, Logical>,
    cache: Option<((i32, i32, i32), MemoryRenderBuffer)>,
}

impl Preview {
    pub fn new(frame: Rectangle<i32, Logical>) -> Self {
        Self { frame, cache: None }
    }
}

/// The preview as a render element for an output at `output_loc`.
pub fn preview_element<R>(
    candle: &mut Candle,
    renderer: &mut R,
    output_loc: Point<i32, Logical>,
    scale: Scale<f64>,
) -> Option<MemoryRenderBufferRenderElement<R>>
where
    R: Renderer + ImportMem,
    R::TextureId: Clone + Texture + Send + 'static,
{
    let preview = candle.snap_preview.as_mut()?;
    // Inset a little, so the windows around it show.
    let frame =
        Rectangle::new(preview.frame.loc + Point::from((6, 6)), preview.frame.size - Size::from((12, 12)));
    let local = Rectangle::new(frame.loc - output_loc, frame.size);
    let physical = local.to_physical_precise_round(scale);
    if physical.size.w <= 0 || physical.size.h <= 0 {
        return None;
    }
    let key = (physical.size.w, physical.size.h, (scale.x * 1000.0) as i32);
    if preview.cache.as_ref().is_none_or(|(k, _)| *k != key) {
        let pixmap = draw_preview(physical.size.w as u32, physical.size.h as u32, scale.x as f32);
        let buffer = MemoryRenderBuffer::from_slice(
            pixmap.data(),
            Fourcc::Abgr8888,
            (physical.size.w, physical.size.h),
            1,
            Transform::Normal,
            None,
        );
        preview.cache = Some((key, buffer));
    }
    let (_, buffer) = preview.cache.as_ref()?;
    MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        physical.loc.to_f64(),
        buffer,
        None,
        Some(Rectangle::from_size(physical.size.to_logical(1).to_f64())),
        Some(local.size),
        Kind::Unspecified,
    )
    .ok()
}

fn draw_preview(w: u32, h: u32, scale: f32) -> Pixmap {
    let mut pixmap = Pixmap::new(w, h).expect("non-empty preview");
    let s = SkTransform::from_scale(scale, scale);
    let (lw, lh) = (w as f32 / scale, h as f32 / scale);
    if let Some(path) = super::window_menu::rounded_rect(1.0, 1.0, lw - 2.0, lh - 2.0, 12.0) {
        let mut paint = Paint { anti_alias: true, ..Paint::default() };
        paint.set_color(Color::from_rgba8(0x0a, 0x84, 0xff, 0x38));
        pixmap.fill_path(&path, &paint, FillRule::Winding, s, None);
        paint.set_color(Color::from_rgba8(0x0a, 0x84, 0xff, 0xa0));
        pixmap.stroke_path(&path, &paint, &Stroke { width: 2.0, ..Stroke::default() }, s, None);
    }
    pixmap
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_bigger_than_its_zone_stays_on_the_usable_area() {
        // A 1290x806 screen with a 52-high taskbar: a quarter is 377 high, and Files was 400
        let area = Rectangle::new(Point::from((0, 0)), Size::from((1290, 754)));
        let zone = zone_frame(area, Zone::BottomLeft, 0.5);
        let at = place_in_zone(area, zone, Zone::BottomLeft, Size::from((645, 400)));
        assert_eq!(at, Point::from((0, 354)), "on the taskbar, not under it");
        let zone = zone_frame(area, Zone::BottomRight, 0.5);
        let at = place_in_zone(area, zone, Zone::BottomRight, Size::from((700, 400)));
        assert_eq!(at, Point::from((590, 354)), "and against the right edge, as wide as it is");
        let zone = zone_frame(area, Zone::TopLeft, 0.5);
        assert_eq!(place_in_zone(area, zone, Zone::TopLeft, Size::from((645, 400))), Point::from((0, 0)));
        // One that fits is where it was put
        let zone = zone_frame(area, Zone::BottomLeft, 0.5);
        assert_eq!(place_in_zone(area, zone, Zone::BottomLeft, zone.size), zone.loc);
    }

    #[test]
    fn zones_split_the_area() {
        let area = Rectangle::new(Point::from((0, 0)), Size::from((1921, 1029)));
        for split in [0.5, 0.3, 0.72] {
            let left = zone_frame(area, Zone::Left, split);
            let right = zone_frame(area, Zone::Right, split);
            assert_eq!(left.size.w + right.size.w, 1921);
            assert_eq!(right.loc.x, left.size.w);
            assert_eq!(left.size.w, (1921.0 * split).round() as i32);
            let top = zone_frame(area, Zone::TopRight, split);
            let bottom = zone_frame(area, Zone::BottomRight, split);
            assert_eq!(top.size.h + bottom.size.h, 1029);
            assert_eq!(bottom.loc.y, top.size.h);
            assert_eq!(top.loc.x, right.loc.x);
        }
    }
}
