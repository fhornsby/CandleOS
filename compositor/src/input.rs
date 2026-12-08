//! Input event processing: key bindings, pointer, touch, tablets, gestures.

use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, AxisSource, ButtonState, Device, DeviceCapability, Event,
        GestureBeginEvent, GestureEndEvent, GesturePinchUpdateEvent as _, GestureSwipeUpdateEvent as _,
        InputBackend, InputEvent, KeyState, KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent,
        PointerMotionEvent, ProximityState, TabletToolButtonEvent, TabletToolEvent, TabletToolProximityEvent,
        TabletToolTipEvent, TabletToolTipState, TouchEvent,
    },
    desktop::{Window, WindowSurfaceType, layer_map_for_output},
    input::{
        keyboard::{FilterResult, Keycode, Keysym, keysyms},
        pointer::{
            AxisFrame, ButtonEvent, GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
            GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent,
            GestureSwipeUpdateEvent, MotionEvent, RelativeMotionEvent,
        },
        tablet::{TabletDescriptor, TabletSeatTrait},
        touch::{DownEvent, UpEvent},
    },
    output::Output,
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER},
    wayland::{
        input_method::InputMethodSeat,
        keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitorSeat,
        pointer_constraints::{PointerConstraint, with_pointer_constraint},
        seat::WaylandFocus,
        shell::wlr_layer::{KeyboardInteractivity, Layer},
        virtual_keyboard::{VirtualKeyboardBackend, VirtualKeyboardSpecialEvent},
    },
};
use tracing::{debug, info, warn};

use crate::{
    config::Action,
    shell::{self, WindowExt, focus::PointerFocusTarget},
    state::{Candle, State},
};

/// Actions triggered by key presses, including the non-configurable ones.
#[derive(Debug, Clone)]
enum KeyAction {
    Bound(Action),
    VtSwitch(i32),
    /// Navigation in the open window menu.
    WindowMenu(Keysym),
    /// Move along in the Alt+Tab switcher (forward or back), switch, or
    /// close it.
    SwitcherMove(bool),
    SwitcherCommit,
    SwitcherCancel,
    /// Navigation in snap assist.
    SnapAssist(Keysym),
    /// The share picker's keys.
    SharePicker(Keysym),
}

pub fn process_input_event<B: InputBackend>(state: &mut State, event: InputEvent<B>) {
    // Any real input counts as user activity for idle management.
    let is_activity = !matches!(
        event,
        InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. } | InputEvent::Special(_)
    );
    if is_activity {
        let seat = state.candle.seat.clone();
        state.candle.idle_notifier_state.notify_activity(&seat);
        crate::screen_power::activity(state);
    }

    match event {
        InputEvent::Keyboard { event } => on_keyboard::<B>(state, event),
        InputEvent::PointerMotion { event } => on_pointer_motion::<B>(state, event),
        InputEvent::PointerMotionAbsolute { event } => on_pointer_motion_absolute::<B>(state, event),
        InputEvent::PointerButton { event } => on_pointer_button::<B>(state, event),
        InputEvent::PointerAxis { event } => on_pointer_axis::<B>(state, event),
        InputEvent::TouchDown { event } => on_touch_down::<B>(state, event),
        InputEvent::TouchUp { event } => on_touch_up::<B>(state, event),
        InputEvent::TouchMotion { event } => on_touch_motion::<B>(state, event),
        InputEvent::TouchFrame { .. } => {
            if let Some(touch) = state.candle.seat.get_touch() {
                touch.frame(state);
            }
        }
        InputEvent::TouchCancel { .. } => {
            if let Some(touch) = state.candle.seat.get_touch() {
                touch.cancel(state);
            }
        }
        InputEvent::GestureSwipeBegin { event } => {
            let pointer = state.candle.pointer.clone();
            pointer.gesture_swipe_begin(
                state,
                &GestureSwipeBeginEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time(),
                    fingers: event.fingers(),
                },
            );
        }
        InputEvent::GestureSwipeUpdate { event } => {
            let pointer = state.candle.pointer.clone();
            pointer.gesture_swipe_update(
                state,
                &GestureSwipeUpdateEvent { time: event.time(), delta: event.delta() },
            );
        }
        InputEvent::GestureSwipeEnd { event } => {
            let pointer = state.candle.pointer.clone();
            pointer.gesture_swipe_end(
                state,
                &GestureSwipeEndEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time(),
                    cancelled: event.cancelled(),
                },
            );
        }
        InputEvent::GesturePinchBegin { event } => {
            let pointer = state.candle.pointer.clone();
            pointer.gesture_pinch_begin(
                state,
                &GesturePinchBeginEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time(),
                    fingers: event.fingers(),
                },
            );
        }
        InputEvent::GesturePinchUpdate { event } => {
            let pointer = state.candle.pointer.clone();
            pointer.gesture_pinch_update(
                state,
                &GesturePinchUpdateEvent {
                    time: event.time(),
                    delta: event.delta(),
                    scale: event.scale(),
                    rotation: event.rotation(),
                },
            );
        }
        InputEvent::GesturePinchEnd { event } => {
            let pointer = state.candle.pointer.clone();
            pointer.gesture_pinch_end(
                state,
                &GesturePinchEndEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time(),
                    cancelled: event.cancelled(),
                },
            );
        }
        InputEvent::GestureHoldBegin { event } => {
            let pointer = state.candle.pointer.clone();
            pointer.gesture_hold_begin(
                state,
                &GestureHoldBeginEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time(),
                    fingers: event.fingers(),
                },
            );
        }
        InputEvent::GestureHoldEnd { event } => {
            let pointer = state.candle.pointer.clone();
            pointer.gesture_hold_end(
                state,
                &GestureHoldEndEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time(),
                    cancelled: event.cancelled(),
                },
            );
        }
        InputEvent::TabletToolAxis { event } => on_tablet_tool_axis::<B>(state, event),
        InputEvent::TabletToolProximity { event } => on_tablet_tool_proximity::<B>(state, event),
        InputEvent::TabletToolTip { event } => on_tablet_tool_tip::<B>(state, event),
        InputEvent::TabletToolButton { event } => on_tablet_tool_button::<B>(state, event),
        InputEvent::DeviceAdded { device } => on_device_added::<B>(state, device),
        InputEvent::DeviceRemoved { device } => on_device_removed::<B>(state, device),
        InputEvent::SwitchToggle { .. } | InputEvent::Special(_) => {}
    }
}

