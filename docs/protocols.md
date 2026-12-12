# Wayland protocol support

Candle is built on [Smithay](https://github.com/Smithay/smithay), pinned to
commit `2bf8be8` on master (see the workspace `Cargo.toml` for why it is not
the 0.7.0 release). This page lists every global the compositor advertises,
who needs it, and what is still missing.

`candle-protocol-check` verifies this list against a running compositor:

```sh
candle-compositor --backend headless -- candle-protocol-check            # CI
WAYLAND_DISPLAY=wayland-1 candle-protocol-check --expect-gpu             # real session
```

## What Avalonia needs

Avalonia ships two Linux backends:

* **X11** (`Avalonia.X11`), the default. On Candle these apps run through
  Xwayland, which the compositor starts automatically.
* **Wayland** (`Avalonia.Wayland`, `.UseWayland()`), native since 12.1.

The table below comes from the Avalonia 12.1 source
(`src/Avalonia.Wayland/Server/Transient/WaylandGlobals.cs` and friends), not
from documentation: these are the exact globals and version ranges it binds.
Candle advertises all of them at or above the version Avalonia asks for.

| Global | Avalonia binds | Candle | Avalonia uses it for |
|---|---|---|---|
| `wl_compositor` | 4–6 (required) | 6 | surfaces; v6 adds `preferred_buffer_scale` |
| `wl_shm` | 1 (required) | 2 | cursors, software rendering fallback |
| `xdg_wm_base` | 3–4 (required) | 7 | windows, popups, popup `reposition` |
| `wl_seat` | 5–9 | 9 | pointer, keyboard, touch (seats < v5 ignored) |
| `wl_output` | 2–4 | 4 | screens (outputs < v2 ignored) |
| `zxdg_output_manager_v1` | 3 | 3 | logical screen bounds |
| `wl_data_device_manager` | 3 | 3 | clipboard, drag and drop |
| `zwp_linux_dmabuf_v1` | 4 | 6 (GPU backends) | Mesa EGL WSI swapchain, optional dmabuf swapchain |
| `wp_fractional_scale_manager_v1` | 1 | 1 | fractional HiDPI |
| `wp_viewporter` | 1 | 1 | fractional HiDPI |
| `zwp_text_input_manager_v3` | 1 | 1 | input methods |
| `zxdg_exporter_v2` | 1 | 1 | parenting portal dialogs (`wayland:<handle>`) |
| `zxdg_decoration_manager_v1` | 1 | 1 | decoration negotiation |

Behaviour Avalonia relies on, all covered by `candle-protocol-check`:

* **Decorations:** clients get the mode they ask for. Avalonia asks for
  `server_side` when the window's `WindowDecorations` is `Full` (the
  default), so a plain Avalonia window gets the Candle title bar: traffic
  lights at the top right, drawn by the compositor. While server-side
  decorated, Avalonia ignores `ExtendClientAreaToDecorationsHint`.
  Apps with custom chrome (their own traffic lights in a toolbar) should set
  `WindowDecorations="BorderOnly"` (or `None`) together with
  `ExtendClientAreaToDecorationsHint="True"`. Avalonia then asks for
  `server_side` first and destroys the `zxdg_toplevel_decoration_v1` once
  the window is set up, which per the protocol means client-side
  decorations from the next commit. Smithay ignores that destroy, so Candle
  implements the decoration protocol itself (`handlers/decoration.rs`) and
  drops the title bar immediately, without waiting for a configure
  round trip.
* **Transparency and blur:** Avalonia windows can be translucent on both
  backends. Avalonia's Wayland backend has no blur API (it ignores
  `TransparencyLevelHint = Blur`) and never sets an `app_id`; its X11
  backend only asks for blur when the window manager is KWin. Candle
  therefore blurs Avalonia apps by rule: list them in `blur.app-ids` in
  `compositor.toml`. Windows without an `app_id` get one derived from their
  process (`dotnet App.dll` gives `App`), which the rule and the taskbar
  use.
* **Scale:** `wp_fractional_scale_v1.preferred_scale` and (for
  `wl_compositor` v6) `wl_surface.preferred_buffer_scale` are sent *before*
  the first buffer, so the first frame is rendered at the right size.
* **Popups:** menus and combo boxes are `xdg_popup`s with grabs; positioner
  constraint adjustment keeps them on screen; `reposition` is honoured.
* **Interactive move/resize** from client-side decorations, for pointer and
  touch, and `set_maximized`/`set_minimized`/`set_fullscreen`.
  `xdg_toplevel.wm_capabilities` advertises maximize, minimize and
  fullscreen.
* **Transient windows:** `set_parent` dialogs open centred over their parent,
  stay above it, and modal dialogs (`xdg_wm_dialog_v1`) take focus from it.
* **Frame callbacks** are paced by the display's vblank (Avalonia's render
  loop is driven entirely by them).
