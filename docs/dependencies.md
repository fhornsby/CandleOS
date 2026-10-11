# Dependency policy

Oriel is a new desktop, not a re-skin of GNOME or KDE, and it avoids
depending on big-tech stacks where a community alternative exists.

## Preferred

| Need | Use | Instead of |
|---|---|---|
| Wayland compositor library | Smithay | wlroots/Mutter/KWin |
| GPU API | wgpu (gfx-rs), plain OpenGL ES | Dawn, ANGLE |
| 2D raster | tiny-skia (Rust port, not Google's Skia) | Skia, Cairo |
| GPU 2D / vectors (when needed) | vello, ThorVG | Skia |
| Text | cosmic-text (+ swash, fontdb) | Pango, HarfBuzz via GLib |
| Shell UI toolkit | iced | GTK, Qt |
| App UI toolkit | Avalonia | GTK, Qt, Electron |
| D-Bus | zbus (pure Rust) | GDBus/GIO, Qt D-Bus |
| Images | the `image` crate | gdk-pixbuf |
| Authentication | PAM via a few lines of FFI (`shell/src/pam.rs`) | polkit/GDM helpers |

## Avoided

* **GTK, GLib/GObject/GIO** and **Qt**: not linked by Oriel components.
  System daemons that use them internally (NetworkManager, UPower, BlueZ
  tools, PipeWire's WirePlumber, AccountsService) are fine to *talk to* over D-Bus or their
  native protocols, but we never link their client libraries (libnm,
  libupower-glib, ...).
* **Skia, Dawn, ANGLE, Chromium/Electron.**
* Prefer reading the kernel directly where that is the simpler interface:
  batteries and backlights come from `/sys/class/power_supply` and
  `/sys/class/backlight`.

## Known, accepted exceptions

* Mesa, libinput, libseat, libdrm, xkbcommon, Xwayland: the Linux graphics
  and input stack itself. libpam: the system's own authentication.
* `pactl` (libpulse, no GLib) for volume, until a native PipeWire client is
  worth its weight.
* Avalonia uses Skia internally for app rendering; that is Avalonia's
  choice, and the apps are the user's own.
* `oriel-portal` is the xdg-desktop-portal backend (zbus, no GLib); the
  portal frontend itself is the distribution's xdg-desktop-portal, which
  every toolkit talks to. `resources/oriel-portals.conf` falls back to the
  `gtk` backend only for portals Oriel does not implement, and only if it
  is installed.

`cargo tree` for the compositor and the shell contains no GTK, GLib, Qt,
Skia or Dawn crates; CI keeps it that way (see `.github/workflows/ci.yml`).
