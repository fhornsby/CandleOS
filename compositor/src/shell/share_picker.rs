//! The share picker: an app asked to share the screen (a video call, a
//! recording), and the user picks what it sees — a whole screen or one
//! window — or says no.
//!
//! A card in the middle of the screen, in the style of the Alt+Tab
//! switcher: screens (as they were when it opened) and live thumbnails of
//! the windows, then Cancel and Share. Click a thumbnail to choose it (a
//! double click shares at once); the arrow keys, Tab, Return and Escape
//! work too. Until it is answered it keeps the pointer and the keyboard.

use std::time::{Duration, Instant};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            ImportAll, ImportMem, Renderer, Texture,
            element::{
                Kind,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
            },
        },
    },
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
    output::Output,
    utils::{IsAlive, Logical, Physical, Point, Rectangle, SERIAL_COUNTER, Scale, Size, Transform},
};
use tiny_skia::{Color, FillRule, Paint, Pixmap, Transform as SkTransform};
use tracing::{info, warn};

use super::{
    decorations::{Label, draw_label},
    switcher::{self, CacheKey, GAP, PAD, THUMB, ThumbnailElement},
};
use crate::{
    screencast::{self, Reply, Source},
    screenshot::Target,
    state::{Candle, State},
};

/// Marks the picker's pointer grab (no real button starts it).
const GRAB_MARK: u32 = u32::MAX - 3;
const HEADER_H: i32 = 64;
const FOOTER_H: i32 = 56;
const BUTTON_W: i32 = 96;
const BUTTON_H: i32 = 32;
const MIN_WIDTH: i32 = 440;
const MAX_COLUMNS: i32 = 4;
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// Kinds of source the app asked for (the portal's `types`).
pub const MONITOR: u32 = 1;
pub const WINDOW: u32 = 2;

struct Item {
    source: Source,
    title: String,
    /// A screen's picture from when the picker opened.
    snapshot: Option<(MemoryRenderBuffer, Size<i32, Physical>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    Cancel,
    Share,
}

pub struct SharePicker {
    output: Output,
    app: String,
    items: Vec<Item>,
    selected: Option<usize>,
    hover: Option<Button>,
    cursor: bool,
    reply: Option<Reply>,
    last_click: Option<(usize, Instant)>,
    cache: Option<(PickerKey, MemoryRenderBuffer)>,
}

#[derive(Debug, Clone, PartialEq)]
struct PickerKey {
    cells: CacheKey,
    app: String,
    hover: Option<Button>,
}

/// Where everything goes, relative to the output.
struct Layout {
    card: Rectangle<i32, Logical>,
    cells: Vec<Rectangle<i32, Logical>>,
    thumb: Size<i32, Logical>,
    cancel: Rectangle<i32, Logical>,
    share: Rectangle<i32, Logical>,
}

impl SharePicker {
    fn layout(&self, candle: &Candle) -> Option<Layout> {
        let size = candle.space.output_geometry(&self.output)?.size;
        let n = self.items.len() as i32;
        let avail =
            Size::<i32, Logical>::from((size.w - 80 - 2 * PAD, size.h - 80 - HEADER_H - FOOTER_H - 2 * PAD));
        // Full-size thumbnails if they fit, smaller ones if not.
        let mut step = 0;
        let (grid, cells, thumb) = loop {
            let f = 1.0 - step as f64 * 0.05;
            let thumb = Size::from(((THUMB.0 as f64 * f) as i32, (THUMB.1 as f64 * f) as i32));
            let cols = ((avail.w + GAP) / (thumb.w + GAP)).clamp(1, MAX_COLUMNS);
            let (grid, cells) = switcher::grid(n, cols, thumb);
            if grid.h <= avail.h || step == 14 {
                break (grid, cells, thumb);
            }
            step += 1;
        };
        let width = (grid.w + 2 * PAD).max(MIN_WIDTH).min(size.w - 40);
        let height = HEADER_H + grid.h + FOOTER_H + 2 * PAD;
        let card = Rectangle::new(
            Point::from(((size.w - width) / 2, (size.h - height) / 2)),
            Size::from((width, height)),
        );
        let origin = card.loc + Point::from(((width - grid.w) / 2, PAD + HEADER_H));
        let cells = cells.into_iter().map(|c| Rectangle::new(c.loc + origin, c.size)).collect();
        let button_y = card.loc.y + height - PAD - BUTTON_H + 4;
        let share = Rectangle::new(
            Point::from((card.loc.x + width - PAD - BUTTON_W, button_y)),
            Size::from((BUTTON_W, BUTTON_H)),
        );
        let cancel = Rectangle::new(share.loc - Point::from((BUTTON_W + 10, 0)), share.size);
        Some(Layout { card, cells, thumb, cancel, share })
    }

