#!/bin/sh
# Install Oriel on Ubuntu (24.04 or newer) or Debian (12 or newer). On
# FreeBSD it runs install-freebsd.sh instead.
#
#   ./install.sh                 install packages, build, install
#   ./install.sh --no-login-screen  leave how the computer starts as it is
#                                (see below)
#   ./install.sh --tty-autostart also start Oriel when you log in on tty1
#   ./install.sh --with-dotnet   also install the .NET 8 SDK (per user) and
#                                the Avalonia smoke test app
#   ./install.sh --no-deps       skip apt (packages already installed)
#   ./install.sh --keep-network  leave networking as it is (see below)
#   ./install.sh --uninstall     remove what a previous run installed
#
# Run it as your normal user from a checkout; it asks for sudo when it
# needs it. Rust comes from rustup (per user), since the distribution's
# Rust is older than the version Oriel needs.
#
# It also installs the desktop services the quick settings and Oriel
# Settings use: NetworkManager, BlueZ, PipeWire, UPower and power
# profiles. On Ubuntu Server, where systemd-networkd runs the network,
# NetworkManager is made the network's manager as on Ubuntu Desktop, from
# the next boot (--keep-network skips that).
#
# Login screen: on a computer without one (Ubuntu Server), it installs
# greetd with Oriel's login screen, so the computer starts to it and logs
# you straight into Oriel. A computer that already has one (GDM, SDDM,
# LightDM) keeps it, with Oriel added to its session list.
#
# Run outside a checkout (e.g. `curl ... | sh`), it clones the repository
# to ~/.local/src/oriel first; ORIEL_REPO and ORIEL_REF pick the source.
set -eu

# FreeBSD has its own script: pkg, ports' paths, seatd, no systemd.
if [ "$(uname -s)" = FreeBSD ]; then
    freebsd=$(dirname "$0")/install-freebsd.sh
    [ -f "$freebsd" ] || {
        echo "error: install-freebsd.sh not found; clone the repository and run it from there" >&2
        exit 1
    }
    exec sh "$freebsd" "$@"
fi

PREFIX=/usr/local
MANIFEST=$PREFIX/share/oriel/installed-files
GREETD_CONFIG=/etc/greetd/config.toml
GREETD_BACKUP=/etc/greetd/config.toml.before-oriel

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
die() { printf '\033[1;31merror:\033[0m %s\n' "$*" >&2; exit 1; }

deps=1 dotnet=0 tty_autostart=0 uninstall=0 keep_network=0 reboot_needed=0 login_screen=1
for arg in "$@"; do
    case $arg in
        --no-deps) deps=0 ;;
        --with-dotnet) dotnet=1 ;;
        --tty-autostart) tty_autostart=1 ;;
        --keep-network) keep_network=1 ;;
        --no-login-screen) login_screen=0 ;;
        --uninstall) uninstall=1 ;;
        -h | --help) sed -n '2,31p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) die "unknown option $arg (see --help)" ;;
    esac
done

if [ "$(id -u)" -eq 0 ]; then
    [ -n "${SUDO_USER:-}" ] && die "run this as your normal user, not with sudo; it asks for sudo itself"
    SUDO=
else
    command -v sudo >/dev/null || die "sudo is needed (or run as root)"
    SUDO=sudo
fi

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
    $SUDO rmdir "$PREFIX/share/oriel" /usr/share/backgrounds/oriel 2>/dev/null || true
    if $SUDO grep -qs 'oriel-greeter' "$GREETD_CONFIG"; then
        if [ -f "$GREETD_BACKUP" ]; then
            $SUDO mv -f "$GREETD_BACKUP" "$GREETD_CONFIG"
        else
            $SUDO rm -f "$GREETD_CONFIG"
        fi
        $SUDO rm -rf /var/lib/oriel-greeter
        say "Put back greetd's own configuration (its text login screen)"
    fi
    if grep -q '# oriel-tty-autostart' "$HOME/.profile" 2>/dev/null; then
        sed -i '/# oriel-tty-autostart/,/# end oriel-tty-autostart/d' "$HOME/.profile"
        say "Removed the tty1 autostart from ~/.profile"
    fi
    say "Done. Packages installed with apt and ~/.cargo are left in place."
    exit 0
