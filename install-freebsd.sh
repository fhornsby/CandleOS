#!/bin/sh
# Install Oriel on FreeBSD (14 or newer). install.sh runs this on FreeBSD.
#
#   ./install-freebsd.sh                 install packages, build, install
#   ./install-freebsd.sh --tty-autostart also start Oriel when you log in
#                                        on the first console (ttyv0)
#   ./install-freebsd.sh --no-deps       skip pkg (packages already installed)
#   ./install-freebsd.sh --uninstall     remove what a previous run installed
#
# Run it as your normal user from a checkout; it asks for sudo (or doas)
# when it needs it. Rust comes from rustup (per user), since Oriel pins a
# newer Rust than the packaged one.
#
# What it sets up besides Oriel itself:
# * seatd, which lets you open the screen and input devices without root
#   (you join the video group), and dbus;
# * the operator group for you, so the start menu can restart, shut down
#   and sleep (shutdown(8) and zzz(8));
# * the lock screen's password check, through unix-selfauth-helper (as for
#   swaylock: FreeBSD's pam_unix only works as root);
# * Oriel in the session list of SDDM or ly, if you use one. greetd, which
#   Oriel's own login screen needs, is not in FreeBSD's ports.
#
# The screen needs a DRM driver: drm-kmod's i915kms, amdgpu or radeonkms.
# The script says which one the computer wants but does not load it. In a
# virtual machine without one, it installs a minimal Xorg instead, for
# Oriel to run in a full-screen window of (see the end, and docs/freebsd.md).
set -eu

PREFIX=/usr/local
MANIFEST=$PREFIX/share/oriel/installed-files
INTER_URL=https://github.com/rsms/inter/releases/download/v4.1/Inter-4.1.zip
INTER_SHA256=9883fdd4a49d4fb66bd8177ba6625ef9a64aa45899767dde3d36aa425756b11e

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33mwarning:\033[0m %s\n' "$*" >&2; }
die() { printf '\033[1;31merror:\033[0m %s\n' "$*" >&2; exit 1; }

[ "$(uname -s)" = FreeBSD ] || die "this script is for FreeBSD; use install.sh"

deps=1 tty_autostart=0 uninstall=0
for arg in "$@"; do
    case $arg in
        --no-deps) deps=0 ;;
        --tty-autostart) tty_autostart=1 ;;
        --uninstall) uninstall=1 ;;
        -h | --help) sed -n '2,27p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) die "unknown option $arg (see --help)" ;;
    esac
done

major=$(uname -r | cut -d. -f1)
[ "$major" -ge 14 ] 2>/dev/null || warn "FreeBSD $(uname -r) is older than 14; Oriel is tested on 14 and newer"

user=$(id -un)
if [ "$(id -u)" -eq 0 ]; then
    die "run this as your normal user, not as root; it asks for sudo or doas itself"
elif command -v sudo >/dev/null; then
    SUDO=sudo
elif command -v doas >/dev/null; then
    SUDO=doas
else
    die "sudo or doas is needed: as root, run  pkg install sudo  and allow yourself in visudo"
fi

# The first-console autostart, in ~/.profile (sh) and ~/.login (tcsh).
profile_files="$HOME/.profile $HOME/.login"

# --------------------------------------------------------------------------
# Uninstall
# --------------------------------------------------------------------------

if [ $uninstall -eq 1 ]; then
    [ -f "$MANIFEST" ] || die "nothing to uninstall ($MANIFEST not found)"
    say "Removing the installed files"
    while IFS= read -r file; do
        $SUDO rm -f "$file"
    done < "$MANIFEST"
    $SUDO rm -f "$MANIFEST"
    $SUDO rmdir "$PREFIX/share/oriel" "$PREFIX/share/backgrounds/oriel" "$PREFIX/share/fonts/Inter" 2>/dev/null || true
    for file in $profile_files; do
        if grep -q '# oriel-tty-autostart' "$file" 2>/dev/null; then
            sed -i '' '/# oriel-tty-autostart/,/# end oriel-tty-autostart/d' "$file"
            say "Removed the console autostart from $file"
        fi
    done
    say "Done. Packages, services (seatd, dbus), group memberships and ~/.cargo are left in place."
    exit 0
fi

