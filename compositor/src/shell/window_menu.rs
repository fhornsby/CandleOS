//! The window menu: right-click on a title bar, long-press on it with a
//! finger, or `xdg_toplevel.show_window_menu` from client-side decorated
//! apps. Drawn by the compositor in the style of the title bars.
//!
//! While the menu is open a pointer grab owns the pointer: moving over the
//! menu highlights entries, releasing a button on an entry runs it (so
//! press–drag–release works), and pressing outside closes the menu. The
//! keyboard (arrows, Return, Escape) and touch work too.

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
    desktop::Window,
    input::{
        keyboard::Keysym,
        pointer::{
            AxisFrame, ButtonEvent, CursorIcon, CursorImageStatus, Focus, GestureHoldBeginEvent,
            GestureHoldEndEvent, GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
            GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent,
            GrabStartData as PointerGrabStartData, MotionEvent, PointerGrab, PointerInnerHandle,
            RelativeMotionEvent,
        },
    },
    utils::{IsAlive, Logical, Point, Rectangle, SERIAL_COUNTER, Scale, Size, Transform},
};
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform as SkTransform};

use super::{
    decorations::{Label, draw_label},
    window_state,
};
use crate::state::{Candle, State};

const WIDTH: f32 = 220.0;
const PADDING: f32 = 5.0;
const ITEM_HEIGHT: f32 = 28.0;
const SEPARATOR_HEIGHT: f32 = 9.0;
const RADIUS: f32 = 10.0;
const FONT_SIZE: f32 = 13.0;
/// Marks the menu's pointer grab (no real button starts it).
const MENU_GRAB_MARK: u32 = u32::MAX - 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Minimize,
    Maximize,
    Restore,
    Move,
    AlwaysOnTop,
    Close,
}

#[derive(Debug, Clone, PartialEq)]
struct Item {
    label: &'static str,
    action: Action,
    checked: Option<bool>,
    separator_before: bool,
}

pub struct WindowMenu {
    window: Window,
    /// Global top-left of the menu.
    origin: Point<i32, Logical>,
    items: Vec<Item>,
    hover: Option<usize>,
    cache: Option<(CacheKey, MemoryRenderBuffer)>,
}

#[derive(Debug, Clone, PartialEq)]
struct CacheKey {
    hover: Option<usize>,
    dark: bool,
    scale_milli: i32,
    items: Vec<Item>,
}

impl std::fmt::Debug for WindowMenu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowMenu").field("origin", &self.origin).field("hover", &self.hover).finish()
    }
}

fn items_for(window: &Window) -> Vec<Item> {
    let state = window_state(window);
    let (maximized, above) = (state.maximized, state.above);
    drop(state);
    let item = |label, action| Item { label, action, checked: None, separator_before: false };
    vec![
        item("Minimize", Action::Minimize),
        if maximized { item("Restore", Action::Restore) } else { item("Maximize", Action::Maximize) },
        item("Move", Action::Move),
        Item {
            label: "Always on Top",
            action: Action::AlwaysOnTop,
            checked: Some(above),
            separator_before: true,
        },
        Item { label: "Close", action: Action::Close, checked: None, separator_before: true },
    ]
}

fn height(items: &[Item]) -> f32 {
    2.0 * PADDING
        + items
            .iter()
            .map(|i| ITEM_HEIGHT + if i.separator_before { SEPARATOR_HEIGHT } else { 0.0 })
            .sum::<f32>()
}

/// Top of each item relative to the menu.
fn item_tops(items: &[Item]) -> Vec<f32> {
    let mut y = PADDING;
    items
        .iter()
        .map(|i| {
            if i.separator_before {
                y += SEPARATOR_HEIGHT;
            }
            let top = y;
            y += ITEM_HEIGHT;
            top
        })
        .collect()
}

impl WindowMenu {
    pub fn geometry(&self) -> Rectangle<i32, Logical> {
        Rectangle::new(self.origin, Size::from((WIDTH as i32, height(&self.items).ceil() as i32)))
    }

    fn item_at(&self, pos: Point<f64, Logical>) -> Option<usize> {
        let local = pos - self.origin.to_f64();
        if local.x < 0.0 || local.x >= WIDTH as f64 {
            return None;
        }
        item_tops(&self.items)
            .iter()
            .position(|top| local.y >= *top as f64 && local.y < (*top + ITEM_HEIGHT) as f64)
    }
}