fi

# --------------------------------------------------------------------------
# From Lindos
# --------------------------------------------------------------------------

# Oriel used to be called Lindos: remove that install (its commands and
# its login session) and carry the settings over.
old_manifest=$PREFIX/share/lindos/installed-files
if [ -f "$old_manifest" ]; then
    say "Removing Lindos (Oriel's old name)"
    while IFS= read -r file; do
        $SUDO rm -f "$file"
    done < "$old_manifest"
    $SUDO rm -f "$old_manifest"
    $SUDO rmdir "$PREFIX/share/lindos" /usr/share/backgrounds/lindos 2>/dev/null || true
fi
config=${XDG_CONFIG_HOME:-$HOME/.config}
if [ -d "$config/lindos" ] && [ ! -e "$config/oriel" ]; then
    mv "$config/lindos" "$config/oriel"
    # The apps' ids changed with their names (taskbar pins name them).
    find "$config/oriel" -type f -exec sed -i \
        's/io\.github\.fhornsby\.Laurel\(Files\|Settings\|Terminal\)/io.github.fhornsby.Oriel.\1/g' {} +
    say "Moved your settings to $config/oriel"
fi
if grep -q '# lindos-tty-autostart' "$HOME/.profile" 2>/dev/null; then
    sed -i '/# lindos-tty-autostart/,/# end lindos-tty-autostart/d' "$HOME/.profile"
    tty_autostart=1 # added back below under the new name
fi

[ -r /etc/os-release ] && . /etc/os-release
case "${ID:-} ${ID_LIKE:-}" in
    *ubuntu* | *debian*) ;;
    *) die "this script supports Ubuntu and Debian (found ${PRETTY_NAME:-unknown})" ;;
esac

# The login screen: Oriel's own (greetd), unless the computer already has
# another display manager, which then lists Oriel among its sessions.
other_login_screen=
display_manager=$(readlink -f /etc/systemd/system/display-manager.service 2>/dev/null || true)
case $display_manager in
    "" | */display-manager.service | */greetd.service) ;;
    *) login_screen=0 other_login_screen=$(basename "$display_manager" .service) ;;
esac
[ -d /run/systemd/system ] || login_screen=0

# --------------------------------------------------------------------------
# Packages
# --------------------------------------------------------------------------

# Build: Rust crates link against these (PipeWire, for screen sharing,
# through bindings generated with libclang).
BUILD_PACKAGES="build-essential pkg-config curl git ca-certificates
    libwayland-dev libinput-dev libseat-dev libudev-dev libgbm-dev libdrm-dev
    libxkbcommon-dev libegl-dev libgles-dev libpixman-1-dev libdisplay-info-dev
    libpam0g-dev libpipewire-0.3-dev libclang-dev"
# Run: GPU drivers (Mesa, also software rendering in VMs), Xwayland for X11
# apps, the session bus, fonts and icons the shell uses, a terminal
# (Super+Return opens the first of alacritty, foot and xterm), pactl for the
# volume slider, xdg-open, and xdg-desktop-portal (apps' file dialogs,
# settings and screen sharing; the Oriel backend for it is built below).
RUN_PACKAGES="libegl1 libgles2 libgbm1 libegl-mesa0 libgl1-mesa-dri
    xwayland dbus-user-session fonts-inter adwaita-icon-theme
    alacritty pulseaudio-utils xdg-utils xdg-user-dirs
    xdg-desktop-portal"

# Whether apt has a package for this release.
available() { apt-cache policy "$1" 2>/dev/null | grep -q 'Candidate: [0-9]'; }