# --------------------------------------------------------------------------
# Packages
# --------------------------------------------------------------------------

# Build: Rust crates link against these (PipeWire, for screen sharing,
# through bindings generated with libclang, from llvm). Input devices come
# through libudev-devd, FreeBSD's libudev; PAM is in the base system.
BUILD_PORTS="devel/git devel/pkgconf ftp/curl devel/llvm
    graphics/wayland devel/libudev-devd x11/libinput sysutils/seatd
    graphics/libdrm graphics/mesa-libs x11/libxkbcommon x11/pixman
    multimedia/pipewire"
# Run: Mesa's drivers (also software rendering in VMs), Xwayland for X11
# apps, the session bus, fonts and icons, a terminal, pactl for the volume
# slider, xdg-open, xdg-desktop-portal (apps' file dialogs, settings and
# screen sharing), the lock screen's password helper, ConsoleKit2 and
# polkit (sessions and permissions, where Linux has logind), gsettings with
# dconf (appearance), PipeWire's session manager, UPower, and the screen
# reader (Orca, at-spi2-core, speech-dispatcher with eSpeak NG), which stays
# off until it is turned on (Super+Alt+S).
RUN_PORTS="graphics/mesa-dri x11-servers/xwayland devel/dbus
    x11-themes/adwaita-icon-theme x11-fonts/dejavu x11/alacritty
    audio/pulseaudio devel/xdg-utils devel/xdg-user-dirs
    deskutils/xdg-desktop-portal security/unix-selfauth-helper
    sysutils/consolekit2 sysutils/polkit devel/glib20
    devel/gsettings-desktop-schemas devel/dconf multimedia/wireplumber
    sysutils/upower accessibility/at-spi2-core accessibility/orca
    accessibility/speech-dispatcher audio/espeak-ng"

# The DRM driver the screen needs, from the graphics card's PCI vendor.
gpu_driver=
gpu=$(pciconf -lv 2>/dev/null | grep -B4 -E 'class *= display' | grep -E '^ *vendor' | head -n 1 || true)
case $gpu in
    *Intel*) gpu_driver=i915kms ;;
    *AMD* | *ATI*) gpu_driver="amdgpu (or radeonkms for cards older than GCN)" ;;
esac
drm_loaded=0
ls /dev/dri/card* >/dev/null 2>&1 && drm_loaded=1
# Without either (most virtual machines), Oriel runs in a full-screen
# window of Xorg (UEFI framebuffer or VESA), which needs these too; winit,
# which draws that window, loads the X libraries itself.
xorg=0
if [ $drm_loaded -eq 0 ] && [ -z "$gpu_driver" ]; then
    xorg=1
    RUN_PORTS="$RUN_PORTS x11/xorg-minimal x11-drivers/xf86-video-scfb x11-drivers/xf86-video-vesa
        x11/libXcursor x11/libXrandr x11/libXi"
fi

if [ $deps -eq 1 ]; then
    say "Updating the package catalogue (sudo pkg)"
    $SUDO pkg update
    install_ports=
    for port in $BUILD_PORTS $RUN_PORTS; do
        if [ -n "$(pkg rquery '%n' "$port" 2>/dev/null)" ]; then
            install_ports="$install_ports $port"
        else
            missing="${missing:-} $port"
        fi
    done
    # Say what the repository lacks rather than skipping it quietly.
    [ -n "${missing:-}" ] && warn "not in this package repository, skipped:$missing"
    say "Installing packages"
    # shellcheck disable=SC2086
    $SUDO pkg install -y $install_ports
fi

# --------------------------------------------------------------------------
# Services, groups
# --------------------------------------------------------------------------

# seatd hands the compositor the screen and input devices (libseat), and
# lets members of the video group ask; the session bus needs the system one.
say "Enabling dbus and seatd"
for service in dbus seatd; do
    if [ -x "$PREFIX/etc/rc.d/$service" ]; then
        $SUDO sysrc "${service}_enable=YES" >/dev/null
        $SUDO service "$service" status >/dev/null 2>&1 || $SUDO service "$service" start \
            || warn "could not start $service"
    else
        warn "$service is not installed (--no-deps?)"
    fi
done

