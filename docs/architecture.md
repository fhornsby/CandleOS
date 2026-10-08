# Compositor architecture

`lindos-compositor` is a single-threaded [calloop](https://github.com/Smithay/calloop)
application built on Smithay. Everything that touches Wayland state runs on
the main thread.

## Layout

```
compositor/src/
  main.rs            CLI, logging, event loop
  state.rs           State = Backend + Lindos; globals, outputs, redraw
                     state machine, focus policy, session lock state
  config.rs          compositor.toml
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
  protocols/         protocols Smithay does not implement
    foreign_toplevel.rs  wlr-foreign-toplevel-management (dock)
  input.rs           key bindings, pointer, touch, tablet, gestures
  render.rs          render element list per output
  cursor.rs          XCursor themes, cursor-shape-v1
  xwayland.rs        Xwayland, X11 window manager, selection bridge, scaling
  backend/
    udev.rs            DRM/KMS + libseat + libinput (real sessions)
    winit.rs           nested in another session (development)
    headless.rs        Pixman, no hardware (tests/CI)
```

`State` is what Wayland requests are dispatched to. It is split into
`backend` and `lindos` so that a backend can borrow the rest of the
compositor mutably while rendering. Code that only needs compositor state
takes `&mut Lindos`; code that must call into Smithay with the dispatch state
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

## Shell

`lindos-shell` (`shell/`, its own Cargo workspace because iced_layershell
needs a different winit pre-release than Smithay) is one iced daemon:

* a taskbar layer surface per output (bottom, exclusive zone), created by
  iced_layershell as outputs appear;
* the start menu, a transparent full-output overlay on the top layer with
  exclusive keyboard focus. Its exclusive zone is 0, so it stays clear of
  the taskbar, which remains clickable. Clicks outside the panel close it;
* running windows come from wlr-foreign-toplevel-management on a separate
  Wayland connection, grouped by app (matched by desktop ID, StartupWMClass,
  reverse-DNS suffix or binary name);
* apps come from desktop files; icons from the icon theme;
* swaybg draws the wallpaper (a child of the shell, killed with it);
* `lindos-shell toggle-start-menu` talks to the running shell over
  `$XDG_RUNTIME_DIR/lindos-shell-$WAYLAND_DISPLAY.sock`. The compositor binds
  it to a tap of Super: Super pressed and released with nothing in between.

## Testing

* `cargo test` — unit tests (config, cursor, scale heuristics).
* `lindos-compositor --backend headless -- lindos-protocol-check` —
  protocol conformance, modelled on Avalonia's Wayland backend and the shell.
* `tests/avalonia-smoke` — a real Avalonia 12.1 app on the native Wayland
  backend.
* `LINDOS_HEADLESS_DUMP_DIR=dir` makes the headless backend write the latest
  frame of each output as a PNG.