// -------------------------------------------------------------------------
// Keyboard
// -------------------------------------------------------------------------

fn on_keyboard<B: InputBackend>(state: &mut State, event: B::KeyboardKeyEvent) {
    // A virtual keyboard may have replaced the keymap; physical keys are
    // always interpreted with the configured one.
    if state.candle.keymap_overridden {
        state.candle.keymap_overridden = false;
        restore_keymap(state);
    }
    handle_key(state, event.key_code(), event.state(), Event::time(&event));
}

/// A key press or release, through the compositor's key bindings and on to
/// the focused client.
fn handle_key(
    state: &mut State,
    keycode: Keycode,
    key_state: KeyState,
    time: smithay::backend::input::InputTime,
) {
    let serial = SERIAL_COUNTER.next_serial();
    let keyboard = state.candle.keyboard.clone();

    let mut tapped = None;
    let mut repeat = None;
    let mut switch_now = false;
    let mut close_assist = false;
    let action = keyboard.input(state, keycode, key_state, serial, time, |state, mods, handle| {
        let candle = &mut state.candle;
        // Letting go of Alt picks the window in the switcher; the release
        // itself still goes to the client that saw the press.
        if candle.switcher.is_some() && !mods.alt {
            switch_now = true;
        }
        // The screen reader's keys (its modifier and what is typed with it)
        // go to it alone; VT switching stays the user's escape hatch.
        let modified = handle.modified_sym();
        if !(keysyms::KEY_XF86Switch_VT_1..=keysyms::KEY_XF86Switch_VT_12).contains(&modified.raw()) {
            let event = crate::a11y::KeyEvent {
                released: key_state == KeyState::Released,
                state: mods.serialized.depressed | mods.serialized.latched | mods.serialized.locked,
                keysym: modified.raw(),
                unichar: modified.key_char().map_or(0, u32::from),
                keycode: keycode.raw() as u16,
            };
            let delay =
                std::time::Duration::from_millis(candle.config.input.keyboard.repeat_delay.max(0) as u64);
            if candle.a11y_keyboard.key(event, delay) {
                candle.suppressed_keys.remove(&keycode);
                return FilterResult::Intercept(None);
            }
        }

        if key_state == KeyState::Released {
            if candle.super_tap.take_if(|k| *k == keycode).is_some()
                && let Some(action) = candle.config.keybindings.super_tap()
            {
                // The press went to the client, so the release must too.
                tapped = Some(action.clone());
            }
            return if candle.suppressed_keys.remove(&keycode) {
                FilterResult::Intercept(None)
            } else {
                FilterResult::Forward
            };
        }
        candle.super_tap = None;

        // VT switching works even on the lock screen and cannot be
        // inhibited: it is the user's escape hatch.
        let modified = handle.modified_sym().raw();
        if (keysyms::KEY_XF86Switch_VT_1..=keysyms::KEY_XF86Switch_VT_12).contains(&modified) {
            candle.suppressed_keys.insert(keycode);
            let vt = (modified - keysyms::KEY_XF86Switch_VT_1 + 1) as i32;
            return FilterResult::Intercept(Some(KeyAction::VtSwitch(vt)));
        }

        // Volume, brightness and playback keys work everywhere, the lock
        // screen and fullscreen games included.
        let sym: Keysym = handle.raw_latin_sym_or_raw_current_sym().unwrap_or_else(|| handle.modified_sym());
        if is_media_key(sym)
            && let Some(action) = candle.config.keybindings.action_for(mods, sym)
        {
            candle.suppressed_keys.insert(keycode);
            if repeats(sym) {
                repeat = Some(action.clone());
            }
            return FilterResult::Intercept(Some(KeyAction::Bound(action.clone())));
        }

        if candle.lock_state.is_locked() || shortcuts_inhibited(candle) {
            // The screen reader can be turned on anywhere, so a blind user
            // can unlock the computer or leave a fullscreen game.
            if let Some(action) = candle.config.keybindings.action_for(mods, sym)
                && action.is_screen_reader_toggle()
            {
                candle.suppressed_keys.insert(keycode);
                return FilterResult::Intercept(Some(KeyAction::Bound(action.clone())));
            }
            return FilterResult::Forward;
        }

        // The share picker takes every key until it is answered.
        if candle.share_picker.is_some() {
            candle.suppressed_keys.insert(keycode);
            return FilterResult::Intercept(Some(KeyAction::SharePicker(sym)));
        }

        // The switcher takes the keyboard while Alt is held.
        if candle.switcher.is_some() {
            candle.suppressed_keys.insert(keycode);
            let sym = handle.raw_latin_sym_or_raw_current_sym().unwrap_or_else(|| handle.modified_sym());
            return FilterResult::Intercept(Some(match sym {
                Keysym::Tab | Keysym::ISO_Left_Tab => KeyAction::SwitcherMove(!mods.shift),
                Keysym::Right | Keysym::Down => KeyAction::SwitcherMove(true),
                Keysym::Left | Keysym::Up => KeyAction::SwitcherMove(false),
                Keysym::Return | Keysym::KP_Enter | Keysym::space => KeyAction::SwitcherCommit,
                Keysym::Escape => KeyAction::SwitcherCancel,
                _ => return FilterResult::Intercept(None),
            }));
        }

        // Snap assist takes the keys it uses; any other closes it.
        if candle.snap_assist.is_some() {
            if !mods.logo && shell::snap_assist::takes_key(sym) {
                candle.suppressed_keys.insert(keycode);
                return FilterResult::Intercept(Some(KeyAction::SnapAssist(sym)));
            }
            close_assist = true;
        }

        // The window menu takes the keyboard while it is open.
        if candle.window_menu.is_some() {
            candle.suppressed_keys.insert(keycode);
            return FilterResult::Intercept(Some(KeyAction::WindowMenu(handle.modified_sym())));
        }

        if matches!(sym, Keysym::Super_L | Keysym::Super_R) && !mods.ctrl && !mods.alt && !mods.shift {
            candle.super_tap = Some(keycode);
            return FilterResult::Forward;
        }
        if let Some(action) = candle.config.keybindings.action_for(mods, sym) {
            candle.suppressed_keys.insert(keycode);
            return FilterResult::Intercept(Some(KeyAction::Bound(action.clone())));
        }
        FilterResult::Forward
    });

    if key_state == KeyState::Released
        && let Some((_, token)) = state.candle.binding_repeat.take_if(|(k, _)| *k == keycode)
    {
        state.candle.loop_handle.remove(token);
    }
    if close_assist {
        shell::snap_assist::close(state);
    }
    if let Some(Some(action)) = action {
        run_action(state, action);
    }
    if switch_now {
        shell::switcher::commit(&mut state.candle);
    }
    if let Some(action) = tapped {
        run_action(state, KeyAction::Bound(action));
    }
    if let Some(action) = repeat {
        start_binding_repeat(state, keycode, action);
    }
}