if [ $deps -eq 1 ]; then
    say "Installing packages (sudo apt)"
    $SUDO apt-get update
    # alacritty and fonts-inter are in Ubuntu's universe component, which
    # minimal and some cloud images leave out.
    if [ "${ID:-}" = ubuntu ] && ! apt-cache policy alacritty | grep -q 'Candidate: [0-9]'; then
        say "Enabling Ubuntu's universe component"
        $SUDO env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends software-properties-common
        $SUDO add-apt-repository -y universe
        $SUDO apt-get update
    fi
    # shellcheck disable=SC2086
    $SUDO env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        $BUILD_PACKAGES $RUN_PACKAGES

    # Desktop services, whichever this release has: networking (with Wi-Fi
    # support), Bluetooth, sound and screen sharing (PipeWire, with the
    # PulseAudio and ALSA front ends and wpctl), batteries, power modes (power-profiles-daemon,
    # or tuned-ppd where that replaced it), desktop settings (gsettings with
    # dconf, which Oriel Settings uses for appearance), polkit, which
    # lets the logged-in user switch Wi-Fi and Bluetooth, and
    # xdg-terminal-exec, which opens the default terminal, Qt's portal
    # plugins, which give Qt apps the Oriel file dialogs (and dark mode on
    # Qt 6.5 and newer), AccountsService, through which Oriel Settings
    # adds, changes and deletes user accounts, and the screen reader: Orca,
    # the accessibility bus it reads apps through, and speech
    # (speech-dispatcher with eSpeak NG). Orca stays off until it is turned
    # on (Super+Alt+S, or Oriel Settings → Accessibility).
    services=
    for package in network-manager wpasupplicant wireless-regdb dnsmasq-base \
        bluez pipewire-audio pipewire-pulse wireplumber rtkit upower \
        libglib2.0-bin gsettings-desktop-schemas dconf-gsettings-backend polkitd \
        xdg-terminal-exec qt6-xdgdesktopportal-platformtheme \
        qt5-xdgdesktopportal-platformtheme accountsservice \
        at-spi2-core orca speech-dispatcher speech-dispatcher-espeak-ng espeak-ng; do
        if available "$package"; then
            services="$services $package"
        else
            missing="${missing:-} $package"
        fi
    done
    # Say what this release lacks rather than skipping it quietly.
    [ -n "${missing:-}" ] && echo "warning: not available from apt here, skipped:$missing" >&2
    for package in power-profiles-daemon tuned-ppd; do
        if available "$package"; then
            services="$services $package"
            break
        fi
    done
    if [ $login_screen -eq 1 ]; then
        if available greetd; then
            services="$services greetd"
        else
            echo "warning: this release has no greetd package; no login screen" >&2
            login_screen=0
        fi
    fi
    say "Installing desktop services:$services"
    # shellcheck disable=SC2086
    $SUDO env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends $services
fi

# --------------------------------------------------------------------------
# Networking, Bluetooth
# --------------------------------------------------------------------------

if [ -d /run/systemd/system ]; then
    for unit in NetworkManager.service bluetooth.service; do
        if systemctl cat "$unit" >/dev/null 2>&1; then
            $SUDO systemctl enable --now "$unit" >/dev/null 2>&1 || echo "warning: could not start $unit" >&2
        fi
    done
fi

