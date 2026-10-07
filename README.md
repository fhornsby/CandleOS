# Lindos

A Linux desktop environment:

* **Compositor:** `lindos-compositor`, a Wayland compositor built on
  [Smithay](https://github.com/Smithay/smithay) (this repository).
* **Shell:** dock, panel, quick settings and other shell components,
  written with [iced](https://iced.rs) as layer-shell clients (to come).
* **Applications:** written with [Avalonia](https://avaloniaui.net), on its
  native Wayland backend or on X11 through Xwayland.

## Status

The compositor implements every Wayland global Avalonia's native Wayland
backend binds, at the versions it binds them, plus what the shell needs
(layer-shell, toplevel management for the dock, session lock, idle
notification). See [docs/protocols.md](docs/protocols.md) for the full
list and the known gaps, and [docs/architecture.md](docs/architecture.md)
for how it is put together.

## Building

Requires Rust 1.88+ and the development packages for Wayland, libinput,
libseat, udev, GBM, libdrm, xkbcommon, EGL/GLES, Pixman and
libdisplay-info. On Debian/Ubuntu:

```sh
sudo apt install libwayland-dev libinput-dev libseat-dev libudev-dev libgbm-dev \
  libdrm-dev libxkbcommon-dev libegl-dev libgles-dev libpixman-1-dev \
  libdisplay-info-dev pkg-config xwayland
cargo build --release
```

## Running

```sh
# Nested inside an existing Wayland or X11 session (development):
cargo run -p lindos-compositor -- --backend winit

# As the real session, from a VT or a display manager:
lindos-compositor --backend udev

# Without any display hardware (tests, CI); runs a command and exits with
# its status:
lindos-compositor --backend headless -- lindos-protocol-check
```

Clients started by the compositor (key bindings, `spawn-at-startup`) get
`WAYLAND_DISPLAY` and, once Xwayland is up, `DISPLAY`.

For a display-manager session install:

| File | Destination |
|---|---|
| `target/release/lindos-compositor` | `/usr/bin/` |
| `resources/lindos-session` | `/usr/bin/` |
| `resources/lindos.desktop` | `/usr/share/wayland-sessions/` |
| `resources/lindos-portals.conf` | `/usr/share/xdg-desktop-portal/` |

Configuration lives in `~/.config/lindos/compositor.toml`; see
[`resources/compositor.example.toml`](resources/compositor.example.toml).
Logging is controlled with `LINDOS_LOG` (e.g. `LINDOS_LOG=lindos_compositor=debug`).

Default key bindings: `Super+Q` close, `Super+Up` maximize, `Super+F`
fullscreen, `Super+Down` minimize, `Alt+Tab` cycle windows,
`Super+Shift+E` quit, `Ctrl+Alt+F1…F12` switch VT.

## Testing

```sh
cargo test --workspace
cargo build --workspace
target/debug/lindos-compositor --backend headless -- target/debug/lindos-protocol-check

# A real Avalonia 12.1 app (needs the .NET 8 SDK), on the native Wayland
# backend, then on the X11 backend through Xwayland:
dotnet build tests/avalonia-smoke -c Release
target/debug/lindos-compositor --backend headless -- \
  dotnet tests/avalonia-smoke/bin/Release/net8.0/AvaloniaSmoke.dll
target/debug/lindos-compositor --backend headless -- \
  dotnet tests/avalonia-smoke/bin/Release/net8.0/AvaloniaSmoke.dll --x11
```

![Avalonia 12.1 on the native Wayland backend at 1.5x scale, rendered by the headless backend](docs/images/avalonia-wayland-1.5x.png)