    /// The output's top-left, to turn global positions into ours.
    fn origin(&self, candle: &Candle) -> Option<Point<f64, Logical>> {
        Some(candle.space.output_geometry(&self.output)?.loc.to_f64())
    }

    fn cell_at(&self, candle: &Candle, pos: Point<f64, Logical>) -> Option<usize> {
        let local = pos - self.origin(candle)?;
        self.layout(candle)?.cells.iter().position(|c| c.to_f64().contains(local))
    }

    fn button_at(&self, candle: &Candle, pos: Point<f64, Logical>) -> Option<Button> {
        let local = pos - self.origin(candle)?;
        let layout = self.layout(candle)?;
        if layout.cancel.to_f64().contains(local) {
            Some(Button::Cancel)
        } else if layout.share.to_f64().contains(local) && self.selected.is_some() {
            Some(Button::Share)
        } else {
            None
        }
    }
}

/// An app (`app`, its id if known) asks to share kinds of `types`: ask the
/// user. `reply` hears about the stream, or that they said no.
pub fn open(state: &mut State, app: String, types: u32, cursor: bool, reply: Reply) {
    if state.candle.share_picker.is_some() {
        let _ = reply.send(Err("already asking".into()));
        return;
    }
    if state.candle.lock_state.is_locked() {
        let _ = reply.send(Err("the screen is locked".into()));
        return;
    }
    let Some(output) = state.candle.active_output() else {
        let _ = reply.send(Err("no screen".into()));
        return;
    };
    let types = if types & (MONITOR | WINDOW) == 0 { MONITOR | WINDOW } else { types };
    let mut items = Vec::new();
    if types & MONITOR != 0 {
        let outputs: Vec<Output> = state.candle.space.outputs().cloned().collect();
        let several = outputs.len() > 1;
        for (index, screen) in outputs.into_iter().enumerate() {
            let snapshot = match state
                .backend
                .capture(&mut state.candle, &Target::Output { output: &screen, cursor: false })
            {
                Ok(capture) => Some((
                    MemoryRenderBuffer::from_slice(
                        &capture.rgba,
                        Fourcc::Abgr8888,
                        capture.size.to_logical(1).to_buffer(1, Transform::Normal),
                        1,
                        Transform::Normal,
                        None,
                    ),
                    capture.size,
                )),
                Err(err) => {
                    warn!("Share picker: no picture of {}: {err:#}", screen.name());
                    None
                }
            };
            let title = if several {
                format!("Screen {} ({})", index + 1, screen.name())
            } else {
                "Entire screen".into()
            };
            items.push(Item { source: Source::Output(screen), title, snapshot });
        }
    }
    if types & WINDOW != 0 {
        for window in switcher::candidates(&state.candle) {
            let title = switcher::title(&window);
            items.push(Item { source: Source::Window(window), title, snapshot: None });
        }
    }
    if items.is_empty() {
        let _ = reply.send(Err("nothing to share".into()));
        return;
    }
    info!(app, "Asking what to share");
    // Any other overlay gives way.
    super::snap_assist::close(state);
    super::switcher::cancel(&mut state.candle);
    let candle = &mut state.candle;
    candle.share_picker = Some(SharePicker {
        output,
        app,
        items,
        selected: Some(0),
        hover: None,
        cursor,
        reply: Some(reply),
        last_click: None,
        cache: None,
    });
    candle.cursor.set_status(CursorImageStatus::Named(CursorIcon::Default));
    candle.queue_redraw_all();

    let pointer = candle.pointer.clone();
    let start_data =
        PointerGrabStartData { focus: None, button: GRAB_MARK, location: pointer.current_location() };
    pointer.set_grab(state, PickerGrab { start_data }, SERIAL_COUNTER.next_serial(), Focus::Clear);
}

/// Close it, sharing the selected item when `share`, else saying no.
fn answer(state: &mut State, share: bool) {
    let Some(mut picker) = state.candle.share_picker.take() else {
        return;
    };
    state.candle.queue_redraw_all();
    let pointer = state.candle.pointer.clone();
    if pointer.grab_start_data().is_some_and(|d| d.button == GRAB_MARK) {
        pointer.unset_grab(state, SERIAL_COUNTER.next_serial(), smithay::backend::input::InputTime::now());
    }
    let Some(reply) = picker.reply.take() else {
        return;
    };
    let chosen = share.then(|| picker.selected.and_then(|i| picker.items.get(i))).flatten();
    match chosen {
        Some(item) => {
            info!(app = picker.app, what = item.title, "Sharing");
            screencast::start(state, item.source.clone(), picker.cursor, reply);
        }
        None => {
            info!(app = picker.app, "Not sharing");
            let _ = reply.send(Err("cancelled".into()));
        }
    }
}

/// Drop windows that closed; give up when the screen locks.
pub fn refresh(state: &mut State) {
    let locked = state.candle.lock_state.is_locked();
    let Some(picker) = state.candle.share_picker.as_mut() else {
        return;
    };
    let before = picker.items.len();
    picker.items.retain(|item| match &item.source {
        Source::Window(window) => window.alive(),
        Source::Output(_) => true,
    });
    let empty = picker.items.is_empty();
    if picker.items.len() != before {
        picker.selected = picker.selected.filter(|&i| i < picker.items.len());
        picker.last_click = None;
        state.candle.queue_redraw_all();
    }
    if locked || empty {
        answer(state, false);
    }
}

/// Keys while it is open (it takes them all).
pub fn handle_key(state: &mut State, keysym: Keysym) {
    let Some(picker) = state.candle.share_picker.as_mut() else {
        return;
    };
    let n = picker.items.len();
    let step = |forward: bool, selected: Option<usize>| match selected {
        None if forward => 0,
        None => n - 1,
        Some(i) if forward => (i + 1) % n,
        Some(i) => (i + n - 1) % n,
    };
    match keysym {
        Keysym::Escape => answer(state, false),
        Keysym::Return | Keysym::KP_Enter => {
            let share = picker.selected.is_some();
            answer(state, share);
        }
        Keysym::Right | Keysym::Down | Keysym::Tab => {
            picker.selected = Some(step(true, picker.selected));
            state.candle.queue_redraw_all();
        }
        Keysym::Left | Keysym::Up | Keysym::ISO_Left_Tab => {
            picker.selected = Some(step(false, picker.selected));
            state.candle.queue_redraw_all();
        }
        _ => {}
    }
}

/// A click (or tap) at `pos`: choose a thumbnail, or press a button.
fn click(state: &mut State, pos: Point<f64, Logical>) {
    let Some(picker) = state.candle.share_picker.as_ref() else {
        return;
    };
    if let Some(button) = picker.button_at(&state.candle, pos) {
        answer(state, button == Button::Share);
        return;
    }
    let Some(index) = picker.cell_at(&state.candle, pos) else {
        return;
    };
    let now = Instant::now();
    let picker = state.candle.share_picker.as_mut().expect("open");
    let double = picker.last_click.is_some_and(|(i, at)| i == index && now - at < DOUBLE_CLICK);
    picker.selected = Some(index);
    picker.last_click = Some((index, now));
    state.candle.queue_redraw_all();
    if double {
        answer(state, true);
    }
}

/// A touch while it is open.
pub fn handle_touch(state: &mut State, pos: Point<f64, Logical>) -> bool {
    if state.candle.share_picker.is_none() {
        return false;
    }
    click(state, pos);
    true
}

/// The card's area on `output`, for blurring behind it.
pub fn card_area(candle: &Candle, output: &Output) -> Option<Rectangle<i32, Logical>> {
    let picker = candle.share_picker.as_ref().filter(|p| p.output == *output)?;
    Some(picker.layout(candle)?.card)
}

/// What to draw for `output`: window thumbnails, screen pictures (both on
/// top) and the card.
#[allow(clippy::type_complexity)]
pub fn elements<R>(
    candle: &mut Candle,
    renderer: &mut R,
    output: &Output,
    scale: Scale<f64>,
) -> Option<(
    Vec<ThumbnailElement<R>>,
    Vec<MemoryRenderBufferRenderElement<R>>,
    MemoryRenderBufferRenderElement<R>,
)>
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + Texture + Send + 'static,
{
    let dark = candle.dark;
    let layout = candle.share_picker.as_ref().filter(|p| p.output == *output)?.layout(candle)?;
    let picker = candle.share_picker.as_mut()?;
    let mut thumbnails = Vec::new();
    let mut pictures = Vec::new();
    for (item, cell) in picker.items.iter().zip(&layout.cells) {
        match (&item.source, &item.snapshot) {
            (Source::Window(window), _) => {
                thumbnails.extend(switcher::thumbnail(window, renderer, cell.loc, layout.thumb, scale));
            }
            (Source::Output(_), Some((buffer, size))) => {
                // Shrunk to fit, centred in the thumbnail.
                let fit = (layout.thumb.w as f64 / size.w as f64).min(layout.thumb.h as f64 / size.h as f64);
                let shown = Size::<f64, Logical>::from((size.w as f64 * fit, size.h as f64 * fit));
                let loc = cell.loc.to_f64()
                    + Point::from((
                        (layout.thumb.w as f64 - shown.w) / 2.0,
                        (layout.thumb.h as f64 - shown.h) / 2.0,
                    ));
                if let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
                    renderer,
                    loc.to_physical(scale),
                    buffer,
                    None,
                    Some(Rectangle::from_size(Size::from((size.w as f64, size.h as f64)))),
                    Some(shown.to_i32_round()),
                    Kind::Unspecified,
                ) {
                    pictures.push(element);
                }
            }
            (Source::Output(_), None) => {}
        }
    }