/// Open the window menu for `window` with its top-left near `at` (global).
pub fn open(state: &mut State, window: &Window, at: Point<f64, Logical>) {
    let candle = &mut state.candle;
    let items = items_for(window);
    let size = Size::<i32, Logical>::from((WIDTH as i32, height(&items).ceil() as i32));
    let mut origin: Point<i32, Logical> = at.to_i32_round();
    // Keep it on the output it was opened on.
    if let Some(output) = candle.space.output_under(at).next().cloned()
        && let Some(area) = candle.space.output_geometry(&output)
    {
        let max_x = area.loc.x + area.size.w - size.w;
        let max_y = area.loc.y + area.size.h - size.h;
        origin.x = origin.x.min(max_x).max(area.loc.x);
        origin.y = origin.y.min(max_y).max(area.loc.y);
    }
    candle.window_menu = Some(WindowMenu { window: window.clone(), origin, items, hover: None, cache: None });
    candle.cursor.set_status(CursorImageStatus::Named(CursorIcon::Default));
    candle.queue_redraw_all();

    let pointer = candle.pointer.clone();
    let start_data =
        PointerGrabStartData { focus: None, button: MENU_GRAB_MARK, location: pointer.current_location() };
    pointer.set_grab(state, MenuGrab { start_data }, SERIAL_COUNTER.next_serial(), Focus::Clear);
}

/// Close the menu (and release the pointer grab).
pub fn close(state: &mut State) {
    if state.candle.window_menu.take().is_none() {
        return;
    }
    state.candle.queue_redraw_all();
    let pointer = state.candle.pointer.clone();
    if pointer.grab_start_data().is_some_and(|d| d.button == MENU_GRAB_MARK) {
        pointer.unset_grab(state, SERIAL_COUNTER.next_serial(), smithay::backend::input::InputTime::now());
    }
}

fn activate(state: &mut State, index: usize) {
    let Some(menu) = state.candle.window_menu.as_ref() else {
        return;
    };
    let Some(item) = menu.items.get(index).cloned() else {
        return;
    };
    let window = menu.window.clone();
    close(state);
    run(state, &window, item.action);
}

fn run(state: &mut State, window: &Window, action: Action) {
    let window = window.clone();
    if !window.alive() {
        return;
    }
    let candle = &mut state.candle;
    match action {
        Action::Minimize => super::minimize(candle, &window),
        Action::Maximize => super::set_maximized(candle, &window, true),
        Action::Restore => super::set_maximized(candle, &window, false),
        Action::AlwaysOnTop => {
            let above = !window_state(&window).above;
            super::set_above(candle, &window, above);
        }
        Action::Close => super::WindowExt::close(&window),
        Action::Move => start_click_move(state, &window),
    }
}

/// Keyboard handling while the menu is open. Returns whether the key was
/// used (every key is swallowed while the menu is open).
pub fn handle_key(state: &mut State, keysym: Keysym) -> bool {
    let Some(menu) = state.candle.window_menu.as_mut() else {
        return false;
    };
    let count = menu.items.len();
    match keysym {
        Keysym::Escape => close(state),
        Keysym::Down | Keysym::Tab => {
            menu.hover = Some(menu.hover.map_or(0, |h| (h + 1) % count));
            state.candle.queue_redraw_all();
        }
        Keysym::Up | Keysym::ISO_Left_Tab => {
            menu.hover = Some(menu.hover.map_or(count - 1, |h| (h + count - 1) % count));
            state.candle.queue_redraw_all();
        }
        Keysym::Return | Keysym::KP_Enter | Keysym::space => {
            if let Some(index) = menu.hover {
                activate(state, index);
            }
        }
        _ => {}
    }
    true
}

/// A touch while the menu is open: run the touched entry or dismiss.
pub fn handle_touch(state: &mut State, pos: Point<f64, Logical>) -> bool {
    let Some(menu) = state.candle.window_menu.as_ref() else {
        return false;
    };
    match menu.item_at(pos) {
        Some(index) => activate(state, index),
        None if menu.geometry().to_f64().contains(pos) => {}
        None => close(state),
    }
    true
}

