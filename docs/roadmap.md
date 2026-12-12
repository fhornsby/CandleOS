# Roadmap: an XFCE-sized desktop

XFCE is a deliberately small, complete desktop: a window manager, a panel,
a desktop, a notifier, power management, a locker, a session manager and
settings. That is the scope Candle aims for; GNOME/KDE-scale features are
out of scope. Apps (files, terminal, editor, viewer) are Avalonia apps and
are tracked separately.

Status: **done**, **partial**, **todo**.

| XFCE component | Candle | Status |
|---|---|---|
| xfwm4: window management | `candle-compositor`: placement, maximize, minimize, fullscreen, transient stacking, always on top | done |
| xfwm4: decorations | server-side title bars with traffic lights, window menu (right-click, long-press, `show_window_menu`) | done |
| xfwm4: compositing effects | blur, shadows | done |
| xfwm4: Alt+Tab switcher with previews | live thumbnails, most recently used first | done |
| xfwm4: edge snapping / tiling (Windows "Snap") | drag to edges and corners, Super+arrows, snap assist, shared divider | done |
| xfwm4: workspaces | virtual desktops, Task View button, `ext-workspace-v1` | done |
| xfce4-panel: tasklist, launcher, clock | `candle-shell` taskbar | done |
| xfce4-panel: start menu / appfinder | start menu with search | done |
| xfce4-panel: status (volume, network, battery, brightness) | quick settings, media keys with an on-screen indicator (no Bluetooth device list yet) | done |
| xfce4-panel: system tray (StatusNotifierItem) | shell, with dbusmenu menus | done |
| xfdesktop: wallpaper | shell, per output | done |
| xfdesktop: desktop icons, desktop menu | `~/Desktop` on the main screen; open, trash, new folder, trusted launchers | done |
| xfce4-notifyd | shell notification daemon, toasts, Do Not Disturb | done |
| xfce4-power-manager: idle lock/suspend | shell, `ext-idle-notify`, logind | done |
| xfce4-power-manager: screen blanking (DPMS) | compositor, after idle minutes from settings | done |
| xfce4-screensaver / light-locker | `candle-shell lock` (`ext-session-lock`, PAM), Super+L, before sleep | done |
| xfce4-session: autostart | shell runs XDG autostart | done |
| xfce4-session: logout/restart/shutdown | start menu power menu via logind | done |
| xfce4-screenshooter | Print / Alt+Print in the compositor: file + clipboard + notification | done |
| region screenshots (Windows Snipping Tool) | | todo |
| screen sharing (video calls, OBS) | ScreenCast portal: picker with live thumbnails, PipeWire streams of a screen or one window (GPU buffers, shared memory as the fallback), "Stop sharing" in the taskbar | done |
| screen capture for other tools (`ext-image-copy-capture`) | screenshots and screen sharing for apps through the portal only | partial |
| xfce4-settings: displays | Candle Settings → Displays: modes, scale, arrangement, Night Shift | done |
| xfce4-settings: keyboard, mouse, appearance | Candle Settings, applied live through `settings.toml` | done |
| polkit agent | shell password dialog | done |
| xdg-desktop-portal backend (file chooser, settings, screenshot) | `candle-portal`: settings, Dossier as Open/Save and "Open with" (each dialog from the app that declares it), screenshots, screen sharing, access prompts | done |
| clipboard manager | data-control protocols are exposed | todo (app) |
| Bluetooth | on/off in quick settings, no device list | partial |
| keyboard layout indicator | layouts switch with Super+Space, no indicator | partial |

## Next

1. GTK 3 apps in dark mode (follow the colour scheme with a dark GTK theme).
2. Bluetooth device list and a keyboard layout indicator in the taskbar.
3. Region screenshots, and `ext-image-copy-capture` for third-party tools
   (screen recorders, colour pickers), and the share picker for screen
   readers.
4. Settings out of gsettings, into `settings.toml`.
