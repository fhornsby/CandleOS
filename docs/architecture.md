# Compositor architecture

`candle-compositor` is a single-threaded [calloop](https://github.com/Smithay/calloop)
application built on Smithay. Everything that touches Wayland state runs on
the main thread.

## Layout

```
compositor/src/
  main.rs            CLI, logging, event loop
  state.rs           State = Backend + Candle; globals, outputs, redraw
                     state machine, focus policy, session lock state
  config.rs          compositor.toml
  appearance.rs      light or dark and reduced motion, from the settings portal
  animation.rs       opening fades and desktop slides (CANDLE_ANIMATION_SLOWDOWN
                     slows them down to look at)
  dbus.rs            io.github.fhornsby.Candle.Compositor: screenshots for the portal
  handlers/          Smithay handler traits, one file per area
    compositor.rs      wl_compositor commits, dmabuf, explicit sync
    xdg_shell.rs       xdg-shell, decoration, dialog, activation, foreign
    layer_shell.rs     wlr-layer-shell
    seat.rs            seat, selections, DnD, constraints, IME, virtual input
    session.rs         session lock, idle, security context, Xwayland helpers
  shell/             window management policy
    mod.rs             mapping, placement, maximize/fullscreen/minimize,
                       transient stacking
    grabs.rs           interactive move/resize (pointer and touch)
    focus.rs           keyboard/pointer focus targets, Wayland<->X11 DnD
    decorations.rs     server-side title bars, resize borders, shadows
    window_menu.rs     the window menu, always on top
  protocols/         protocols Smithay does not implement
    foreign_toplevel.rs  wlr-foreign-toplevel-management (dock)
    blur.rs              ext-background-effect-v1, org_kde_kwin_blur
  input.rs           key bindings, pointer, touch, tablet, gestures
  render.rs          render element list per output, renderer trait
  screenshot.rs      Print / Alt+Print: capture, save, clipboard, notify
  blur.rs            background blur (offscreen dual Kawase)
  cursor.rs          XCursor themes, cursor-shape-v1
  xwayland.rs        Xwayland, X11 window manager, selection bridge, scaling
  xwayland_blur.rs   _KDE_NET_WM_BLUR_BEHIND_REGION watcher
  backend/
    udev.rs            DRM/KMS + libseat + libinput (real sessions)
    winit.rs           nested in another session (development)
    headless.rs        GLES on an EGL device or Pixman, no display (tests/CI)
```

`State` is what Wayland requests are dispatched to. It is split into
`backend` and `candle` so that a backend can borrow the rest of the
compositor mutably while rendering. Code that only needs compositor state
takes `&mut Candle`; code that must call into Smithay with the dispatch state
(keyboard focus changes, releasing commit blockers) lives on `State`.

## Frame scheduling

Each output has a `RedrawState`:

```
Idle ──queue_redraw──▶ Queued ──render──▶ WaitingForVBlank ──vblank──▶ Idle / Queued
                           │
                           └─render, no damage──▶ WaitingForEstimatedVBlank ──timer──▶ Idle / Queued
```

* Commits, pointer motion and window changes call `queue_redraw*`.
* At the end of every event-loop iteration queued outputs are rendered.
* A frame that was submitted to the display is never followed by another
  render before its vblank, so clients are paced by the real refresh rate.
* When nothing changed there is no vblank; a timer estimates it so frame
  callbacks still arrive at the refresh rate (Avalonia's render loop depends
  on them).
* Before rendering, commit-timing barriers for the target time are released
  and the unblocked commits applied, so they make it into that frame.
* After rendering: frame callbacks, presentation feedback, preferred
  scale/transform, dmabuf feedback and FIFO barrier releases.

## Windows

Floating window management:

* A toplevel is tracked as *unmapped* until it commits a buffer, then placed
  (centred on the pointer's output and cascaded, or centred over its parent
  for dialogs) and focused.
* Maximize/fullscreen remember the previous geometry. For Wayland clients
  the window only moves once the client has acked and committed the new
  configure, so content never jumps.
* Resizing from the top/left edges re-anchors the window on every commit.
* Transient children always stack above their parent; a modal dialog
  receives focus instead of its parent.
* Fullscreen windows are drawn above top-layer surfaces (panels, docks).
* After output changes, maximized/fullscreen windows are refitted and
  windows whose title bar left every output are brought back.

## Keyboard focus

Recomputed after every input event and at the end of each loop iteration:

1. the session lock surface (when locked),
2. a layer surface with exclusive keyboard interactivity on the top or
   overlay layer,
3. an on-demand layer surface the user clicked,
4. the focused window (falling back to the topmost window).

Popup grabs and Xwayland keyboard grabs are respected. Window activation
state follows keyboard focus.

## Session lock

`ext-session-lock-v1` is implemented strictly: when a lock is requested all
outputs render an opaque black backdrop (plus the lock surface once the lock
client provides it), and `locked` is sent only after every output has
presented such a frame. Input goes only to lock surfaces. If the lock client
crashes the session stays locked, and a new lock client may take over.
Lock surfaces get frame callbacks and FIFO/commit-timing releases like any
other surface (the iced locker renders through Mesa, which uses both).

## Screenshots

`Print` captures the output under the pointer, `Alt+Print` the focused
window (its output capture cropped to the frame, title bar included). The
output is rendered once more without the cursor into an offscreen buffer
and read back; a thread encodes the PNG, saves it to
`$XDG_PICTURES_DIR/Screenshots`, and hands it back to the event loop, which
makes it the clipboard selection (`image/png`, served to Wayland clients
and, through the X11 selection bridge, to Xwayland). The notification goes
to `org.freedesktop.Notifications`, i.e. the shell.

## Xwayland

Xwayland starts with the compositor and is restarted if it crashes (at most
five times a minute). The X11 window manager maps managed windows through the
same placement/focus code as Wayland windows; override-redirect windows
(menus, tooltips) are drawn above panels. Clipboard, primary selection and
drag-and-drop are bridged in both directions. On scaled outputs X11 clients
render at native resolution (see `xwayland::update_scale`).

## Frame pacing for blocked commits

A commit that waits on a `wp_fifo_v1` barrier or a `wp_commit_timer_v1`
deadline is released only by a repaint of its output. The pre-commit hook
therefore queues a redraw of the surface's output for such commits, and an
output keeps repainting while commit-timing deadlines are still pending.
Without this, a Vulkan client (Mesa WSI uses both protocols) on an otherwise
idle screen would stall after its first frame.

## Background blur

`blur.rs` blurs what lies behind translucent surfaces, the way macOS
vibrancy does: dual Kawase blur (down- then up-sampling), a saturation
boost, a little noise against banding. It runs *before* a frame is drawn:
the elements below a blurred surface are rendered offscreen (through a
damage tracker, so an unchanged background costs nothing), blurred with GL
shaders, masked and turned into an ordinary texture element placed right
under the surface. Doing it outside the frame keeps it independent of the
renderer type, so it works the same through Smithay's multi-GPU renderer
(udev), the nested GLES renderer and headless. Pixman has no shaders and
draws no blur.

The mask is the surface's own alpha: blur shows where the surface is
translucent and stops where it is transparent, which gives exact rounded
corners and keeps drop shadows (lower alpha) sharp. Clients ask for blur
through `ext-background-effect-v1` or `org_kde_kwin_blur` (a region), X11
clients through `_KDE_NET_WM_BLUR_BEHIND_REGION` (followed by a watcher
thread with its own X connection, `xwayland_blur.rs`), and the shell and
apps listed in `[blur]` get it by rule.

## Server-side decorations

`shell/decorations.rs` draws title bars for windows that negotiate
server-side decorations (and for X11 windows unless `_MOTIF_WM_HINTS` opts
out): the macOS traffic lights at the top right, in the order of
`decorations.buttons`, the title centred, rounded top corners, and a soft
shadow made of eight stretched pieces. Everything is rasterised on the CPU
with tiny-skia and cosmic-text and cached until the title, size, scale,
focus, hover state or colour scheme changes. Title bars and the window menu
are light or dark with the desktop: `appearance.rs` reads `color-scheme`
from the settings portal (where GTK, Qt and Avalonia apps read it) and
follows its `SettingChanged` signal on a thread of its own. A window's position in the space stays the
position of its content; the title bar sits above it, which placement,
maximize (content area = usable area minus the title bar) and the
"reachable" check account for.

Title bars and the invisible resize border around decorated windows are a
pointer focus target of their own (`PointerFocusTarget::Decoration`), so
Smithay delivers enter/motion/button/leave like for any surface: hovering
the lights shows their glyphs, clicking them closes, minimizes or
maximizes, dragging the bar moves the window (through the same grab as
client-initiated moves), double-clicking it toggles maximize, and the
border resizes. Touch works the same way: tap the lights, double-tap to
maximize, drag to move, and a long press opens the window menu.

`shell/window_menu.rs` is the window menu (right-click on a title bar, long
press, or `xdg_toplevel.show_window_menu` from client-side decorated apps):
Minimize, Maximize/Restore, Move, Always on Top and Close, drawn like the
title bars and blurred behind. A pointer grab owns the pointer while it is
open, so press–drag–release selects and clicking outside dismisses it;
arrows, Return and Escape work too. Always on top is a z-index between
normal windows and panels, inherited by the window's dialogs; X11 apps
can request it through `_NET_WM_STATE_ABOVE`.

## Shell

`candle-shell` (`shell/`, its own Cargo workspace because iced_layershell
needs a different winit pre-release than Smithay) is one iced daemon:

* a taskbar layer surface per output (bottom, exclusive zone), created by
  iced_layershell as outputs appear;
* the start menu, a transparent full-output overlay on the top layer with
  exclusive keyboard focus. Its exclusive zone is 0, so it stays clear of
  the taskbar, which remains clickable. Clicks outside the panel close it;
* taskbar apps are plain mouse areas: press and release activates, press
  and drag reorders (pinned apps among themselves, the others among
  themselves), right click opens the app's menu (open, pin/unpin, close)
  and hovering shows its name. The name and the menu are small
  `candle-popup` layer surfaces placed from the bar's fixed layout (xdg
  popups from iced_layershell always ask for a grab, wrong for a tooltip).
  Pins are saved to `~/.config/candle/taskbar.toml`; a right click in the
  start menu pins too. The status icons and the clock are one button that
  opens the quick settings;
