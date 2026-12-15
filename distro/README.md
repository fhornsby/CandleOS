# The Candle distro

Candle is Debian 13 ("trixie") with the Candle desktop on top. This folder
and `debian/` at the top of the repository hold everything that turns this
repository into an installable ISO; GitHub builds it, so nothing needs
building on your own computer.

## Getting an ISO

- **Test build:** open the **ISO** workflow in the Actions tab and choose
  **Run workflow**.
  When it finishes, the ISO is under **Artifacts** as `iso`, kept for a
  week.
- **Release:** push a tag, for example `git tag v0.0.1 && git push origin
  v0.0.1`. The workflow attaches `candle-0.0.1-amd64.iso` and `SHA256SUMS`
  to a GitHub Release of that name.

The ISO is never committed to git: it is over a gigabyte, GitHub refuses
files over 100 MB, and every rebuild would stay in the history forever.

## Trying it

Boot the ISO (in a virtual machine, or written to a USB stick). It logs
straight into Candle as `user` (password `live`). **Install Candle** in the
start menu runs the installer. In QEMU, with UEFI:

```sh
qemu-img create -f qcow2 disk.qcow2 40G
qemu-system-x86_64 -enable-kvm -m 4G -bios /usr/share/ovmf/OVMF.fd \
  -cdrom candle-0.0.1-amd64.iso -drive file=disk.qcow2,if=virtio
```

UEFI installs work offline. BIOS installs need a network connection,
because Debian's installer settings download `grub-pc` for them.

## What is where

| Path | What it is |
| --- | --- |
| `debian/` | The Candle desktop as four packages: `candle-compositor`, `candle-shell`, `candle-portal`, `candle-session` |
| `distro/webkit/` | WPE WebKit, as `candle-wpewebkit` and `candle-wpewebkit-dev`: Debian and Ubuntu don't package it |
| `distro/meta/` | The distro's own packages: `candle-base` (services and the greetd login screen), `candle-desktop` (everything installed), `candle-live` (live session only) |
| `distro/live/` | live-build configuration for the ISO |
| `.github/workflows/iso.yml` | Builds the packages in Debian 13, then the ISO |

The login screen is greetd running `candle-greeter`. `candle-base` points
greetd at `/etc/candle/greetd.toml` with a systemd drop-in, so Debian's own
`/etc/greetd/config.toml` is left alone.

The installer is Calamares with Debian's settings, renamed to Candle by a
build hook (`distro/live/config/hooks/live/0100-candle.hook.chroot`), with
its display-manager step removed because `candle-base` already configures
greetd.

## The apps

Dossier, Candle Settings, Candle Terminal, Candle Calendar, Candle Browser
and Athena are built from their own (private) repositories, at whatever
commit each one's default branch is on, with the packaging in
`distro/apps/`. The workflow reads those repositories with the
`CANDLE_APPS_TOKEN` secret: a fine-grained token with read-only
**Contents** access to the six of them. When the token expires,
make a new one and replace the secret.

Candle Terminal is the desktop's terminal: `candle-desktop` depends on it
(or alacritty, if it didn't build), it's `x-terminal-emulator`, and
`/etc/xdg/candle-xdg-terminals.list` makes it the one xdg-terminal-exec opens
in the Candle session. Its build needs cargo too, for the terminal widget's
native half on alacritty_terminal.

Candle Browser is the desktop's web browser: `candle-desktop` recommends it
(or Firefox, if it didn't build), it's `x-www-browser`, and
`/etc/xdg/candle-mimeapps.list` makes it the one web pages and links open in
in the Candle session. It's the first browser pinned to the dock.

It runs on WPE WebKit, which neither Debian nor Ubuntu packages, so the
workflow builds that too (`distro/webkit/`), always the newest stable
release, so its security fixes get in: `latest-stable.sh` picks it from
WebKit's release tags and `fetch.sh` downloads it from wpewebkit.org. That
build takes a few hours, so its packages are cached by version and kept
until a newer release comes out, the packaging changes, or nobody has run
the workflow for a week. `candle-wpewebkit` goes in the ISO;
`candle-wpewebkit-dev` (headers and pkg-config files) is only for building
the browser, and stays out.

An app that fails to build is left out of that ISO; the rest still go in.
They are built with the official LDC release, because Debian 13's LDC
(1.40) is older than Mayfair needs (1.41).

Each app answers the portal requests that are its business, and says so
in its desktop file with `X-Candle-Portal=`: Dossier's has
`FileChooser;AppChooser;` (every app's Open and Save dialog, and "Open
with…"), Candle Settings' has `Access;` ("Allow this app to…?"). candle-portal
hands each request to the app that declares it (`portal/src/handlers.rs`), so
another app can take one on by declaring it too; one in
`~/.local/share/applications` wins over the system's.

Known gap: only Athena's desktop app is packaged, because its terminal app
has the same binary name.

## Not in the ISO yet

- Flatpaks, and a Candle Flatpak repository.
- A signed Candle APT repository, so installed systems get updates. For now
  the packages ride along inside the ISO.