# Ubuntu Server runs the network with systemd-networkd through netplan, and
# its NetworkManager only manages Wi-Fi and modems: Ethernet would show as
# unmanaged and "Wi-Fi off" would do nothing useful. Do what Ubuntu Desktop
# does instead. Not applied live (that would drop an SSH session); from
# the next boot.
if [ $keep_network -eq 0 ] && [ -d /etc/netplan ] && command -v NetworkManager >/dev/null \
    && ! $SUDO grep -rqs 'renderer: *NetworkManager' /etc/netplan; then
    if $SUDO grep -rqs 'renderer: *networkd' /etc/netplan; then
        echo "warning: /etc/netplan asks for networkd explicitly; leaving networking as it is" >&2
    else
        say "Handing the network to NetworkManager, as on Ubuntu Desktop (from the next boot)"
        printf 'network:\n  version: 2\n  renderer: NetworkManager\n' \
            | $SUDO tee /etc/netplan/01-network-manager-all.yaml >/dev/null
        $SUDO chmod 600 /etc/netplan/01-network-manager-all.yaml
        # An empty file here overrides the package's "only Wi-Fi" default.
        $SUDO mkdir -p /etc/NetworkManager/conf.d
        $SUDO touch /etc/NetworkManager/conf.d/10-globally-managed-devices.conf
        # Nothing is left for networkd to bring up; waiting for it would
        # only delay boot.
        $SUDO systemctl disable systemd-networkd-wait-online.service >/dev/null 2>&1 || true
        reboot_needed=1
    fi
fi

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
# (Older rustup installs it on the first cargo call instead.)
rustup show active-toolchain >/dev/null 2>&1 || rustup toolchain install 2>/dev/null || true

# --------------------------------------------------------------------------
# Build
# --------------------------------------------------------------------------

say "Building the compositor and portal (a few minutes the first time)"
cargo build --release --locked -p oriel-compositor -p oriel-portal
say "Building the shell"
cargo build --release --locked --manifest-path shell/Cargo.toml

# --------------------------------------------------------------------------
# Install
# --------------------------------------------------------------------------

say "Installing to $PREFIX (sudo)"
installed=$(mktemp)
put() { # mode source destination [install options]
    $SUDO install -D -m "$1" ${4:-} "$2" "$3"
    echo "$3" >> "$installed"
}
# Stripped: the release profile keeps line tables for development.
put 755 target/release/oriel-compositor "$PREFIX/bin/oriel-compositor" -s
put 755 shell/target/release/oriel-shell "$PREFIX/bin/oriel-shell" -s
put 755 resources/oriel-session "$PREFIX/bin/oriel-session"
put 755 resources/oriel-greeter "$PREFIX/bin/oriel-greeter"
put 644 resources/wallpapers/oriel-default.jpg /usr/share/backgrounds/oriel/oriel-default.jpg
put 755 target/release/oriel-portal "$PREFIX/libexec/oriel-portal" -s
put 644 resources/oriel-portals.conf /usr/share/xdg-desktop-portal/oriel-portals.conf
put 644 resources/oriel.portal /usr/share/xdg-desktop-portal/portals/oriel.portal
portal_service=$(mktemp)
sed "s|@PREFIX@|$PREFIX|" resources/org.freedesktop.impl.portal.desktop.oriel.service > "$portal_service"
put 644 "$portal_service" /usr/share/dbus-1/services/org.freedesktop.impl.portal.desktop.oriel.service
rm -f "$portal_service"
put 644 resources/pam.d/oriel-lock /etc/pam.d/oriel-lock
# Display managers only look in /usr/share; point it at the binary we
# installed so it doesn't depend on the greeter's PATH.
session=$(mktemp)
sed "s|^Exec=.*|Exec=$PREFIX/bin/oriel-session|" resources/oriel.desktop > "$session"
put 644 "$session" /usr/share/wayland-sessions/oriel.desktop
rm -f "$session"
$SUDO mkdir -p "$(dirname "$MANIFEST")"
sort -u "$installed" | $SUDO tee "$MANIFEST" >/dev/null
rm -f "$installed"

# --------------------------------------------------------------------------
# Login screen
# --------------------------------------------------------------------------

if [ $login_screen -eq 1 ] && ! command -v greetd >/dev/null; then
    echo "warning: greetd is not installed (--no-deps?); no login screen" >&2
    login_screen=0