/// Keys for the volume, brightness and the music player.
fn is_media_key(sym: Keysym) -> bool {
    matches!(
        sym,
        Keysym::XF86_AudioRaiseVolume
            | Keysym::XF86_AudioLowerVolume
            | Keysym::XF86_AudioMute
            | Keysym::XF86_AudioMicMute
            | Keysym::XF86_MonBrightnessUp
            | Keysym::XF86_MonBrightnessDown
            | Keysym::XF86_AudioPlay
            | Keysym::XF86_AudioPause
            | Keysym::XF86_AudioNext
            | Keysym::XF86_AudioPrev
            | Keysym::XF86_AudioStop
    )
}

/// Media keys that keep acting while held, at the keyboard repeat rate.
fn repeats(sym: Keysym) -> bool {
    matches!(
        sym,
        Keysym::XF86_AudioRaiseVolume
            | Keysym::XF86_AudioLowerVolume
            | Keysym::XF86_MonBrightnessUp
            | Keysym::XF86_MonBrightnessDown
    )
}

/// Repeat a held key's bound action until the key is released. Clients
/// repeat keys themselves; bindings never reach them, so the compositor
/// does it here (more slowly than typing, as each step spawns a command).
fn start_binding_repeat(state: &mut State, keycode: Keycode, action: Action) {
    use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
    let candle = &mut state.candle;
    if let Some((_, token)) = candle.binding_repeat.take() {
        candle.loop_handle.remove(token);
    }
    let keyboard = &candle.config.input.keyboard;
    let delay = std::time::Duration::from_millis(keyboard.repeat_delay.max(100) as u64);
    let interval = std::time::Duration::from_millis((1000 / keyboard.repeat_rate.clamp(1, 10)) as u64);
    let timer = candle.loop_handle.insert_source(Timer::from_duration(delay), move |_, _, state| {
        if state.candle.binding_repeat.is_none_or(|(k, _)| k != keycode) {
            return TimeoutAction::Drop;
        }
        run_action(state, KeyAction::Bound(action.clone()));
        TimeoutAction::ToDuration(interval)
    });
    match timer {
        Ok(token) => candle.binding_repeat = Some((keycode, token)),
        Err(err) => warn!("Cannot repeat the key binding: {err}"),
    }
}

fn shortcuts_inhibited(candle: &Candle) -> bool {
    candle
        .keyboard
        .current_focus()
        .and_then(|focus| focus.wl_surface().map(|s| s.into_owned()))
        .and_then(|surface| candle.seat.keyboard_shortcuts_inhibitor_for_surface(&surface))
        .is_some_and(|inhibitor| inhibitor.is_active())
}

