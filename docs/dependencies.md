# Dependency policy

Candle is a new desktop, not a re-skin of GNOME or KDE, and it avoids
depending on big-tech stacks where a community alternative exists.

The rule is about what **our code depends on**, not what is installed.
GTK and Qt apps and libraries on the computer are fine: people will install
GTK and Qt apps, and Candle runs other projects' programs (Orca, the
portal frontend) as they are. What we avoid is Candle's own components
linking GTK, Qt or GLib/GObject, or big-tech stacks such as Skia.

1. **A viable alternative wins.** Viable means the same quality and
   support, and not a dead or abandoned project: tiny-skia or Blend2D
   rather than Cairo, cosmic-text rather than Pango, vello or ThorVG rather
   than Skia.
2. **Without one, the dependency is acceptable** when it is necessary, or
   comes with something we have chosen (if Avalonia used Pango for its
   text, that link would be acceptable).
3. **Every such exception is written down** under *Known, accepted
   exceptions* below: what it is, where it is used, and whether and how it
   could be removed later.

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
| HTTPS | ureq with rustls and ring, the computer's certificate authorities | curl, OpenSSL, aws-lc |
| Secrets kept for people | `candle-accounts`: RustCrypto's XChaCha20-Poly1305, its key sealed by `systemd-creds` | libsecret, GNOME Keyring, KWallet |

## Avoided

* **GTK, GLib/GObject/GIO** and **Qt**: not linked by Candle components.
  System daemons that use them internally (NetworkManager, UPower, BlueZ
  tools, PipeWire's WirePlumber, AccountsService) are fine to *talk to* over D-Bus or their
  native protocols, but we never link their client libraries (libnm,
  libupower-glib, ...).
* **Skia, Dawn, ANGLE, Chromium/Electron.**
* Prefer reading the kernel directly where that is the simpler interface:
  batteries and backlights come from `/sys/class/power_supply` and
  `/sys/class/backlight`.

## Known, accepted exceptions

Each says what it is, where it comes in, and whether it could go.

* Mesa, libinput, libseat, libdrm, xkbcommon, Xwayland: the Linux graphics
  and input stack itself. libpam: the system's own authentication. On
  FreeBSD the same libraries, with libudev-devd for udev, seatd for the
  seat, ConsoleKit2 (over D-Bus) where Linux has logind, and
  unix-selfauth-helper for the lock screen's password check.
* tpm2-tss (`libtss2-*`), recommended by `candle-accounts`: systemd loads it
  to seal that service's key with the TPM. Candle doesn't link it; without it,
  systemd seals the key with its own secret instead.
* `pactl` (libpulse, no GLib) for volume, until a native PipeWire client is
  worth its weight.
* **libpipewire** (C, no GLib), linked by the compositor through the
  `pipewire` crate (`compositor/src/screencast.rs`) for screen sharing: the
  ScreenCast portal hands apps PipeWire streams, so this *is* the Linux
  standard and not replaceable. Building its bindings needs libclang
  (`libclang-dev`); nothing of clang is linked.
* Avalonia uses Skia internally for app rendering; that is Avalonia's
  choice, and the apps are the user's own. Could go if Avalonia gains a
  vello or similar renderer; nothing to do on our side.
* **Orca**, the screen reader (Python, GTK, GStreamer), with
  speech-dispatcher and eSpeak NG for speech. Installed by `install.sh`
  and started by the shell when the screen reader is turned on; Candle
  talks to it only through AT-SPI and D-Bus, never links it. It is the only
  mature screen reader on Linux, and a home-grown or immature one (Odilia,
  in Rust, is promising but early) would put blind users at risk. Revisit
  if Odilia, or another, reaches Orca's quality.
* **at-spi2-core** (GLib): the accessibility bus every Linux toolkit and
  screen reader uses. A system service we talk to over D-Bus; the shell
  speaks AT-SPI through AccessKit (pure Rust, zbus). Not replaceable: it
  *is* the Linux accessibility standard.
* `candle-portal` is the xdg-desktop-portal backend (zbus, no GLib); the
  portal frontend itself is the distribution's xdg-desktop-portal, which
  every toolkit talks to. `resources/candle-portals.conf` falls back to the
  `gtk` backend only for portals Candle does not implement, and only if it
  is installed.

`cargo tree` for the compositor and the shell contains no GTK, GLib, Qt,
Skia or Dawn crates; CI keeps it that way (see `.github/workflows/ci.yml`).
