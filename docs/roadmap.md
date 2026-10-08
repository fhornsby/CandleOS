# Roadmap: an XFCE-sized desktop

XFCE is a deliberately small, complete desktop: a window manager, a panel,
a desktop, a notifier, power management, a locker, a session manager and
settings. That is the scope Lindos aims for; GNOME/KDE-scale features are
out of scope. Apps (files, terminal, editor, viewer) are Avalonia apps and
are tracked separately.

Status: **done**, **partial**, **todo**.

| XFCE component | Lindos | Status |
|---|---|---|
| xfwm4: window management | `lindos-compositor`: placement, maximize, minimize, fullscreen, transient stacking, always on top | done |
| xfwm4: decorations | server-side title bars with traffic lights, window menu (right-click, long-press, `show_window_menu`) | done |
| xfwm4: compositing effects | blur, shadows | done |
| xfwm4: Alt+Tab switcher with previews | cycling works, no switcher UI | partial |
| xfwm4: edge snapping / tiling (Windows "Snap") | | todo |
| xfwm4: workspaces | | todo |
| xfce4-panel: tasklist, launcher, clock | `lindos-shell` taskbar | done |
| xfce4-panel: start menu / appfinder | start menu with search | done |
| xfce4-panel: status (volume, network, battery, brightness) | quick settings (no Bluetooth device list yet) | done |
| xfce4-panel: system tray (StatusNotifierItem) | | todo |
| xfdesktop: wallpaper | shell, per output | done |
| xfdesktop: desktop icons, desktop menu | | todo |
| xfce4-notifyd | shell notification daemon, toasts, Do Not Disturb | done |
| xfce4-power-manager: idle lock/suspend | shell, `ext-idle-notify`, logind | done |
| xfce4-power-manager: screen blanking (DPMS) | needs `wlr-output-power-management` | todo |
| xfce4-screensaver / light-locker | `lindos-shell lock` (`ext-session-lock`, PAM), Super+L, before sleep | done |
| xfce4-session: autostart | shell runs XDG autostart | done |
| xfce4-session: logout/restart/shutdown | start menu power menu via logind | done |
| xfce4-screenshooter | Print / Alt+Print in the compositor: file + clipboard + notification | done |
| region screenshots (Windows Snipping Tool) | | todo |
| screen capture for other tools (`ext-image-copy-capture`) | | todo |
| xfce4-settings: displays | needs `wlr-output-management` | todo |
| xfce4-settings: keyboard, mouse, appearance | compositor/shell TOML, hot reload | todo |
| polkit agent | | todo |
| xdg-desktop-portal backend (file chooser, settings, screenshot) | gtk backend as stop-gap | todo |
| clipboard manager | data-control protocols are exposed | todo (app) |
| Bluetooth | | todo |
| keyboard layout indicator | | todo |

## Next

1. Config hot reload (compositor and shell), so the settings app can apply
   changes live; `wlr-output-management` for display settings and
   `wlr-output-power-management` for screen blanking.
2. Window snapping (Super+arrows, drag to edges) and an Alt+Tab switcher:
   the two things Windows users notice first.
3. System tray (StatusNotifierItem host over zbus).
4. Polkit agent and a Lindos portal backend (file chooser in Avalonia,
   settings for light/dark and accent) to drop the GTK portal.
5. Workspaces (`ext-workspace-v1` for the taskbar).
6. Screen capture protocol for third-party tools.