/// Drop the menu if its window went away.
pub fn refresh(state: &mut State) {
    if state.candle.window_menu.as_ref().is_some_and(|m| !m.window.alive()) {
        close(state);
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// The menu's render element on an output whose top-left is `output_loc`.
pub fn element<R>(
    candle: &mut Candle,
    renderer: &mut R,
    output_loc: Point<i32, Logical>,
    scale: Scale<f64>,
) -> Option<MemoryRenderBufferRenderElement<R>>
where
    R: Renderer + ImportMem,
    R::TextureId: Clone + Texture + Send + 'static,
{
    let menu = candle.window_menu.as_mut()?;
    let geometry = menu.geometry();
    let local = Rectangle::new(geometry.loc - output_loc, geometry.size);
    let physical = local.to_physical_precise_round(scale);
    let key = CacheKey {
        hover: menu.hover,
        dark: candle.dark,
        scale_milli: (scale.x * 1000.0).round() as i32,
        items: menu.items.clone(),
    };
    if menu.cache.as_ref().is_none_or(|(k, _)| *k != key) {
        let pixmap = draw(&menu.items, menu.hover, key.dark, physical.size, scale.x as f32);
        let buffer = MemoryRenderBuffer::from_slice(
            pixmap.data(),
            Fourcc::Abgr8888,
            (physical.size.w, physical.size.h),
            1,
            Transform::Normal,
            None,
        );
        menu.cache = Some((key, buffer));
    }
    let (_, buffer) = menu.cache.as_ref()?;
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

fn draw(
    items: &[Item],
    hover: Option<usize>,
    dark: bool,
    size: Size<i32, smithay::utils::Physical>,
    scale: f32,
) -> Pixmap {
    let mut pixmap = Pixmap::new(size.w.max(1) as u32, size.h.max(1) as u32).expect("non-empty menu");
    let s = SkTransform::from_scale(scale, scale);
    let (w, h) = (WIDTH, height(items));
    // Translucent like the shell panels; the compositor blurs behind it.
    if let Some(path) = rounded_rect(0.5, 0.5, w - 1.0, h - 1.0, RADIUS) {
        let mut paint = Paint { anti_alias: true, ..Paint::default() };
        paint.set_color(if dark {
            Color::from_rgba8(0x2a, 0x2a, 0x2d, 0xe6)
        } else {
            Color::from_rgba8(0xfb, 0xfb, 0xfd, 0xe0)
        });
        pixmap.fill_path(&path, &paint, FillRule::Winding, s, None);
        paint.set_color(if dark {
            Color::from_rgba8(0xff, 0xff, 0xff, 0x26)
        } else {
            Color::from_rgba8(0, 0, 0, 0x26)
        });
        pixmap.stroke_path(&path, &paint, &Stroke { width: 1.0 / scale, ..Stroke::default() }, s, None);
    }
    let tops = item_tops(items);
    for (i, (item, top)) in items.iter().zip(&tops).enumerate() {
        if item.separator_before {
            let mut paint = Paint::default();
            paint.set_color(if dark {
                Color::from_rgba8(0xff, 0xff, 0xff, 0x1a)
            } else {
                Color::from_rgba8(0, 0, 0, 0x1a)
            });
            let y = top - SEPARATOR_HEIGHT / 2.0;
            if let Some(rect) = Rect::from_xywh(PADDING + 8.0, y, w - 2.0 * (PADDING + 8.0), 1.0 / scale) {
                pixmap.fill_rect(rect, &paint, s, None);
            }
        }
        let hovered = hover == Some(i);
        if hovered && let Some(path) = rounded_rect(PADDING, *top, w - 2.0 * PADDING, ITEM_HEIGHT, 6.0) {
            let mut paint = Paint { anti_alias: true, ..Paint::default() };
            paint.set_color(if dark {
                Color::from_rgba8(0x0a, 0x84, 0xff, 0xff)
            } else {
                Color::from_rgba8(0x00, 0x7a, 0xff, 0xff)
            });
            pixmap.fill_path(&path, &paint, FillRule::Winding, s, None);
        }
        let color = match (hovered, dark) {
            (true, _) => Color::WHITE,
            (false, true) => Color::from_rgba8(0xf5, 0xf5, 0xf7, 0xff),
            (false, false) => Color::from_rgba8(0x1d, 0x1d, 0x1f, 0xff),
        };
        let center_y = top + ITEM_HEIGHT / 2.0;
        if item.checked == Some(true) {
            let mut pb = PathBuilder::new();
            let x = PADDING + 12.0;
            pb.move_to(x - 4.0, center_y);
            pb.line_to(x - 1.0, center_y + 3.0);
            pb.line_to(x + 5.0, center_y - 4.0);
            if let Some(path) = pb.finish() {
                let mut paint = Paint { anti_alias: true, ..Paint::default() };
                paint.set_color(color);
                let stroke = Stroke {
                    width: 1.6,
                    line_cap: tiny_skia::LineCap::Round,
                    line_join: tiny_skia::LineJoin::Round,
                    ..Stroke::default()
                };
                pixmap.stroke_path(&path, &paint, &stroke, s, None);
            }
        }
        draw_label(
            &mut pixmap,
            scale,
            &Label {
                text: item.label,
                size: FONT_SIZE,
                weight: cosmic_text::Weight::NORMAL,
                color,
                max_width: w - 2.0 * PADDING - 34.0,
                x: PADDING + 26.0,
                center_y,
                centered: false,
            },
        );
    }
    pixmap
}

pub(super) fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w / 2.0).min(h / 2.0);
    let k = 0.552_284_8 * r;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

// ---------------------------------------------------------------------------
// Grabs
// ---------------------------------------------------------------------------

struct MenuGrab {
    start_data: PointerGrabStartData<State>,
}

impl PointerGrab<State> for MenuGrab {
    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(crate::shell::focus::PointerFocusTarget, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        handle.motion(data, None, event);
        if let Some(menu) = data.candle.window_menu.as_mut() {
            let hover = menu.item_at(event.location);
            if hover != menu.hover {
                menu.hover = hover;
                data.candle.queue_redraw_all();
            }
        }
    }

    fn relative_motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(crate::shell::focus::PointerFocusTarget, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, None, event);
    }

    fn button(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>, event: &ButtonEvent) {
        let location = handle.current_location();
        let Some(menu) = data.candle.window_menu.as_ref() else {
            handle.unset_grab(self, data, event.serial, event.time, true);
            return;
        };
        let item = menu.item_at(location);
        let inside = menu.geometry().to_f64().contains(location);
        let pressed = event.state == smithay::backend::input::ButtonState::Pressed;
        if !inside && pressed {
            data.candle.window_menu = None;
            data.candle.queue_redraw_all();
            handle.unset_grab(self, data, event.serial, event.time, true);
        } else if !pressed && let Some(index) = item {
            let window = menu.window.clone();
            let action = menu.items[index].action;
            // Runs after the grab is gone (the Move action sets a new one).
            handle.unset_grab(self, data, event.serial, event.time, true);
            let handle = data.candle.loop_handle.clone();
            handle.insert_idle(move |state| run(state, &window, action));
        }
    }

    fn axis(&mut self, _data: &mut State, _handle: &mut PointerInnerHandle<'_, State>, _details: AxisFrame) {}

    fn frame(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        _: &mut State,
        _: &mut PointerInnerHandle<'_, State>,
        _: &GestureSwipeBeginEvent,
    ) {
    }
    fn gesture_swipe_update(
        &mut self,
        _: &mut State,
        _: &mut PointerInnerHandle<'_, State>,
        _: &GestureSwipeUpdateEvent,
    ) {
    }
    fn gesture_swipe_end(
        &mut self,
        _: &mut State,
        _: &mut PointerInnerHandle<'_, State>,
        _: &GestureSwipeEndEvent,
    ) {
    }
    fn gesture_pinch_begin(
        &mut self,
        _: &mut State,
        _: &mut PointerInnerHandle<'_, State>,
        _: &GesturePinchBeginEvent,
    ) {
    }
    fn gesture_pinch_update(
        &mut self,
        _: &mut State,
        _: &mut PointerInnerHandle<'_, State>,
        _: &GesturePinchUpdateEvent,
    ) {
    }
    fn gesture_pinch_end(
        &mut self,
        _: &mut State,
        _: &mut PointerInnerHandle<'_, State>,
        _: &GesturePinchEndEvent,
    ) {
    }
    fn gesture_hold_begin(
        &mut self,
        _: &mut State,
        _: &mut PointerInnerHandle<'_, State>,
        _: &GestureHoldBeginEvent,
    ) {
    }
    fn gesture_hold_end(
        &mut self,
        _: &mut State,
        _: &mut PointerInnerHandle<'_, State>,
        _: &GestureHoldEndEvent,
    ) {
    }

    fn start_data(&self) -> &PointerGrabStartData<State> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut State) {
        if data.candle.window_menu.take().is_some() {
            data.candle.queue_redraw_all();
        }
    }
}

/// "Move" from the menu: the window follows the pointer until a click.
struct ClickMoveGrab {
    start_data: PointerGrabStartData<State>,
    window: Window,
    initial_location: Point<i32, Logical>,
}

fn start_click_move(state: &mut State, window: &Window) {
    let candle = &mut state.candle;
    let Some(location) = candle.space.element_location(window) else {
        return;
    };
    candle.cursor.set_status(CursorImageStatus::Named(CursorIcon::Move));
    let pointer = candle.pointer.clone();
    let start_data = PointerGrabStartData { focus: None, button: 0, location: pointer.current_location() };
    let grab = ClickMoveGrab { start_data, window: window.clone(), initial_location: location };
    pointer.set_grab(state, grab, SERIAL_COUNTER.next_serial(), Focus::Clear);
}

impl PointerGrab<State> for ClickMoveGrab {
    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(crate::shell::focus::PointerFocusTarget, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        handle.motion(data, None, event);
        if !self.window.alive() {
            handle.unset_grab(self, data, event.serial, event.time, true);
            return;
        }
        let delta = event.location - self.start_data.location;
        let mut location: Point<i32, Logical> = (self.initial_location.to_f64() + delta).to_i32_round();
        let candle = &mut data.candle;
        if let Some(top) =
            candle.space.outputs().filter_map(|o| candle.space.output_geometry(o)).map(|g| g.loc.y).min()
        {
            location.y = location.y.max(top + super::decorations::top_inset(candle, &self.window));
        }
        candle.space.relocate_element(&self.window, location);
        if let Some(x11) = self.window.x11_surface() {
            let _ = x11.configure(Rectangle::new(location, self.window.geometry().size));
        }
        candle.queue_redraw_all();
    }

    fn relative_motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(crate::shell::focus::PointerFocusTarget, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, None, event);
    }

    fn button(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>, event: &ButtonEvent) {
        if event.state == smithay::backend::input::ButtonState::Pressed {
            data.candle.cursor.set_status(CursorImageStatus::default_named());
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(&mut self, _data: &mut State, _handle: &mut PointerInnerHandle<'_, State>, _details: AxisFrame) {}

    fn frame(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        _: &mut State,
        _: &mut PointerInnerHandle<'_, State>,
        _: &GestureSwipeBeginEvent,
    ) {
    }
    fn gesture_swipe_update(
        &mut self,
        _: &mut State,
        _: &mut PointerInnerHandle<'_, State>,
        _: &GestureSwipeUpdateEvent,
    ) {
    }
    fn gesture_swipe_end(
        &mut self,
        _: &mut State,
        _: &mut PointerInnerHandle<'_, State>,
        _: &GestureSwipeEndEvent,
    ) {
    }
    fn gesture_pinch_begin(
        &mut self,
        _: &mut State,
        _: &mut PointerInnerHandle<'_, State>,
        _: &GesturePinchBeginEvent,
    ) {
    }
    fn gesture_pinch_update(
        &mut self,
        _: &mut State,
        _: &mut PointerInnerHandle<'_, State>,
        _: &GesturePinchUpdateEvent,
    ) {
    }
    fn gesture_pinch_end(
        &mut self,
        _: &mut State,
        _: &mut PointerInnerHandle<'_, State>,
        _: &GesturePinchEndEvent,
    ) {
    }
    fn gesture_hold_begin(
        &mut self,
        _: &mut State,
        _: &mut PointerInnerHandle<'_, State>,
        _: &GestureHoldBeginEvent,
    ) {
    }
    fn gesture_hold_end(
        &mut self,
        _: &mut State,
        _: &mut PointerInnerHandle<'_, State>,
        _: &GestureHoldEndEvent,
    ) {
    }

    fn start_data(&self) -> &PointerGrabStartData<State> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut State) {}
}
