# Candle on FreeBSD

Candle runs on FreeBSD 14 and newer (amd64). CI builds it and runs its tests
and protocol checks on the newest FreeBSD 15 release; FreeBSD 16 (CURRENT)
uses the same code and packages.

## Installing

From a checkout, as your normal user (it asks for `sudo` or `doas`):

```sh
git clone https://github.com/fhornsby/CandleOS.git && cd CandleOS
./install.sh            # runs install-freebsd.sh on FreeBSD
```

It installs the packages Candle needs with `pkg`, Rust with rustup (in
`~/.cargo`), builds the compositor, portal and shell, and installs them to
`/usr/local`. It also:

* enables **dbus** and **seatd** (`sysrc`), and adds you to the **video**
  group, which seatd lets open the screen and input devices, and to
  **operator**, which may run `shutdown` and `zzz` for Restart, Shut Down
  and Sleep. Log out and in again for new groups to apply.
* installs the lock screen's PAM service as
  `/usr/local/etc/pam.d/candle-lock`, which checks your password through
  `unix-selfauth-helper` (FreeBSD's `pam_unix` only works as root; swaylock
  does the same).
* adds Candle to the session list of SDDM and ly
  (`/usr/local/share/wayland-sessions`).
* downloads the Inter typeface, which is not in the ports tree.

Options: `--tty-autostart` starts Candle when you log in on the first
console (`ttyv0`), `--no-deps` skips `pkg`, `--uninstall` removes what it
installed.

Candle's own login screen needs greetd, which FreeBSD does not package; use
the console, SDDM or ly.

## Starting it

**With a GPU driver** (Intel, AMD, Radeon through drm-kmod): from a text
console, run `candle-session`, or pick Candle in SDDM or ly. The installer
says which driver the computer needs if none is loaded:

```sh
sudo pkg install graphics/drm-kmod
sudo sysrc kld_list+=i915kms      # or amdgpu, radeonkms
```

**In a virtual machine** (VirtualBox, VMware, QEMU/KVM, bhyve): FreeBSD's
DRM drivers do not cover virtual GPUs, so there is no `/dev/dri` for the
compositor to draw on. Candle then runs as a full-screen window of a
minimal Xorg, rendering with Mesa's llvmpipe; the installer installs that
Xorg when it finds no GPU driver. From a text console:

```sh
CANDLE_WINIT_FULLSCREEN=1 startx /usr/local/bin/candle-session
```

`CANDLE_WINIT_FULLSCREEN=1` makes the window cover the X screen (there is no
window manager to do it). Pick the VM's display resolution in its firmware
or hypervisor settings: Xorg's framebuffer driver keeps the one it boots
with.

**Without any display** (to check the build): the headless backend renders
into memory and runs one command:

```sh
export XDG_RUNTIME_DIR=$(mktemp -d)
candle-compositor --backend headless -- foot   # or any Wayland client
```

From a checkout, `target/debug/candle-compositor --backend headless --
target/debug/candle-protocol-check` runs the same protocol checks as CI.

## What is different from Linux

| | Linux | FreeBSD |
|---|---|---|
| Seat (screen and input access) | logind or seatd | seatd (or ConsoleKit2) through libseat |
| Device discovery | udev | devd, through libudev-devd |
| Session, sleep inhibitors, lock signal, polkit session | logind | ConsoleKit2, when the session runs under it (`candle-session` starts one with `ck-launch-session`) |
| Restart, shut down, sleep | `systemctl` | `shutdown -r now`, `shutdown -p now`, `zzz` |
| Log out | `loginctl terminate-session` | ends the compositor |
| Battery | `/sys/class/power_supply` | `hw.acpi.battery.*` sysctls |
| Backlight | `/sys/class/backlight`, logind | `/dev/backlight/*` (video group) |
| Monitor make, model, serial | libdisplay-info | the EDID, read by the compositor (FreeBSD's libdisplay-info 0.4 has no Rust binding yet); the make is the PNP id, e.g. `DEL` |
| PipeWire's `pw_init`, `pw_deinit` (screen sharing) | as named | renamed `pipewire_init`, `pipewire_deinit` by FreeBSD's package (libutil has a `pw_init`); `third_party/pipewire-sys` declares them |
| A client's command line | `/proc/<pid>/cmdline` | the `kern.proc.args` sysctl |
| `XDG_RUNTIME_DIR` | made by logind | made by `pam_xdg` if enabled, else `candle-session` makes `/tmp/candle-runtime-<uid>` |
| Session bus | systemd's user bus | `candle-session` starts one with `dbus-run-session` |
| System keyboard layout | `/etc/default/keyboard`, `localectl` | `00-keyboard.conf`, `keyboard.conf` or `kbd-layout-multi.conf` in `/usr/local/etc/X11/xorg.conf.d`, else `input.keyboard.layout` in `compositor.toml` |

## Troubleshooting

The compositor's log is `~/.local/state/candle/session.log`
(`CANDLE_LOG=candle_compositor=debug` for more).

* **"failed to start a libseat session"**: seatd is not running
  (`sudo service seatd start`) or you are not in the video group yet (log
  out and in again).
* **"no GPU found"**: no DRM driver is loaded; see *Starting it* above.
* **No keyboard or mouse**: libinput reads evdev devices
  (`/dev/input/event*`). If they are missing or quiet, `kern.evdev.rcpt_mask`
  picks which drivers feed them: try `sysctl kern.evdev.rcpt_mask=12` (the
  hardware drivers) or `3` (sysmouse and kbdmux, which some VMs' emulated
  mice only report through).
* **The lock screen does not take your password**: install
  `security/unix-selfauth-helper` and check that
  `/usr/local/etc/pam.d/candle-lock` exists.
* **Restart or Shut Down does nothing**: join the operator group, or set
  `restart-command` and `shutdown-command` in `~/.config/candle/shell.toml`
  (for example to `["doas", "shutdown", "-r", "now"]`).