* **Compositor restarts:** Avalonia reconnects when the compositor
  restarts. The socket is not kept alive across restarts yet (see "Not yet
  implemented").

On the X11 backend, HiDPI works through Xwayland: the X server gets a client
scale equal to the largest output scale (rounded up), and `Xft.dpi` (which
Avalonia's X11 backend reads) plus the `Xft/DPI` XSETTINGS are set to match.

Avalonia also uses D-Bus portals, which are outside the compositor:
`org.freedesktop.portal.FileChooser` for file dialogs and
`org.freedesktop.portal.Settings` for colour scheme. `resources/candle-portals.conf`
routes these to Candle's own backend, `candle-portal` (`portal/`), which hands
each dialog to the app that answers it: Dossier for Open and Save and "Open
with", Candle Settings for permission questions. An app says which it answers
with `X-Candle-Portal=` in its desktop file (see `portal/src/handlers.rs`); the compositor exports
`WAYLAND_DISPLAY`/`DISPLAY` to the systemd and D-Bus activation
environments so the dialogs can open. Screenshots for apps come from the
compositor's `io.github.fhornsby.Candle.Compositor1.Screenshot` D-Bus method, which only
the portal may call.

## Full list of advertised globals

### Core and shell

| Global | Version | Notes |
|---|---|---|
| `wl_compositor`, `wl_subcompositor` | 6, 1 | |
| `wl_shm` | 2 | formats from the renderer |
| `wl_output`, `zxdg_output_manager_v1` | 4, 3 | |
| `wl_seat` | 9 | keyboard, pointer; touch added when a touchscreen appears |
| `wl_data_device_manager` | 3 | bridged to X11 `CLIPBOARD` and XDND |
| `zwp_primary_selection_device_manager_v1` | 1 | bridged to X11 `PRIMARY` |
| `xdg_wm_base` | 7 | |
| `zxdg_decoration_manager_v1` | 1 | the requested mode; `decorations.default` when unset |
| `ext_background_effect_manager_v1` | 1 | background blur (standard) |
| `org_kde_kwin_blur_manager` | 1 | background blur (KDE/Qt apps) |
| `xdg_wm_dialog_v1` | 1 | modal dialogs |
| `xdg_activation_v1` | 1 | tokens only activate when created from recent input on a focused surface |
| `zxdg_exporter_v2`, `zxdg_importer_v2` | 1 | |
| `xdg_toplevel_icon_manager_v1` | 1 | |
| `xdg_toplevel_tag_manager_v1` | 1 | |
| `xdg_system_bell_v1` | 1 | |
| `wl_fixes` | 1 | |

### Rendering and timing

| Global | Version | Notes |
|---|---|---|
| `zwp_linux_dmabuf_v1` | 6 (3 without a render node) | per-output feedback with scan-out tranches on DRM |
| `wp_linux_drm_syncobj_manager_v1` | 1 | DRM backend, when the kernel supports syncobj eventfd |
| `wp_presentation` | 2 | hardware timestamps on DRM |
| `wp_viewporter` | 1 | |
| `wp_fractional_scale_manager_v1` | 1 | |
| `wp_single_pixel_buffer_manager_v1` | 1 | |
| `wp_alpha_modifier_v1` | 1 | |
| `wp_fifo_manager_v1`, `wp_commit_timing_manager_v1` | 1, 1 | released at repaint |
| `wp_content_type_manager_v1` | 1 | |
| `wp_drm_lease_device_v1` | 1 | DRM backend, for non-desktop (VR) displays |

### Input

| Global | Version | Notes |
|---|---|---|
| `wp_cursor_shape_manager_v1` | 2 | named cursors from the XCursor theme, HiDPI aware |
| `zwp_pointer_constraints_v1` | 1 | lock/confine, only for the keyboard-focused client |
| `zwp_relative_pointer_manager_v1` | 1 | |
| `zwp_pointer_gestures_v1` | 3 | |
| `wp_pointer_warp_v1` | 1 | only with the latest enter serial |
| `zwp_tablet_manager_v2` | 1 | |
| `zwp_keyboard_shortcuts_inhibit_manager_v1` | 1 | VT switching can never be inhibited |
| `zwp_text_input_manager_v3` | 1 | |

### Shell and session (privileged)

Sandboxed clients (those connecting through `wp_security_context_v1`, e.g.
Flatpak) cannot see these.

| Global | Version | Used by |
|---|---|---|
| `zwlr_layer_shell_v1` | 5 | panel, dock, quick settings, notifications, wallpaper |
| `zwlr_foreign_toplevel_manager_v1` | 3 | dock/taskbar: list, activate, minimize, maximize, fullscreen, close (implemented in Candle) |
| `ext_foreign_toplevel_list_v1` | 1 | window list |
| `ext_session_lock_manager_v1` | 1 | lock screen; `locked` is only sent once every output shows the lock |
| `ext_idle_notifier_v1` | 2 | idle daemon |
| `zwp_idle_inhibit_manager_v1` | 1 | only visible surfaces inhibit |
| `zwlr_data_control_manager_v1`, `ext_data_control_manager_v1` | 2, 1 | clipboard managers |
| `zwp_input_method_manager_v2` | 1 | IME frameworks, on-screen keyboards |
| `zwp_virtual_keyboard_manager_v1` | 1 | on-screen keyboards (never trigger compositor bindings) |
| `zwlr_virtual_pointer_manager_v1` | 2 | remote input |
| `wp_security_context_manager_v1` | 1 | sandboxes (not nestable) |

### Xwayland only

`xwayland_shell_v1` and `zwp_xwayland_keyboard_grab_manager_v1` are only
visible to the Xwayland client.

## Not yet implemented

These are known gaps, not oversights; each needs its own design work.

* **Screen capture** (`ext-image-copy-capture-v1`): needed by
  xdg-desktop-portal screen sharing and screenshots. Smithay provides the
  protocol; Candle needs offscreen rendering of outputs/toplevels into client
  buffers (shm and dmabuf).
* **Output configuration** (`wlr-output-management-unstable-v1`): needed by a
  display settings app. Today outputs are configured in `compositor.toml`.
* **DPMS** (`wlr-output-power-management-unstable-v1`) for blanking screens
  when idle.
* **Workspaces** (`ext-workspace-v1`): Candle currently has a single space.
* **Socket survival across compositor crashes**: Avalonia can reconnect, but
  the Wayland socket is owned by the compositor process. A small supervisor
  that owns the listening socket and hands it to a restarted compositor
  would let Avalonia apps survive a compositor crash.
* **Colour management/HDR** (`wp_color_manager_v1`) and
  **tearing control** (`wp_tearing_control_v1`).
