# Oriel

A Linux desktop environment, named after the oriel: a bay window that
juts out from a wall to catch the light. It runs on FreeBSD too (see
[docs/freebsd.md](docs/freebsd.md)).

* **Compositor:** `oriel-compositor`, a Wayland compositor built on
  [Smithay](https://github.com/Smithay/smithay) (this repository).
* **Shell:** `oriel-shell`, the taskbar, start menu and wallpaper, written
  with [iced](https://iced.rs) as layer-shell clients ([`shell/`](shell)).
* **Applications:** written with [Avalonia](https://avaloniaui.net), on its
  native Wayland backend or on X11 through Xwayland.

## Status

The compositor implements every Wayland global Avalonia's native Wayland
backend binds, at the versions it binds them, plus what the shell needs
(layer-shell, toplevel management for the dock, session lock, idle
notification). See [docs/protocols.md](docs/protocols.md) for the full
list and the known gaps, and [docs/architecture.md](docs/architecture.md)
for how it is put together.

The shell follows the Windows layout (taskbar along the bottom, a
Windows 10 style start menu with the A–Z app list and pinned tiles) with a
macOS finish that matches the Oriel Avalonia theme: translucent panels over
a blurred, saturated backdrop, and server-side title bars with the traffic
lights at the top right for apps that ask for them (including X11 apps).

Windows and popups (start menu, quick settings, menus, notifications) fade
in as they open, and switching desktops slides from one to the next; the
Reduce Motion setting in Oriel Settings turns this off.

Windows snap like on Windows: drag one to the left or right edge of the
screen to fill that half, into a corner for a quarter, or to the top to
maximize (a preview shows where it goes); Super+Left/Right/Up/Down do the
same from the keyboard. Snapping into a half offers the other windows in
the other half (snap assist): click one, or pick it with the arrow keys and
Return, to fill it. Windows snapped side by side share the line between
them: drag it to resize both.

Apps can share the screen (video calls, recording) through the standard
screen sharing portal: Oriel asks which screen or window to share, with
live thumbnails, and a red "Stop sharing" button in the taskbar shows while
anything is shared. A shared window is captured by itself, so whatever is
in front of it stays private. Frames go to the app in GPU buffers when the
screen is drawn on a GPU, with nothing copied through the CPU, and in shared
memory otherwise (in virtual machines without 3D acceleration, or apps that
don't take GPU buffers; `ORIEL_SCREENCAST_SHM=1` forces it). Alt+Tab shows live thumbnails of the open windows,
most recently used first; let go of Alt to switch. Several desktops work
like Windows' virtual desktops: the Task View button next to search lists
them (switch, add, close), Ctrl+Super+Left/Right switch, Ctrl+Super+D adds
one, Ctrl+Super+F4 closes one, and Ctrl+Super+Shift+Left/Right take the
focused window along. Apps with tray icons (chat, sync, VPN clients) show
them next to the clock (StatusNotifierItem): click to open the app,
right-click for its menu.

What is in `~/Desktop` shows on the wallpaper of the main screen: folders,
files (photos as thumbnails) and app launchers. Double-click to open;
right-click an icon for Open, Show in Files and Move to Trash, or the
desktop for New Folder, Open Desktop in Files and Change Wallpaper. A
launcher only runs once it is trusted (executable): a downloaded one says
so, and right-click → Allow Launching trusts it.

A screen reader is built in: Super+Alt+S (or Oriel Settings →
Accessibility) turns Orca on and off, anywhere, the lock screen included.
Orca reads the apps through AT-SPI and takes its own keys (its Insert or
Caps Lock modifier) through the compositor's keyboard monitor, the
`org.freedesktop.a11y.KeyboardMonitor` interface GNOME and KDE provide.
Avalonia apps serve screen readers from its X11 backend only (12.1), so
the Oriel apps run through Xwayland while a screen reader is on.

Oriel has its own portal (`oriel-portal`), where apps of every toolkit
ask the desktop for things: they get Oriel Files as their Open and Save
dialog and for "Open with", follow dark mode and the accent colour, and can
take screenshots (through the compositor, which only lets the portal ask).

To make an app that looks like the Oriel apps, start from the
[Oriel app template](https://github.com/fhornsby/OrielAvaloniaTemplate)
(`dotnet new oriel-app`): Avalonia with the Oriel window, controls,
menus and dark mode already set up.

Like Windows, right-click an app in the start menu or on the taskbar to pin
or unpin it, drag taskbar apps to reorder them, and hover one to see its
name. The clock and status icons open the quick settings: Wi-Fi, Bluetooth,
Do Not Disturb, Dark Mode, volume and brightness. Dark mode is the
desktop's colour scheme, so the shell and the apps switch together. The
volume, brightness, microphone and playback keys work everywhere, the lock
screen included, and show the new level above the taskbar. When an app
needs administrator rights (mounting a disk, changing system settings),
the shell asks for your password: it is the session's polkit agent.
Screens turn off after ten idle minutes (Oriel Settings → Displays changes
that; video players keep them on) and wake at the first input.

![The Oriel shell: taskbar and start menu over a translucent Avalonia window](docs/images/shell.png)

![A translucent Avalonia window with a Oriel title bar and background blur](docs/images/decorations.png)

## Installing

On Ubuntu 24.04 or newer (or Debian 12 or newer), from a checkout:

```sh
git clone https://github.com/fhornsby/Oriel.git && cd Oriel
./install.sh
```

It installs the packages Oriel needs with apt, Rust with rustup (in
`~/.cargo`), builds the compositor and the shell, and installs them to
`/usr/local`. It asks for sudo when it needs it.

On a computer without a login screen (Ubuntu Server), it also sets up
Oriel's: [greetd](https://sr.ht/~kennylevinsen/greetd/) with the Oriel
greeter, which looks like the lock screen. Restart, and the computer starts
to it: pick who you are, type your password, and you are in Oriel. A
computer that already has a login screen (GDM, SDDM, LightDM) keeps it, and
"Oriel" appears in its session list.

On FreeBSD (14 or newer), the same `./install.sh` installs with `pkg`
instead and sets up seatd; [docs/freebsd.md](docs/freebsd.md) says what
differs, and how to run Oriel in a virtual machine without a GPU driver.

Options: `--no-login-screen` leaves how the computer starts alone,
`--tty-autostart` starts Oriel when you log in on tty1, `--with-dotnet`
adds the .NET 8 SDK and the Avalonia smoke test, `--uninstall` removes what
it installed (and puts back greetd's own configuration). Without a login
screen, run `oriel-session` from a text console.

## Building

Requires Rust 1.88+ and the development packages for Wayland, libinput,
libseat, udev, GBM, libdrm, xkbcommon, EGL/GLES, Pixman,
libdisplay-info and PipeWire (with libclang for its bindings). On FreeBSD,
`install-freebsd.sh` lists the ports. On Debian/Ubuntu:

```sh
sudo apt install libwayland-dev libinput-dev libseat-dev libudev-dev libgbm-dev \
  libdrm-dev libxkbcommon-dev libegl-dev libgles-dev libpixman-1-dev \
  libdisplay-info-dev libegl-mesa0 libpam0g-dev pkg-config xwayland
cargo build --release
# The shell is a separate Cargo workspace:
cargo build --release --manifest-path shell/Cargo.toml
```

## Running

```sh
# Nested inside an existing Wayland or X11 session (development):
cargo run -p oriel-compositor -- --backend winit

# As the real session, from a VT or a display manager:
oriel-compositor --backend udev

# Without any display hardware (tests, CI); runs a command and exits with
# its status:
oriel-compositor --backend headless -- oriel-protocol-check
```

Clients started by the compositor (key bindings, `spawn-at-startup`) get
`WAYLAND_DISPLAY` and, once Xwayland is up, `DISPLAY`. Unless configured
otherwise, the compositor starts `oriel-shell` from `PATH` (taskbar, start
menu, wallpaper).

For a display-manager session install (`install.sh` does this, with
`/usr/local/bin` for the binaries):

| File | Destination |
|---|---|
| `target/release/oriel-compositor` | `/usr/bin/` |
| `shell/target/release/oriel-shell` | `/usr/bin/` |
| `resources/wallpapers/oriel-default.jpg` | `/usr/share/backgrounds/oriel/` |
| `resources/oriel-session` | `/usr/bin/` |
| `resources/oriel-greeter` | `/usr/bin/` (greetd's `default_session` command; see `install.sh`) |
| `resources/oriel.desktop` | `/usr/share/wayland-sessions/` |
| `target/release/oriel-portal` | `/usr/libexec/` |
| `resources/oriel-portals.conf` | `/usr/share/xdg-desktop-portal/` |
| `resources/oriel.portal` | `/usr/share/xdg-desktop-portal/portals/` |
| `resources/org.freedesktop.impl.portal.desktop.oriel.service` | `/usr/share/dbus-1/services/` (with `@PREFIX@` replaced) |
| `resources/pam.d/oriel-lock` | `/etc/pam.d/` (lock screen; falls back to `login`) |

Avalonia apps: translucent windows work on both backends. Avalonia's
Wayland backend has no blur protocol, so to blur behind its windows an app
calls `RequestBlur` on `io.github.fhornsby.Oriel.Compositor` (session bus,
`/io/github/fhornsby/Oriel/Compositor`, interface `io.github.fhornsby.Oriel.Compositor1`); it returns
whether blur is on and `BlurChanged` follows the Translucency setting.
Apps made from the Oriel app template do this already; others can be
listed in `blur.app-ids` instead. Plain Avalonia windows get the Oriel title bar; apps that draw their
own chrome should set `WindowDecorations="BorderOnly"` and
`ExtendClientAreaToDecorationsHint="True"`. See
[docs/protocols.md](docs/protocols.md).

Settings apps (Oriel Settings) write `~/.config/oriel/settings.toml`:
`wallpaper`, `wallpaper-mode`, `translucency`, the keyboard (layouts, key
repeat) and the mouse and touchpad (speed, scrolling, tap to click). The
shell and the compositor watch it and apply changes straight away; its
values win over the hand-written files below. The keys are listed in
`compositor/src/desktop_settings.rs` and `shell/src/desktop.rs`. The
display layout (resolution, refresh rate, scale, rotation, arrangement)
goes to `~/.config/oriel/displays.toml`, in `compositor.toml`'s
`[[output]]` format, and also applies straight away; Night Shift warms the
screens after sunset.

Configuration lives in `~/.config/oriel/compositor.toml` and
`~/.config/oriel/shell.toml`; see
[`resources/compositor.example.toml`](resources/compositor.example.toml) and
[`resources/shell.example.toml`](resources/shell.example.toml).
The keyboard layout is the system one (`/etc/default/keyboard` on Debian,
`localectl` elsewhere) unless `input.keyboard.layout` is set.
Logging is controlled with `ORIEL_LOG` (e.g. `ORIEL_LOG=oriel_compositor=debug`).

Default key bindings: `Super` (tap) start menu, `Super+Return` terminal
(the first installed of Alacritty, foot and xterm), `Super+Q` close, `Super+Up` maximize, `Super+F`
fullscreen, `Super+Down` minimize, `Super+L` lock, `Super+Alt+S` screen reader, `Alt+Tab` cycle windows, `Print`
screenshot (saved to `~/Pictures/Screenshots` and copied), `Alt+Print`
screenshot of the focused window, `Super+Shift+E` quit, `Ctrl+Alt+F1…F12`
switch VT.

The shell also runs the XDG autostart entries, locks the screen after 10
idle minutes, before suspend and on `loginctl lock-session` (the lock screen
is `oriel-shell lock`), and is the notification daemon. The login screen is
the same screen, `oriel-shell greeter`, under `oriel-compositor --greeter`
(no key bindings, apps or Xwayland); it asks greetd to check the password
and start `oriel-session`.

## Testing

```sh
cargo test --workspace
cargo test --manifest-path shell/Cargo.toml
cargo build --workspace
target/debug/oriel-compositor --backend headless -- target/debug/oriel-protocol-check

# A real Avalonia 12.1 app (needs the .NET 8 SDK), on the native Wayland
# backend, then on the X11 backend through Xwayland:
dotnet build tests/avalonia-smoke -c Release
target/debug/oriel-compositor --backend headless -- \
  dotnet tests/avalonia-smoke/bin/Release/net8.0/AvaloniaSmoke.dll
target/debug/oriel-compositor --backend headless -- \
  dotnet tests/avalonia-smoke/bin/Release/net8.0/AvaloniaSmoke.dll --x11
```

![Avalonia 12.1 on the native Wayland backend at 1.5x scale, rendered by the headless backend](docs/images/avalonia-wayland-1.5x.png)

To try the smoke test inside a real Oriel session, install it into the
start menu (it needs the .NET 8 SDK; the script says how to get it on Debian):

```sh
tests/avalonia-smoke/install.sh    # --uninstall removes it
```

Then search the start menu for "avalonia". Started from the menu, the
window stays open and shows the results. Its output, including startup
errors, goes to `~/.local/state/oriel/avalonia-smoke.log`.

The start menu lists every app with a `.desktop` file in
`~/.local/share/applications` or `/usr/share/applications`. It rereads them
a few seconds after they change, so you don't need to restart the shell after
installing an app.

## Licence

Copyright © 2026 Frederick Hornsby.

Oriel is free software: you can redistribute it and/or modify it under the
terms of the GNU General Public License as published by the Free Software
Foundation, either version 3 of the License, or (at your option) any later
version. See [LICENSE](LICENSE).
