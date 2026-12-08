//! Snap assist, as on Windows: after a window snaps into one half of a
//! screen, the other half shows the other windows, and picking one snaps
//! it there.
//!
//! The windows are live thumbnails on a card filling the free half, like
//! the Alt+Tab switcher's. While it is open a pointer grab owns the
//! pointer: clicking a thumbnail picks that window, clicking anywhere else
//! closes it. The arrow keys, Tab, Return and Escape work too, and any
//! other key closes it and goes on as usual.

use smithay::{
    backend::renderer::{
        ImportAll, ImportMem, Renderer, Texture,
        element::memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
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
    output::Output,
    utils::{IsAlive, Logical, Point, Rectangle, SERIAL_COUNTER, Scale, Size},
};

use super::{
    output_for_window,
    snap::{self, Zone},
    switcher::{self, CacheKey, GAP, PAD, THUMB, ThumbnailElement},
    window_state,
};
use crate::state::{Candle, State};

/// Space between the card and the edges of the free half.
const MARGIN: i32 = 8;
/// Marks the assist's pointer grab (no real button starts it).
const GRAB_MARK: u32 = u32::MAX - 2;

pub struct SnapAssist {
    pub output: Output,
    /// The free half, where the picked window goes.
    pub zone: Zone,
    /// The window just snapped.
    snapped: Window,
    pub windows: Vec<Window>,
    /// Highlighted by the pointer or the keyboard.
    pub selected: Option<usize>,
    cache: Option<(CacheKey, MemoryRenderBuffer)>,
}

/// Where everything goes, relative to the output.
struct Layout {
    card: Rectangle<i32, Logical>,
    cells: Vec<Rectangle<i32, Logical>>,
    thumb: Size<i32, Logical>,
}

impl SnapAssist {
    fn layout(&self, candle: &Candle) -> Option<Layout> {
        let output_loc = candle.space.output_geometry(&self.output)?.loc;
        let free = snap::zone_area(candle, &self.output, self.zone);
        let card = Rectangle::new(
            free.loc - output_loc + Point::from((MARGIN, MARGIN)),
            (free.size - Size::from((2 * MARGIN, 2 * MARGIN))).clamp((1, 1), free.size),
        );
        let inner = card.size - Size::from((2 * PAD, 2 * PAD));
        let n = self.windows.len() as i32;
        // Full-size thumbnails if they fit, smaller ones if not.
        let mut step = 0;
        let (size, cells, thumb) = loop {
            let f = 1.0 - step as f64 * 0.05;
            let thumb = Size::from(((THUMB.0 as f64 * f) as i32, (THUMB.1 as f64 * f) as i32));
            let cols = ((inner.w + GAP) / (thumb.w + GAP)).max(1);
            let (size, cells) = switcher::grid(n, cols, thumb);
            if size.h <= inner.h || step == 14 {
                break (size, cells, thumb);
            }
            step += 1;
        };
        let origin = card.loc + Point::from(((card.size.w - size.w) / 2, (card.size.h - size.h) / 2));
        let cells = cells.into_iter().map(|c| Rectangle::new(c.loc + origin, c.size)).collect();
        Some(Layout { card, cells, thumb })
    }

    /// The thumbnail at `pos` (global).
    fn cell_at(&self, candle: &Candle, pos: Point<f64, Logical>) -> Option<usize> {
        let output_loc = candle.space.output_geometry(&self.output)?.loc;
        let local = pos - output_loc.to_f64();
        self.layout(candle)?.cells.iter().position(|c| c.to_f64().contains(local))
    }

    /// Whether `pos` (global) is on the card.
    fn contains(&self, candle: &Candle, pos: Point<f64, Logical>) -> bool {
        let Some(output_loc) = candle.space.output_geometry(&self.output).map(|g| g.loc) else {
            return false;
        };
        self.layout(candle).is_some_and(|l| l.card.to_f64().contains(pos - output_loc.to_f64()))
    }
}

/// `window` was just snapped into `zone` by the user: offer the other
/// windows for the other half, if it is free and there are any.
pub fn offer(state: &mut State, window: &Window, zone: Zone, keyboard: bool) {
    let candle = &mut state.candle;
    if !matches!(zone, Zone::Left | Zone::Right) || candle.lock_state.is_locked() {
        return;
    }
    let Some(output) = output_for_window(candle, window) else {
        return;
    };
    let free = zone.opposite_half();
    let taken =
        snap::snapped_on(candle, &output).iter().any(|(w, z)| w != window && z.is_left() == free.is_left());
    if taken {
        return;
    }
    let windows: Vec<Window> = switcher::candidates(candle)
        .into_iter()
        .filter(|w| w != window && window_state(w).fullscreen_output.is_none())
        .collect();
    if windows.is_empty() {
        return;
    }
    close(state);
    let candle = &mut state.candle;
    candle.snap_assist = Some(SnapAssist {
        output,
        zone: free,
        snapped: window.clone(),
        windows,
        selected: keyboard.then_some(0),
        cache: None,
    });
    candle.cursor.set_status(CursorImageStatus::Named(CursorIcon::Default));
    candle.queue_redraw_all();

    let pointer = candle.pointer.clone();
    let start_data =
        PointerGrabStartData { focus: None, button: GRAB_MARK, location: pointer.current_location() };
    pointer.set_grab(state, AssistGrab { start_data }, SERIAL_COUNTER.next_serial(), Focus::Clear);
}

/// Close it (and let go of the pointer).
pub fn close(state: &mut State) {
    if state.candle.snap_assist.take().is_none() {
        return;
    }
    state.candle.queue_redraw_all();
    let pointer = state.candle.pointer.clone();
    if pointer.grab_start_data().is_some_and(|d| d.button == GRAB_MARK) {
        pointer.unset_grab(state, SERIAL_COUNTER.next_serial(), smithay::backend::input::InputTime::now());
    }
}

/// Snap the `index`th window into the free half.
fn pick(state: &mut State, index: usize) {
    let Some(assist) = state.candle.snap_assist.as_ref() else {
        return;
    };
    let (window, zone, output) = (assist.windows.get(index).cloned(), assist.zone, assist.output.clone());
    close(state);
    let Some(window) = window.filter(|w| w.alive()) else {
        return;
    };
    let candle = &mut state.candle;
    super::activate_window(candle, &window);
    snap::snap_on(candle, &window, Some(zone), &output);
}

/// Drop it when the window that was snapped leaves its half, or goes.
pub fn refresh(state: &mut State) {
    let Some(assist) = state.candle.snap_assist.as_mut() else {
        return;
    };
    assist.windows.retain(|w| w.alive());
    let snapped = window_state(&assist.snapped).snapped;
    if assist.windows.is_empty()
        || !assist.snapped.alive()
        || snapped.is_none_or(|z| z.is_left() == assist.zone.is_left())
    {
        close(state);
    }
}

/// Keys while it is open; false for keys it doesn't use (which close it).
pub fn handle_key(state: &mut State, keysym: Keysym) -> bool {
    let Some(assist) = state.candle.snap_assist.as_mut() else {
        return false;
    };
    let n = assist.windows.len();
    let step = |forward: bool| {
        Some(match assist.selected {
            None if forward => 0,
            None => n - 1,
            Some(i) if forward => (i + 1) % n,
            Some(i) => (i + n - 1) % n,
        })
    };
    match keysym {
        Keysym::Escape => close(state),
        Keysym::Right | Keysym::Down | Keysym::Tab => assist.selected = step(true),
        Keysym::Left | Keysym::Up | Keysym::ISO_Left_Tab => assist.selected = step(false),
        Keysym::Return | Keysym::KP_Enter | Keysym::space => match assist.selected {
            Some(index) => pick(state, index),
            None => close(state),
        },
        _ => {
            close(state);
            return false;
        }
    }
    state.candle.queue_redraw_all();
    true
}

/// Whether it uses `keysym` (otherwise it closes and the key goes on).
pub fn takes_key(keysym: Keysym) -> bool {
    matches!(
        keysym,
        Keysym::Escape
            | Keysym::Right
            | Keysym::Down
            | Keysym::Tab
            | Keysym::Left
            | Keysym::Up
            | Keysym::ISO_Left_Tab
            | Keysym::Return
            | Keysym::KP_Enter
            | Keysym::space
    )
}

/// A touch while it is open: pick the touched window, or close.
pub fn handle_touch(state: &mut State, pos: Point<f64, Logical>) -> bool {
    let Some(assist) = state.candle.snap_assist.as_ref() else {
        return false;
    };
    match assist.cell_at(&state.candle, pos) {
        Some(index) => pick(state, index),
        None => close(state),
    }
    true
}

/// The card's area on `output`, for blurring behind it.
pub fn card_area(candle: &Candle, output: &Output) -> Option<Rectangle<i32, Logical>> {
    let assist = candle.snap_assist.as_ref().filter(|a| a.output == *output)?;
    Some(assist.layout(candle)?.card)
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
    let dark = candle.dark;
    let layout = candle.snap_assist.as_ref().filter(|a| a.output == *output)?.layout(candle)?;
    let assist = candle.snap_assist.as_mut()?;
    let mut thumbnails = Vec::new();
    for (window, cell) in assist.windows.iter().zip(&layout.cells) {
        thumbnails.extend(switcher::thumbnail(window, renderer, cell.loc, layout.thumb, scale));
    }
    let titles = assist.windows.iter().map(switcher::title).collect();
    let card = switcher::card_element(
        &mut assist.cache,
        renderer,
        layout.card,
        &layout.cells,
        layout.thumb,
        assist.selected,
        titles,
        dark,
        scale,
    )?;
    Some((thumbnails, card))
}

struct AssistGrab {
    start_data: PointerGrabStartData<State>,
}

impl PointerGrab<State> for AssistGrab {
    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(crate::shell::focus::PointerFocusTarget, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        handle.motion(data, None, event);
        let candle = &mut data.candle;
        if let Some(assist) = candle.snap_assist.as_ref() {
            let hover = assist.cell_at(candle, event.location);
            if hover.is_some() && hover != assist.selected {
                candle.snap_assist.as_mut().expect("open").selected = hover;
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
        let location = handle.current_location();
        let Some(assist) = data.candle.snap_assist.as_ref() else {
            handle.unset_grab(self, data, event.serial, event.time, true);
            return;
        };
        let cell = assist.cell_at(&data.candle, location);
        let inside = assist.contains(&data.candle, location);
        let pressed = event.state == smithay::backend::input::ButtonState::Pressed;
        if pressed && !inside {
            // A click elsewhere closes it, and goes nowhere else.
            handle.unset_grab(self, data, event.serial, event.time, true);
        } else if !pressed && let Some(index) = cell {
            // Picking lets go of the pointer, so not from inside the grab.
            let loop_handle = data.candle.loop_handle.clone();
            loop_handle.insert_idle(move |state| pick(state, index));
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
        if data.candle.snap_assist.take().is_some() {
            data.candle.queue_redraw_all();
        }
    }
}