    let physical = layout.card.to_physical_precise_round(scale);
    let key = PickerKey {
        cells: CacheKey {
            size: (physical.size.w, physical.size.h),
            scale_milli: (scale.x * 1000.0).round() as i32,
            thumb: (layout.thumb.w, layout.thumb.h),
            selected: picker.selected,
            titles: picker.items.iter().map(|i| i.title.clone()).collect(),
            dark,
        },
        app: picker.app.clone(),
        hover: picker.hover,
    };
    if picker.cache.as_ref().is_none_or(|(k, _)| *k != key) {
        let pixmap = draw(&key, &layout, scale.x as f32);
        let buffer = MemoryRenderBuffer::from_slice(
            pixmap.data(),
            Fourcc::Abgr8888,
            key.cells.size,
            1,
            Transform::Normal,
            None,
        );
        picker.cache = Some((key, buffer));
    }
    let (key, buffer) = picker.cache.as_ref()?;
    let card = MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        physical.loc.to_f64(),
        buffer,
        None,
        Some(Rectangle::from_size(Size::from(key.cells.size).to_f64())),
        Some(layout.card.size),
        Kind::Unspecified,
    )
    .ok()?;
    Some((thumbnails, pictures, card))
}

fn draw(key: &PickerKey, layout: &Layout, scale: f32) -> Pixmap {
    let (w, h) = (key.cells.size.0.max(1) as u32, key.cells.size.1.max(1) as u32);
    let mut pixmap = Pixmap::new(w, h).expect("non-empty picker");
    let dark = key.cells.dark;
    switcher::draw_background(&mut pixmap, scale, dark);
    let card = layout.card;
    let local = |r: Rectangle<i32, Logical>| Rectangle::new(r.loc - card.loc, r.size);
    let cells: Vec<_> = layout.cells.iter().map(|c| local(*c)).collect();
    switcher::draw_cells(&mut pixmap, scale, &key.cells, &cells);

    let text = if dark {
        Color::from_rgba8(0xf5, 0xf5, 0xf7, 0xff)
    } else {
        Color::from_rgba8(0x1d, 0x1d, 0x1f, 0xff)
    };
    let secondary = if dark {
        Color::from_rgba8(0xf5, 0xf5, 0xf7, 0x99)
    } else {
        Color::from_rgba8(0x1d, 0x1d, 0x1f, 0x99)
    };
    let width = card.size.w as f32;
    let who = if key.app.is_empty() { "An app".to_owned() } else { format!("“{}”", key.app) };
    for (text, size, weight, color, y) in [
        ("Share your screen".to_owned(), 17.0, cosmic_text::Weight::SEMIBOLD, text, PAD as f32 + 14.0),
        (
            format!("{who} wants to see your screen. Choose what to share."),
            13.0,
            cosmic_text::Weight::NORMAL,
            secondary,
            PAD as f32 + 40.0,
        ),
    ] {
        draw_label(
            &mut pixmap,
            scale,
            &Label {
                text: &text,
                size,
                weight,
                color,
                max_width: width - 2.0 * PAD as f32,
                x: width / 2.0,
                center_y: y,
                centered: true,
            },
        );
    }

    let s = SkTransform::from_scale(scale, scale);
    let share_enabled = key.cells.selected.is_some();
    for (button, rect, label) in
        [(Button::Cancel, layout.cancel, "Cancel"), (Button::Share, layout.share, "Share")]
    {
        let r = local(rect);
        let hovered = key.hover == Some(button);
        let (fill, color) = match button {
            Button::Share if share_enabled => (
                if hovered {
                    Color::from_rgba8(0x33, 0x99, 0xff, 0xff)
                } else {
                    Color::from_rgba8(0x0a, 0x84, 0xff, 0xff)
                },
                Color::WHITE,
            ),
            Button::Share => {
                (Color::from_rgba8(0x0a, 0x84, 0xff, 0x55), Color::from_rgba8(0xff, 0xff, 0xff, 0xaa))
            }
            Button::Cancel => (
                match (dark, hovered) {
                    (true, false) => Color::from_rgba8(0xff, 0xff, 0xff, 0x1f),
                    (true, true) => Color::from_rgba8(0xff, 0xff, 0xff, 0x30),
                    (false, false) => Color::from_rgba8(0, 0, 0, 0x12),
                    (false, true) => Color::from_rgba8(0, 0, 0, 0x20),
                },
                text,
            ),
        };
        if let Some(path) = super::window_menu::rounded_rect(
            r.loc.x as f32,
            r.loc.y as f32,
            r.size.w as f32,
            r.size.h as f32,
            8.0,
        ) {
            let mut paint = Paint { anti_alias: true, ..Paint::default() };
            paint.set_color(fill);
            pixmap.fill_path(&path, &paint, FillRule::Winding, s, None);
        }
        draw_label(
            &mut pixmap,
            scale,
            &Label {
                text: label,
                size: 13.0,
                weight: cosmic_text::Weight::MEDIUM,
                color,
                max_width: r.size.w as f32 - 8.0,
                x: r.loc.x as f32 + r.size.w as f32 / 2.0,
                center_y: r.loc.y as f32 + r.size.h as f32 / 2.0,
                centered: true,
            },
        );
    }
    pixmap
}

struct PickerGrab {
    start_data: PointerGrabStartData<State>,
}

impl PointerGrab<State> for PickerGrab {
    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(crate::shell::focus::PointerFocusTarget, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        handle.motion(data, None, event);
        let candle = &mut data.candle;
        if let Some(picker) = candle.share_picker.as_ref() {
            let hover = picker.button_at(candle, event.location);
            if hover != picker.hover {
                candle.share_picker.as_mut().expect("open").hover = hover;
                candle.queue_redraw_all();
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
        if data.candle.share_picker.is_none() {
            handle.unset_grab(self, data, event.serial, event.time, true);
            return;
        }
        if event.state == smithay::backend::input::ButtonState::Released {
            // Answering lets go of the pointer, so not from inside the grab.
            let pos = handle.current_location();
            let loop_handle = data.candle.loop_handle.clone();
            loop_handle.insert_idle(move |state| click(state, pos));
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
        // Something else took the pointer (a client's grab can't, but a
        // nested compositor or a backend change might): say no.
        if data.candle.share_picker.is_some() {
            let loop_handle = data.candle.loop_handle.clone();
            loop_handle.insert_idle(|state| answer(state, false));
        }
    }
}