# video: seatd, and the backlight. operator: shutdown(8), and zzz(8)
# through /dev/acpi.
groups_added=
for group in video operator; do
    if ! id -Gn "$user" | tr ' ' '\n' | grep -qx "$group"; then
        $SUDO pw groupmod "$group" -m "$user"
        groups_added="$groups_added $group"
    fi
done
[ -n "$groups_added" ] && say "Added you to:$groups_added (log out and in again for it to apply)"

# --------------------------------------------------------------------------
# Source
# --------------------------------------------------------------------------

src=$(cd "$(dirname "$0")" 2>/dev/null && pwd || true)
if [ -z "$src" ] || [ ! -f "$src/shell/Cargo.toml" ]; then
    src=$HOME/.local/src/oriel
    repo=${ORIEL_REPO:-https://github.com/fhornsby/Oriel.git}
    if [ -d "$src/.git" ]; then
        say "Updating $src"
        git -C "$src" pull --ff-only
    else
        say "Cloning $repo to $src"
        git clone ${ORIEL_REF:+--branch "$ORIEL_REF"} "$repo" "$src"
    fi
fi
cd "$src"

# --------------------------------------------------------------------------
# Rust
# --------------------------------------------------------------------------

[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
if ! command -v rustup >/dev/null; then
    say "Installing Rust with rustup (to ~/.cargo)"
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
    . "$HOME/.cargo/env"
fi
# rust-toolchain.toml pins the version; this installs it if needed.
rustup show active-toolchain >/dev/null 2>&1 || rustup toolchain install 2>/dev/null || true

# --------------------------------------------------------------------------
# Build
# --------------------------------------------------------------------------

# bindgen (PipeWire's bindings) with the packaged LLVM's libclang rather
# than whichever it finds first, as FreeBSD's niri port does.
if [ -z "${LLVM_CONFIG_PATH:-}" ]; then
    LLVM_CONFIG_PATH=$(ls "$PREFIX"/bin/llvm-config[0-9]* 2>/dev/null | sort -V | tail -n 1)
    [ -n "$LLVM_CONFIG_PATH" ] && export LLVM_CONFIG_PATH
fi

say "Building the compositor and portal (a few minutes the first time)"
cargo build --release --locked -p oriel-compositor -p oriel-portal
say "Building the shell"
cargo build --release --locked --manifest-path shell/Cargo.toml

# --------------------------------------------------------------------------
# Install
# --------------------------------------------------------------------------

say "Installing to $PREFIX ($SUDO)"
installed=$(mktemp -t oriel-install)
put() { # mode source destination [install options]
    $SUDO mkdir -p "$(dirname "$3")"
    # shellcheck disable=SC2086
    $SUDO install -m "$1" ${4:-} "$2" "$3"
    echo "$3" >> "$installed"
}
# Stripped: the release profile keeps line tables for development.
put 755 target/release/oriel-compositor "$PREFIX/bin/oriel-compositor" -s
put 755 shell/target/release/oriel-shell "$PREFIX/bin/oriel-shell" -s
put 755 resources/oriel-session "$PREFIX/bin/oriel-session"
put 644 resources/wallpapers/oriel-default.jpg "$PREFIX/share/backgrounds/oriel/oriel-default.jpg"
put 755 target/release/oriel-portal "$PREFIX/libexec/oriel-portal" -s
put 644 resources/oriel-portals.conf "$PREFIX/share/xdg-desktop-portal/oriel-portals.conf"
put 644 resources/oriel.portal "$PREFIX/share/xdg-desktop-portal/portals/oriel.portal"
portal_service=$(mktemp -t oriel-portal)
sed "s|@PREFIX@|$PREFIX|" resources/org.freedesktop.impl.portal.desktop.oriel.service > "$portal_service"
put 644 "$portal_service" "$PREFIX/share/dbus-1/services/org.freedesktop.impl.portal.desktop.oriel.service"
rm -f "$portal_service"
put 644 resources/pam.d/oriel-lock.freebsd "$PREFIX/etc/pam.d/oriel-lock"
# For SDDM and ly; point it at the binary we installed.
session=$(mktemp -t oriel-session)
sed "s|^Exec=.*|Exec=$PREFIX/bin/oriel-session|" resources/oriel.desktop > "$session"
put 644 "$session" "$PREFIX/share/wayland-sessions/oriel.desktop"
rm -f "$session"

# Inter, the shell's typeface, is not in FreeBSD's ports: the upstream
# release, checked against the hash it had when this script was written.
if ! fc-list 2>/dev/null | grep -q 'Inter'; then
    say "Installing the Inter typeface"
    work=$(mktemp -d -t oriel-inter)
    if fetch -q -o "$work/inter.zip" "$INTER_URL" \
        && [ "$(sha256 -q "$work/inter.zip")" = "$INTER_SHA256" ] \
        && unzip -q -d "$work" "$work/inter.zip" 'extras/ttf/Inter-*.ttf' LICENSE.txt; then
        for font in "$work"/extras/ttf/Inter-*.ttf; do
            put 644 "$font" "$PREFIX/share/fonts/Inter/$(basename "$font")"
        done
        put 644 "$work/LICENSE.txt" "$PREFIX/share/fonts/Inter/LICENSE.txt"
        $SUDO fc-cache -f "$PREFIX/share/fonts/Inter" >/dev/null 2>&1 || true
    else
        warn "could not download Inter; the shell uses another font"
    fi
    rm -rf "$work"
fi

$SUDO mkdir -p "$(dirname "$MANIFEST")"
if [ -f "$MANIFEST" ]; then
    cat "$MANIFEST" >> "$installed"
fi
sort -u "$installed" | $SUDO tee "$MANIFEST" >/dev/null
rm -f "$installed"

# --------------------------------------------------------------------------
# Starting
# --------------------------------------------------------------------------

if [ $tty_autostart -eq 1 ]; then
    for file in $profile_files; do
        grep -q '# oriel-tty-autostart' "$file" 2>/dev/null && continue
        case $file in
            *.login)
                # tcsh, the shell of older FreeBSD accounts.
                [ -f "$file" ] || continue
                cat >> "$file" <<'EOF'
# oriel-tty-autostart (added by Oriel install-freebsd.sh; remove with --uninstall)
if ( ! $?WAYLAND_DISPLAY && ! $?DISPLAY && `tty` == /dev/ttyv0 ) exec /usr/local/bin/oriel-session
# end oriel-tty-autostart
EOF
                ;;
            *)
                cat >> "$file" <<'EOF'