fn run_action(state: &mut State, action: KeyAction) {
    let candle = &mut state.candle;
    match action {
        KeyAction::WindowMenu(keysym) => {
            crate::shell::window_menu::handle_key(state, keysym);
        }
        KeyAction::SwitcherMove(forward) => shell::switcher::advance(candle, forward),
        KeyAction::SwitcherCommit => shell::switcher::commit(candle),
        KeyAction::SwitcherCancel => shell::switcher::cancel(candle),
        KeyAction::SnapAssist(keysym) => {
            shell::snap_assist::handle_key(state, keysym);
        }
        KeyAction::SharePicker(keysym) => shell::share_picker::handle_key(state, keysym),
        KeyAction::VtSwitch(vt) => {
            info!(vt, "Switching VT");
            state.backend.change_vt(vt);
        }
        KeyAction::Bound(action) => match action {
            Action::Quit => {
                info!("Quit requested by key binding");
                candle.loop_signal.stop();
            }
            Action::Spawn(command) => candle.spawn(&command),
            Action::CloseWindow => {
                if let Some(window) = candle.focused_window.clone() {
                    window.close();
                }
            }
            Action::ToggleMaximize => {
                if let Some(window) = candle.focused_window.clone() {
                    shell::toggle_maximized(candle, &window);
                }
            }
            Action::ToggleFullscreen => {
                if let Some(window) = candle.focused_window.clone() {
                    shell::toggle_fullscreen(candle, &window);
                }
            }
            Action::Minimize => {
                if let Some(window) = candle.focused_window.clone() {
                    shell::minimize(candle, &window);
                }
            }
            Action::SnapLeft | Action::SnapRight | Action::SnapUp | Action::SnapDown => {
                if let Some(window) = candle.focused_window.clone() {
                    use shell::snap;
                    match action {
                        Action::SnapLeft | Action::SnapRight => {
                            snap::snap_side(candle, &window, action == Action::SnapLeft);
                            let zone = shell::window_state(&window).snapped;
                            if let Some(zone) = zone {
                                shell::snap_assist::offer(state, &window, zone, true);
                            }
                        }
                        Action::SnapUp => snap::snap_up(candle, &window),
                        _ => snap::snap_down(candle, &window),
                    }
                }
            }
            Action::WorkspaceNext => shell::workspaces::switch_by(candle, 1),
            Action::WorkspacePrevious => shell::workspaces::switch_by(candle, -1),
            Action::WorkspaceNew => shell::workspaces::add(candle),
            Action::WorkspaceClose => {
                let index = candle.workspaces.active();
                shell::workspaces::remove(candle, index);
            }
            Action::MoveToWorkspaceNext | Action::MoveToWorkspacePrevious => {
                if let Some(window) = candle.focused_window.clone() {
                    let delta = if matches!(action, Action::MoveToWorkspaceNext) { 1 } else { -1 };
                    shell::workspaces::move_window_by(candle, &window, delta);
                }
            }
            Action::FocusNextWindow => shell::switcher::advance(candle, true),
            Action::FocusPreviousWindow => shell::switcher::advance(candle, false),
            Action::Screenshot => crate::screenshot::take(state, false),
            Action::ScreenshotWindow => crate::screenshot::take(state, true),
            Action::Terminal => match crate::utils::find_terminal(&candle.spawn_env) {
                Some(terminal) => candle.spawn(&[terminal.to_owned()]),
                None => warn!(tried = ?crate::utils::TERMINALS, "No terminal installed"),
            },
            Action::None => {}
        },
    }
}

/// `CANDLE_TEST_VIRTUAL_KEYS=1` lets virtual keyboards (wtype) trigger key
/// bindings, so automated tests can press Alt+Tab. Never set it otherwise:
/// any client could then drive the compositor.
static TEST_VIRTUAL_KEYS: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var_os("CANDLE_TEST_VIRTUAL_KEYS").is_some_and(|v| v == "1"));

pub fn process_virtual_keyboard_event(state: &mut State, event: InputEvent<VirtualKeyboardBackend>) {
    let keyboard = state.candle.keyboard.clone();
    match event {
        // A virtual keyboard's keycodes only mean something under its own
        // keymap, so activate it before processing its events.
        InputEvent::DeviceAdded { device }
        | InputEvent::Special(VirtualKeyboardSpecialEvent::KeymapChanged { device }) => {
            if let Some(keymap) = device.keymap() {
                match keyboard.set_keymap_from_string(state, keymap.to_string()) {
                    Ok(()) => state.candle.keymap_overridden = true,
                    Err(err) => warn!("Failed to apply virtual keyboard keymap: {err:?}"),
                }
            }
        }
        InputEvent::Keyboard { event } if *TEST_VIRTUAL_KEYS => {
            // For automated tests only: let virtual keys reach the bindings.
            handle_key(state, event.key_code(), event.state(), Event::time(&event));
        }
        InputEvent::Keyboard { event } => {
            // Virtual keyboards (on-screen keyboards, remote input) type
            // text; they never trigger compositor bindings or VT switches.
            let serial = SERIAL_COUNTER.next_serial();
            let time = Event::time(&event);
            keyboard.input::<(), _>(state, event.key_code(), event.state(), serial, time, |_, _, _| {
                FilterResult::Forward
            });
        }
        InputEvent::Special(VirtualKeyboardSpecialEvent::Modifiers {
            mods_depressed,
            mods_latched,
            mods_locked,
            group,
            ..
        }) => {
            keyboard.with_xkb_state(state, |mut context| {
                context.set_modifier_mask(mods_depressed, mods_latched, mods_locked, group)
            });
            // An on-screen keyboard letting go of Alt picks the window.
            if state.candle.switcher.is_some() && !keyboard.modifier_state().alt {
                shell::switcher::commit(&mut state.candle);
            }
        }
        _ => {}
    }
}

/// Restore the configured keymap (after a virtual keyboard replaced it).
fn restore_keymap(state: &mut State) {
    let keyboard = state.candle.keyboard.clone();
    let config = state.candle.config.input.keyboard.clone();
    if let Err(err) = keyboard.set_xkb_config(state, config.xkb_config()) {
        warn!("Failed to restore keymap: {err:?}");
    }
}

// -------------------------------------------------------------------------
// Pointer
// -------------------------------------------------------------------------