fi
if [ $login_screen -eq 1 ]; then
    say "Setting up the login screen (greetd)"
    if [ -f "$GREETD_CONFIG" ] && [ ! -f "$GREETD_BACKUP" ] && ! grep -q 'oriel-greeter' "$GREETD_CONFIG"; then
        $SUDO cp "$GREETD_CONFIG" "$GREETD_BACKUP"
    fi
    # greetd runs the greeter as its own user, on VT 7 (the package's
    # default), and the session it logs in on the same VT afterwards.
    printf '%s\n' \
        "# Oriel's login screen (written by Oriel's install.sh; --uninstall" \
        "# puts back what was here before)." \
        "[terminal]" \
        "vt = 7" \
        "" \
        "[default_session]" \
        "command = \"$PREFIX/bin/oriel-greeter\"" \
        "user = \"_greetd\"" \
        | $SUDO tee "$GREETD_CONFIG" >/dev/null
    # Where the greeter remembers who logged in last.
    $SUDO install -d -o _greetd -g _greetd -m 755 /var/lib/oriel-greeter
    $SUDO systemctl enable greetd.service >/dev/null 2>&1 || echo "warning: could not enable greetd" >&2
    # Start to the login screen rather than a text console.
    if [ "$(systemctl get-default)" != graphical.target ]; then
        $SUDO systemctl set-default graphical.target >/dev/null 2>&1
    fi
fi

if [ $tty_autostart -eq 1 ] && ! grep -q '# oriel-tty-autostart' "$HOME/.profile" 2>/dev/null; then
    cat >> "$HOME/.profile" <<'EOF'
# oriel-tty-autostart (added by Oriel install.sh; remove with --uninstall)
if [ -z "${WAYLAND_DISPLAY:-}" ] && [ -z "${DISPLAY:-}" ] && [ "$(tty)" = /dev/tty1 ]; then
    exec /usr/local/bin/oriel-session
fi
# end oriel-tty-autostart
EOF
    say "Oriel now starts when you log in on tty1"
fi

# --------------------------------------------------------------------------
# Optional: .NET and the Avalonia smoke test
# --------------------------------------------------------------------------

if [ $dotnet -eq 1 ]; then
    if ! command -v dotnet >/dev/null && [ ! -x "$HOME/.dotnet/dotnet" ]; then
        say "Installing the .NET 8 SDK to ~/.dotnet"
        $SUDO env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends libicu-dev >/dev/null 2>&1 || true
        curl -sSfL https://dot.net/v1/dotnet-install.sh | bash -s -- --channel 8.0 --install-dir "$HOME/.dotnet"
    fi
    say "Installing the Avalonia smoke test into the start menu"
    tests/avalonia-smoke/install.sh
fi

# --------------------------------------------------------------------------

say "Oriel is installed."
cat <<EOF

  Start it:
$(if [ $login_screen -eq 1 ]; then
    echo "    * restart the computer: it starts to Oriel's login screen (or run"
    echo "      sudo systemctl start greetd to see it now);"
elif [ -n "$other_login_screen" ]; then
    echo "    * from your login screen ($other_login_screen): log out, pick \"Oriel\" in"
    echo "      the session menu (the gear or the session list), and log in;"
fi)
    * from a text console (Ctrl+Alt+F3): log in and run
        oriel-session$( [ $tty_autostart -eq 1 ] && printf '\n      (on tty1 it starts by itself)')

  Keys: Super opens the start menu, Super+Return a terminal (Alacritty),
  Super+Q closes a window, Super+L locks, Super+Shift+E logs out.

  Settings: ~/.config/oriel/compositor.toml and shell.toml
  (examples in $src/resources). Log: ~/.local/state/oriel/session.log

  If "Oriel" is missing from the login screen, the display manager has
  Wayland sessions turned off (GDM does on some virtual GPUs); use the
  text console instead.
EOF
if [ $reboot_needed -eq 1 ]; then
    echo
    echo "  Restart the computer once, so NetworkManager takes over the network."
fi