# oriel-tty-autostart (added by Oriel install-freebsd.sh; remove with --uninstall)
if [ -z "${WAYLAND_DISPLAY:-}" ] && [ -z "${DISPLAY:-}" ] && [ "$(tty)" = /dev/ttyv0 ]; then
    exec /usr/local/bin/oriel-session
fi
# end oriel-tty-autostart
EOF
                ;;
        esac
    done
    say "Oriel now starts when you log in on the first console (ttyv0)"
fi

say "Oriel is installed."
cat <<EOF

  Start it:
    * from a text console: log in and run
        oriel-session$( [ $tty_autostart -eq 1 ] && printf '\n      (on the first console it starts by itself)')
    * from SDDM or ly: pick "Oriel" in the session list.
EOF
if [ $drm_loaded -eq 0 ]; then
    if [ -n "$gpu_driver" ]; then
        cat <<EOF

  The screen needs the $gpu_driver driver, which is not loaded:
      $SUDO pkg install graphics/drm-kmod
      $SUDO sysrc kld_list+=${gpu_driver%% *}
  then restart.
EOF
    elif [ $xorg -eq 1 ]; then
        cat <<EOF

  No DRM driver is loaded (/dev/dri is empty), as in most virtual machines,
  so the console and SDDM ways above cannot show Oriel. Run it in a
  full-screen window of Xorg instead (installed above), from a console:
      ORIEL_WINIT_FULLSCREEN=1 startx $PREFIX/bin/oriel-session
EOF
    fi
fi
cat <<EOF

  Keys: Super opens the start menu, Super+Return a terminal (Alacritty),
  Super+Q closes a window, Super+L locks, Super+Shift+E logs out.

  Settings: ~/.config/oriel/compositor.toml and shell.toml
  (examples in $src/resources). Log: ~/.local/state/oriel/session.log
  More: $src/docs/freebsd.md
EOF
if [ -n "$groups_added" ]; then
    echo
    echo "  Log out and in again first: you joined the$groups_added group(s)."
fi