/// The surface under a global position, and that surface's origin in
/// global coordinates.
pub fn surface_under(
    candle: &Candle,
    pos: Point<f64, Logical>,
) -> Option<(PointerFocusTarget, Point<f64, Logical>)> {
    let output = candle.space.output_under(pos).next()?.clone();
    let output_geo = candle.space.output_geometry(&output)?;

    if candle.lock_state.is_locked() {
        let lock = candle.output_state.get(&output)?.lock_surface.as_ref()?;
        let local = pos - output_geo.loc.to_f64();
        return smithay::desktop::utils::under_from_surface_tree(
            lock.wl_surface(),
            local,
            (0, 0),
            WindowSurfaceType::ALL,
        )
        .map(|(surface, loc)| (PointerFocusTarget::from(surface), (loc + output_geo.loc).to_f64()));
    }

    let map = layer_map_for_output(&output);
    let layer_under = |layer: Layer| {
        let local = pos - output_geo.loc.to_f64();
        map.layer_under(layer, local).and_then(|surface| {
            let layer_loc = map.layer_geometry(surface)?.loc;
            surface
                .surface_under(local - layer_loc.to_f64(), WindowSurfaceType::ALL)
                .map(|(s, loc)| (PointerFocusTarget::from(s), (loc + layer_loc + output_geo.loc).to_f64()))
        })
    };
    let window_under = |window: &Window, render_loc: Point<i32, Logical>| {
        window.surface_under(pos - render_loc.to_f64(), WindowSurfaceType::ALL).map(|(surface, loc)| {
            let target = match window.x11_surface() {
                Some(x11) => PointerFocusTarget::X11Surface(x11.clone()),
                None => PointerFocusTarget::WlSurface(surface),
            };
            (target, (loc + render_loc).to_f64())
        })
    };

    if let Some(hit) = layer_under(Layer::Overlay) {
        return Some(hit);
    }
    // Override-redirect X11 windows (menus) sit above panels.
    let element = candle.space.element_under(pos);
    if let Some((window, render_loc)) = element
        && smithay::desktop::space::SpaceElement::z_index(window)
            > smithay::desktop::space::RenderZindex::Top as u8
        && let Some(hit) = window_under(window, render_loc)
    {
        return Some(hit);
    }
    if let Some(fullscreen) = shell::fullscreen_window_on(candle, &output) {
        let location = candle.space.element_location(&fullscreen)?;
        let render_loc = location - fullscreen.geometry().loc;
        return window_under(&fullscreen, render_loc);
    }
    if let Some(hit) = layer_under(Layer::Top) {
        return Some(hit);
    }
    if let Some((window, part)) = window_under_with_frame(candle, pos) {
        if part.is_some() {
            let origin = shell::decorations::frame_geometry(candle, &window)?.loc.to_f64();
            return Some((
                PointerFocusTarget::Decoration(shell::decorations::DecorationTarget(window)),
                origin,
            ));
        }
        let render_loc = candle.space.element_location(&window)? - window.geometry().loc;
        if let Some(hit) = window_under(&window, render_loc) {
            return Some(hit);
        }
    }
    layer_under(Layer::Bottom).or_else(|| layer_under(Layer::Background))
}

/// The topmost regular window under `pos`, counting its server-side
/// decorations (title bar, resize border) as part of it. The second value
/// says which decoration part was hit, `None` for the content.
pub fn window_under_with_frame(
    candle: &Candle,
    pos: Point<f64, Logical>,
) -> Option<(Window, Option<shell::decorations::Part>)> {
    use smithay::desktop::space::{RenderZindex, SpaceElement};
    for window in candle.space.elements().rev() {
        if SpaceElement::z_index(window) > RenderZindex::Top as u8 {
            continue;
        }
        if let Some(part) = shell::decorations::hit_test(candle, window, pos) {
            return Some((window.clone(), Some(part)));
        }
        let Some(location) = candle.space.element_location(window) else {
            continue;
        };
        let render_loc = location - window.geometry().loc;
        let local = pos - render_loc.to_f64();
        if window.bbox().to_f64().contains(local) && window.is_in_input_region(&local) {
            return Some((window.clone(), None));
        }
    }
    None
}

/// Global location of a surface's origin, for windows, popups and layer
/// surfaces.
pub fn surface_global_location(candle: &Candle, surface: &WlSurface) -> Option<Point<f64, Logical>> {
    let root = shell::root_surface(surface);
    if let Some(window) = candle.mapped_window_for_surface(&root) {
        let loc = candle.space.element_location(&window)? - window.geometry().loc;
        return Some(loc.to_f64());
    }
    if let Some((output, layer)) = candle.layer_for_surface(&root) {
        let map = layer_map_for_output(&output);
        let geo = map.layer_geometry(&layer)?;
        let output_loc = candle.space.output_geometry(&output)?.loc;
        return Some((geo.loc + output_loc).to_f64());
    }
    None
}

/// Keep the pointer inside the union of outputs, even for layouts with
/// gaps or different heights.
fn clamp_to_outputs(candle: &Candle, pos: Point<f64, Logical>) -> Point<f64, Logical> {
    let rects: Vec<Rectangle<f64, Logical>> =
        candle.space.outputs().filter_map(|o| candle.space.output_geometry(o)).map(|r| r.to_f64()).collect();
    if rects.is_empty() || rects.iter().any(|r| r.contains(pos)) {
        return pos;
    }
    rects
        .iter()
        .map(|r| {
            let x = pos.x.clamp(r.loc.x, r.loc.x + r.size.w - 1.0);
            let y = pos.y.clamp(r.loc.y, r.loc.y + r.size.h - 1.0);
            Point::from((x, y))
        })
        .min_by(|a, b| {
            let da = (a.x - pos.x).powi(2) + (a.y - pos.y).powi(2);
            let db = (b.x - pos.x).powi(2) + (b.y - pos.y).powi(2);
            da.total_cmp(&db)
        })
        .unwrap_or(pos)
}