* running windows come from wlr-foreign-toplevel-management on a separate
  Wayland connection, grouped by app (matched by desktop ID, StartupWMClass,
  reverse-DNS suffix or binary name);
* apps come from desktop files (a user entry overrides a system one with
  the same ID; the list is reread when the directories change); icons from
  the icon theme;
* the wallpaper: a background-layer surface per output, opened as outputs
  appear;
* desktop settings from settings apps live in `~/.config/candle/settings.toml`
  (`desktop.rs`), checked every second: a new `wallpaper` or
  `wallpaper-mode` is loaded at once, and `translucency = false` makes the
  panels solid. The compositor reads the same file
  (`compositor/src/desktop_settings.rs`) and stops blurring;
* light or dark follows the colour scheme apps read through the settings
  portal (`org.gnome.desktop.interface color-scheme`, watched in
  `appearance.rs`); `theme.rs` keeps a palette for each;
* notifications: the shell owns `org.freedesktop.Notifications` and shows
  toasts above the taskbar; quick settings read sysfs (battery,
  backlight), PulseAudio/PipeWire (`pactl`), NetworkManager and BlueZ (D-Bus);
* session duties: XDG autostart (once per session), lock after idle
  minutes (`ext-idle-notify-v1`, so idle inhibitors are honoured), lock on
  logind's `Lock` signal and before sleep (holding a delay inhibitor until
  logind reports `LockedHint`), suspend after idle minutes;
* `candle-shell lock` is the lock screen: a separate process on
  `ext-session-lock-v1` (iced_sessionlock), checking the password with PAM
  (service `candle-lock`, else `login`) on a worker thread. A crash leaves
  the session locked;
* `candle-shell toggle-start-menu` talks to the running shell over
  `$XDG_RUNTIME_DIR/candle-shell-$WAYLAND_DISPLAY.sock`. The compositor binds
  it to a tap of Super: Super pressed and released with nothing in between.

## Testing

* `cargo test` — unit tests (config, cursor, scale heuristics).
* `candle-compositor --backend headless -- candle-protocol-check` —
  protocol conformance, modelled on Avalonia's Wayland backend and the shell.
* `tests/avalonia-smoke` — a real Avalonia 12.1 app on the native Wayland
  backend.
* `CANDLE_HEADLESS_DUMP_DIR=dir` makes the headless backend write the latest
  frame of each output as a PNG. The headless backend renders with OpenGL
  ES when an EGL device is available (llvmpipe is enough), so blur is
  exercised too; `CANDLE_HEADLESS_RENDERER=pixman` forces the software
  fallback.