fn on_pointer_motion<B: InputBackend>(state: &mut State, event: B::PointerMotionEvent) {
    let candle = &mut state.candle;
    let pointer = candle.pointer.clone();
    let mut location = pointer.current_location();
    let serial = SERIAL_COUNTER.next_serial();
    let under = surface_under(candle, location);

    let mut locked = false;
    let mut confine_region = None;
    let mut confined = false;
    if let Some((surface, surface_loc)) =
        under.as_ref().and_then(|(target, loc)| Some((target.wl_surface()?.into_owned(), *loc)))
    {
        with_pointer_constraint(&surface, &pointer, |constraint| match constraint {
            Some(constraint) if constraint.is_active() => {
                // A constraint only applies while the pointer is in its region.
                if !constraint
                    .region()
                    .is_none_or(|region| region.contains((location - surface_loc).to_i32_round()))
                {
                    return;
                }
                match &*constraint {
                    PointerConstraint::Locked(_) => locked = true,
                    PointerConstraint::Confined(confine) => {
                        confined = true;
                        confine_region = confine.region().cloned();
                    }
                }
            }
            _ => {}
        });
    }

    pointer.relative_motion(
        state,
        under.clone(),
        &RelativeMotionEvent {
            delta: event.delta(),
            delta_unaccel: event.delta_unaccel(),
            time: event.time(),
        },
    );

    if locked {
        pointer.frame(state);
        return;
    }

    let candle = &mut state.candle;
    let target = clamp_to_outputs(candle, location + event.delta());
    let mut delta = target - location;

    if confined && let Some((_, surface_loc)) = &under {
        let inside = |p: Point<f64, Logical>| {
            let local = (p - *surface_loc).to_i32_round();
            match &confine_region {
                Some(region) => region.contains(local),
                None => true,
            }
        };
        if !inside(location + Point::from((delta.x, 0.0))) {
            delta.x = 0.0;
        }
        if !inside(location + Point::from((0.0, delta.y))) {
            delta.y = 0.0;
        }
    }
    location += delta;

    let new_under = surface_under(candle, location);
    if confined
        && let Some((surface, _)) = &under
        && new_under.as_ref().and_then(|(t, _)| t.wl_surface()) != surface.wl_surface()
    {
        pointer.frame(state);
        return;
    }

    pointer.motion(state, new_under.clone(), &MotionEvent { location, serial, time: event.time() });
    pointer.frame(state);
    after_pointer_moved(state, new_under);
}

fn on_pointer_motion_absolute<B: InputBackend>(state: &mut State, event: B::PointerMotionAbsoluteEvent) {
    let candle = &state.candle;
    // Windowed backends have exactly one output that matches the host
    // window; otherwise absolute devices span the whole layout.
    let area = if state.backend.is_windowed() {
        candle.space.outputs().next().and_then(|o| candle.space.output_geometry(o))
    } else {
        candle.space.outputs().filter_map(|o| candle.space.output_geometry(o)).reduce(|a, b| a.merge(b))
    };
    let Some(area) = area else {
        return;
    };
    let location = event.position_transformed(area.size) + area.loc.to_f64();
    let location = clamp_to_outputs(candle, location);
    let under = surface_under(candle, location);
    let pointer = candle.pointer.clone();
    pointer.motion(
        state,
        under.clone(),
        &MotionEvent { location, serial: SERIAL_COUNTER.next_serial(), time: event.time() },
    );
    pointer.frame(state);
    after_pointer_moved(state, under);
}

fn after_pointer_moved(state: &mut State, under: Option<(PointerFocusTarget, Point<f64, Logical>)>) {
    state.candle.last_pointer_motion = std::time::Instant::now();
    if let Some(surface) = under.and_then(|(t, _)| t.wl_surface().map(|s| s.into_owned())) {
        maybe_activate_pointer_constraint(state, &surface);
    }
    // The cursor moved: every output it was or is on needs a repaint.
    state.candle.queue_redraw_all();
}

/// Activate a pending pointer constraint once the pointer is inside its
/// region on the focused surface.
pub fn maybe_activate_pointer_constraint(state: &mut State, surface: &WlSurface) {
    let candle = &state.candle;
    let pointer = candle.pointer.clone();
    let Some(origin) = surface_global_location(candle, surface) else {
        return;
    };
    // Only the surface with keyboard focus may constrain the pointer.
    let focused_client =
        candle.keyboard.current_focus().and_then(|f| f.wl_surface().and_then(|s| s.client()));
    if focused_client != surface.client() {
        return;
    }
    let local = (pointer.current_location() - origin).to_i32_round();
    with_pointer_constraint(surface, &pointer, |constraint| {
        if let Some(constraint) = constraint
            && !constraint.is_active()
            && constraint.region().is_none_or(|region| region.contains(local))
        {
            constraint.activate();
        }
    });
}

fn on_pointer_button<B: InputBackend>(state: &mut State, event: B::PointerButtonEvent) {
    let serial = SERIAL_COUNTER.next_serial();
    let button = event.button_code();
    let button_state = event.state();
    let pointer = state.candle.pointer.clone();
    // Super+click (e.g. a window move) is not a Super tap.
    state.candle.super_tap = None;

    if button_state == ButtonState::Pressed && !pointer.is_grabbed() {
        let location = pointer.current_location();
        focus_under(&mut state.candle, location);
        // Apply right away so the keyboard enter precedes the click.
        state.update_keyboard_focus();
    }

    pointer.button(state, &ButtonEvent { button, state: button_state, serial, time: event.time() });
    pointer.frame(state);
}

/// Click-to-focus: give keyboard focus to what is under `location`.
fn focus_under(candle: &mut Candle, location: Point<f64, Logical>) {
    if candle.lock_state.is_locked() {
        // The lock surface of the clicked output gets focus in
        // State::update_keyboard_focus.
        return;
    }
    let keyboard = candle.keyboard.clone();
    if keyboard.is_grabbed() && !candle.seat.input_method().keyboard_grabbed() {
        return;
    }
    let Some(output) = candle.space.output_under(location).next().cloned() else {
        return;
    };
    let Some(output_geo) = candle.space.output_geometry(&output) else {
        return;
    };
    let local = location - output_geo.loc.to_f64();

    // Layer surfaces above windows.
    let layer_hit = {
        let map = layer_map_for_output(&output);
        [Layer::Overlay, Layer::Top].into_iter().find_map(|layer| map.layer_under(layer, local).cloned())
    };
    let fullscreen = shell::fullscreen_window_on(candle, &output);
    if fullscreen.is_none()
        && let Some(layer) = layer_hit
    {
        focus_layer(candle, layer);
        return;
    }

    if let Some((window, _)) = window_under_with_frame(candle, location) {
        candle.focus_window(&window);
        return;
    }

    let layer_hit = {
        let map = layer_map_for_output(&output);
        [Layer::Bottom, Layer::Background]
            .into_iter()
            .find_map(|layer| map.layer_under(layer, local).cloned())
    };
    if let Some(layer) = layer_hit {
        focus_layer(candle, layer);
    }
}

fn focus_layer(candle: &mut Candle, layer: smithay::desktop::LayerSurface) {
    let interactivity = layer.cached_state().keyboard_interactivity;
    if interactivity == KeyboardInteractivity::None {
        return;
    }
    candle.layer_focus = Some(layer);
}

fn on_pointer_axis<B: InputBackend>(state: &mut State, event: B::PointerAxisEvent) {
    let source = event.source();
    let horizontal = event
        .amount(Axis::Horizontal)
        .unwrap_or_else(|| event.amount_v120(Axis::Horizontal).unwrap_or(0.0) * 15.0 / 120.0);
    let vertical = event
        .amount(Axis::Vertical)
        .unwrap_or_else(|| event.amount_v120(Axis::Vertical).unwrap_or(0.0) * 15.0 / 120.0);

    let mut frame = AxisFrame::new(event.time()).source(source);
    if horizontal != 0.0 {
        frame = frame
            .relative_direction(Axis::Horizontal, event.relative_direction(Axis::Horizontal))
            .value(Axis::Horizontal, horizontal);
        if let Some(v120) = event.amount_v120(Axis::Horizontal) {
            frame = frame.v120(Axis::Horizontal, v120 as i32);
        }
    }
    if vertical != 0.0 {
        frame = frame
            .relative_direction(Axis::Vertical, event.relative_direction(Axis::Vertical))
            .value(Axis::Vertical, vertical);
        if let Some(v120) = event.amount_v120(Axis::Vertical) {
            frame = frame.v120(Axis::Vertical, v120 as i32);
        }
    }
    if source == AxisSource::Finger {
        if event.amount(Axis::Horizontal) == Some(0.0) {
            frame = frame.stop(Axis::Horizontal);
        }
        if event.amount(Axis::Vertical) == Some(0.0) {
            frame = frame.stop(Axis::Vertical);
        }
    }
    let pointer = state.candle.pointer.clone();
    pointer.axis(state, frame);
    pointer.frame(state);
}

// -------------------------------------------------------------------------
// Touch
// -------------------------------------------------------------------------

/// Touchscreens map onto the built-in panel when there is one.
fn touch_output(candle: &Candle) -> Option<Output> {
    candle
        .space
        .outputs()
        .find(|o| o.name().starts_with("eDP") || o.name().starts_with("DSI"))
        .or_else(|| candle.space.outputs().next())
        .cloned()
}

fn touch_location<B: InputBackend, E: AbsolutePositionEvent<B>>(
    state: &State,
    event: &E,
) -> Option<Point<f64, Logical>> {
    let candle = &state.candle;
    let output = if state.backend.is_windowed() {
        candle.space.outputs().next().cloned()
    } else {
        touch_output(candle)
    }?;
    let geo = candle.space.output_geometry(&output)?;
    let transform = output.current_transform();
    let size = transform.invert().transform_size(geo.size);
    Some(transform.transform_point_in(event.position_transformed(size), &size.to_f64()) + geo.loc.to_f64())
}

fn on_touch_down<B: InputBackend>(state: &mut State, event: B::TouchDownEvent) {
    let Some(touch) = state.candle.seat.get_touch() else {
        return;
    };
    let Some(location) = touch_location::<B, _>(state, &event) else {
        return;
    };
    // A touch while the window menu is open belongs to the menu.
    if crate::shell::share_picker::handle_touch(state, location)
        || crate::shell::window_menu::handle_touch(state, location)
        || crate::shell::snap_assist::handle_touch(state, location)
    {
        return;
    }
    let serial = SERIAL_COUNTER.next_serial();
    if !touch.is_grabbed() {
        focus_under(&mut state.candle, location);
        state.update_keyboard_focus();
    }
    let under = surface_under(&state.candle, location);
    touch.down(state, under, &DownEvent { slot: event.slot(), location, serial, time: event.time() });
}

fn on_touch_up<B: InputBackend>(state: &mut State, event: B::TouchUpEvent) {
    let Some(touch) = state.candle.seat.get_touch() else {
        return;
    };
    touch
        .up(state, &UpEvent { slot: event.slot(), serial: SERIAL_COUNTER.next_serial(), time: event.time() });
}

fn on_touch_motion<B: InputBackend>(state: &mut State, event: B::TouchMotionEvent) {
    let Some(touch) = state.candle.seat.get_touch() else {
        return;
    };
    let Some(location) = touch_location::<B, _>(state, &event) else {
        return;
    };
    let under = surface_under(&state.candle, location);
    touch.motion(
        state,
        under,
        &smithay::input::touch::MotionEvent { slot: event.slot(), location, time: event.time() },
    );
}

// -------------------------------------------------------------------------
// Tablets
// -------------------------------------------------------------------------

fn tablet_frame<B: InputBackend, E: TabletToolEvent<B>>(
    event: &E,
) -> smithay::input::tablet::tool::AxisFrame {
    smithay::input::tablet::tool::AxisFrame {
        pressure: event.pressure_has_changed().then(|| event.pressure()),
        distance: event.distance_has_changed().then(|| event.distance()),
        tilt: event.tilt_has_changed().then(|| event.tilt()),
        rotation: event.rotation_has_changed().then(|| event.rotation()),
        slider: event.slider_has_changed().then(|| event.slider_position()),
        wheel: event.wheel_has_changed().then(|| (event.wheel_delta(), event.wheel_delta_discrete())),
    }
}

fn on_tablet_tool_axis<B: InputBackend>(state: &mut State, event: B::TabletToolAxisEvent) {
    let Some(location) = touch_location::<B, _>(state, &event) else {
        return;
    };
    let candle = &state.candle;
    let tablet_seat = candle.seat.tablet_seat();
    let under = surface_under(candle, location);
    let pointer = candle.pointer.clone();
    let time = event.time();
    pointer.motion(
        state,
        under.clone(),
        &MotionEvent { location, serial: SERIAL_COUNTER.next_serial(), time },
    );
    if let Some(tool) = tablet_seat.get_tool(&event.tool()) {
        tool.axis(state, tablet_frame::<B, _>(&event));
        tool.motion(
            state,
            under,
            &smithay::input::tablet::tool::MotionEvent {
                location,
                serial: SERIAL_COUNTER.next_serial(),
                time,
            },
        );
        tool.frame(state, time);
    }
    pointer.frame(state);
    state.candle.queue_redraw_all();
}

fn on_tablet_tool_proximity<B: InputBackend>(state: &mut State, event: B::TabletToolProximityEvent) {
    let Some(location) = touch_location::<B, _>(state, &event) else {
        return;
    };
    let candle = &state.candle;
    let dh = candle.display_handle.clone();
    let tablet_seat = candle.seat.tablet_seat();
    let under = surface_under(candle, location);
    let tablet = tablet_seat.get_tablet(&TabletDescriptor::from(&event.device()));
    let tool_desc = event.tool();
    let tool = match tablet_seat.get_tool(&tool_desc) {
        Some(tool) => tool,
        None => tablet_seat.add_wp_tool(state, &dh, &tool_desc),
    };
    let pointer = state.candle.pointer.clone();
    pointer.motion(
        state,
        under.clone(),
        &MotionEvent { location, serial: SERIAL_COUNTER.next_serial(), time: event.time() },
    );
    pointer.frame(state);

    let Some(tablet) = tablet else {
        return;
    };
    match event.state() {
        ProximityState::In => tool.proximity_in(
            state,
            under,
            tablet,
            &smithay::input::tablet::tool::ProximityInEvent {
                location,
                axis: Some(tablet_frame::<B, _>(&event)),
                serial: SERIAL_COUNTER.next_serial(),
                time: event.time(),
            },
        ),
        ProximityState::Out => tool.proximity_out(
            state,
            &smithay::input::tablet::tool::ProximityOutEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: event.time(),
            },
        ),
    }
    tool.frame(state, event.time());
}

fn on_tablet_tool_tip<B: InputBackend>(state: &mut State, event: B::TabletToolTipEvent) {
    let Some(tool) = state.candle.seat.tablet_seat().get_tool(&event.tool()) else {
        return;
    };
    let serial = SERIAL_COUNTER.next_serial();
    match event.tip_state() {
        TabletToolTipState::Down => {
            let location = state.candle.pointer.current_location();
            focus_under(&mut state.candle, location);
            state.update_keyboard_focus();
            tool.down(state, &smithay::input::tablet::tool::DownEvent { serial, time: event.time() });
        }
        TabletToolTipState::Up => {
            tool.up(state, &smithay::input::tablet::tool::UpEvent { serial, time: event.time() })
        }
    }
    tool.frame(state, event.time());
}

fn on_tablet_tool_button<B: InputBackend>(state: &mut State, event: B::TabletToolButtonEvent) {
    let Some(tool) = state.candle.seat.tablet_seat().get_tool(&event.tool()) else {
        return;
    };
    tool.button(
        state,
        &smithay::input::tablet::tool::ButtonEvent {
            serial: SERIAL_COUNTER.next_serial(),
            button: event.button(),
            state: event.button_state(),
            time: event.time(),
        },
    );
    tool.frame(state, event.time());
}

// -------------------------------------------------------------------------
// Devices
// -------------------------------------------------------------------------

fn on_device_added<B: InputBackend>(state: &mut State, device: B::Device) {
    debug!(name = device.name(), "Input device added");
    let candle = &mut state.candle;
    let dh = candle.display_handle.clone();
    if device.has_capability(DeviceCapability::TabletTool) {
        candle.seat.tablet_seat().add_wp_tablet(&dh, &TabletDescriptor::from(&device));
    }
    if device.has_capability(DeviceCapability::Touch) && candle.seat.get_touch().is_none() {
        candle.seat.add_touch();
    }
}

fn on_device_removed<B: InputBackend>(state: &mut State, device: B::Device) {
    debug!(name = device.name(), "Input device removed");
    if device.has_capability(DeviceCapability::TabletTool) {
        let tablet_seat = state.candle.seat.tablet_seat();
        tablet_seat.remove_tablet(&TabletDescriptor::from(&device));
        if tablet_seat.count_tablets() == 0 {
            tablet_seat.clear_tools();
        }
    }
}

/// Release every pressed key, e.g. before switching VT or when the
/// session is paused, so clients don't see stuck keys.
pub fn release_all_keys(state: &mut State) {
    let keyboard = state.candle.keyboard.clone();
    for keycode in keyboard.pressed_keys() {
        keyboard.input(
            state,
            keycode,
            KeyState::Released,
            SERIAL_COUNTER.next_serial(),
            smithay::backend::input::InputTime::now(),
            |_, _, _| FilterResult::Forward::<bool>,
        );
    }
    state.candle.suppressed_keys.clear();
}
