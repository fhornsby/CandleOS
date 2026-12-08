//! Xwayland integration.
//!
//! Avalonia uses its X11 backend unless an application opts into
//! `UseWayland()`, so a large share of Candle applications will be X11
//! clients. This module starts Xwayland, runs Smithay's X11 window manager,
//! bridges the clipboard and primary selection in both directions, and
//! exports the output scale so X11 toolkits render at native resolution on
//! HiDPI screens.

use std::{
    os::fd::OwnedFd,
    process::Stdio,
    time::{Duration, Instant},
};

use smithay::{
    desktop::{Window, space::RenderZindex},
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::Client,
    },
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Size},
    wayland::selection::{
        SelectionTarget,
        data_device::{
            clear_data_device_selection, current_data_device_selection_userdata,
            request_data_device_client_selection, set_data_device_selection,
        },
        primary_selection::{
            clear_primary_selection, current_primary_selection_userdata, request_primary_client_selection,
            set_primary_selection,
        },
    },
    xwayland::{
        X11Surface, X11Wm, XWayland, XWaylandEvent, XwmHandler,
        xwm::{Reorder, ResizeEdge as X11ResizeEdge, XwmId, settings::Value as XSettingsValue},
    },
};
use tracing::{debug, error, info, warn};

use crate::{
    handlers::seat::SelectionData,
    shell::{self, focus::KeyboardFocusTarget, grabs, window_state},
    state::{Candle, State},
};

/// Restart Xwayland at most this many times in a short period.
const MAX_RESTARTS: u32 = 5;
const RESTART_WINDOW: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct XwaylandState {
    pub xwm: Option<X11Wm>,
    pub display: Option<u32>,
    pub client: Option<Client>,
    /// Scale applied to the Xwayland client (see [`update_scale`]).
    pub scale: f64,
    /// Whether `scale` was pushed to the running Xwayland (XSETTINGS/Xft.dpi).
    scale_applied: bool,
    restarts: Vec<Instant>,
    /// Command line session command waiting for Xwayland to be ready, so
    /// that it inherits DISPLAY.
    pending_command: Option<Vec<String>>,
    /// Follows `_KDE_NET_WM_BLUR_BEHIND_REGION` on X11 windows.
    blur_watcher: Option<crate::xwayland_blur::BlurWatcher>,
}

impl XwaylandState {
    pub fn raise_window(&mut self, window: &X11Surface) {
        if let Some(xwm) = self.xwm.as_mut()
            && let Err(err) = xwm.raise_window(window)
        {
            warn!("Failed to raise X11 window: {err}");
        }
    }

    pub fn new_selection(&mut self, ty: SelectionTarget, mime_types: Option<Vec<String>>) {
        if let Some(xwm) = self.xwm.as_mut()
            && let Err(err) = xwm.new_selection(ty, mime_types)
        {
            warn!(?ty, "Failed to forward selection to Xwayland: {err}");
        }
    }

    pub fn send_selection(&mut self, ty: SelectionTarget, mime_type: String, fd: OwnedFd) {
        if let Some(xwm) = self.xwm.as_mut()
            && let Err(err) = xwm.send_selection(ty, mime_type, fd)
        {
            warn!(?ty, "Failed to transfer X11 selection: {err}");
        }
    }

    pub fn shutdown(&mut self) {
        self.xwm = None;
        // Dropping the client data closes the connection; Xwayland exits
        // when its Wayland connection goes away.
        self.client = None;
    }
}

/// Spawn Xwayland. The X11 window manager attaches once it is ready.
pub fn start(state: &mut State) {
    let candle = &mut state.candle;
    let spawned = XWayland::spawn(
        &candle.display_handle,
        None,
        std::iter::empty::<(String, String)>(),
        ["-force-xrandr-emulation"],
        true,
        Stdio::null(),
        Stdio::inherit(),
        |_| (),
    );
    let (xwayland, client) = match spawned {
        Ok(ret) => ret,
        Err(err) => {
            error!("Failed to start Xwayland, X11 applications will not work: {err}");
            return;
        }
    };
    candle.xwayland.client = Some(client.clone());

    let res = candle.loop_handle.insert_source(xwayland, move |event, _, state| match event {
        XWaylandEvent::Ready { x11_socket, display_number } => {
            let candle = &mut state.candle;
            let wm = X11Wm::start_wm(
                candle.loop_handle.clone(),
                &candle.display_handle,
                x11_socket,
                client.clone(),
            );
            match wm {
                Ok(mut wm) => {
                    if let Some(image) = candle.cursor.default_image(1) {
                        let _ = wm.set_cursor(
                            &image.pixels_rgba,
                            Size::from((image.width as u16, image.height as u16)),
                            Point::from((image.xhot as u16, image.yhot as u16)),
                        );
                    }
                    candle.xwayland.xwm = Some(wm);
                    candle.xwayland.display = Some(display_number);
                    candle.xwayland.blur_watcher =
                        crate::xwayland_blur::BlurWatcher::start(display_number, &candle.loop_handle);
                    candle.xwayland.scale_applied = false;
                    info!(display = format!(":{display_number}"), "Xwayland ready");
                    update_scale(candle);
                    export_session_environment(candle, true);
                    if let Some(command) = candle.xwayland.pending_command.take() {
                        run_session_command(state, command);
                    }
                }
                Err(err) => error!("Failed to attach the X11 window manager: {err}"),
            }
        }
        XWaylandEvent::Error => {
            warn!("Xwayland exited during startup");
            state.candle.xwayland.client = None;
            if let Some(command) = state.candle.xwayland.pending_command.take() {
                run_session_command(state, command);
            }
        }
    });
    if let Err(err) = res {
        error!("Failed to register Xwayland with the event loop: {err}");
    }
}

/// Make X11 applications render crisply on scaled outputs.
///
/// X11 has no per-window scale, so Xwayland gets a client scale equal to the
/// largest output scale: X11 coordinates become physical pixels on that
/// output, and toolkits are told the matching DPI through XSETTINGS and the
/// `Xft.dpi` resource (Avalonia's X11 backend reads `Xft.dpi`; GTK and Qt
/// read one of the two). This is the "applications scale themselves" policy
/// of other Wayland desktops. Outputs with a smaller scale show X11 windows
/// downscaled, which stays sharp.
pub fn update_scale(candle: &mut Candle) {
    let Some(client) = candle.xwayland.client.clone() else {
        return;
    };
    let scale = candle.space.outputs().map(|o| o.current_scale().fractional_scale()).fold(1.0_f64, f64::max);
    crate::handlers::client_compositor_state(&client).set_client_scale(scale);

    let Some(display) = candle.xwayland.display else {
        return;
    };
    let unchanged = (candle.xwayland.scale - scale).abs() < f64::EPSILON && candle.xwayland.scale_applied;
    if unchanged {
        return;
    }
    candle.xwayland.scale = scale;
    candle.xwayland.scale_applied = true;

    let dpi = (96.0 * scale).round() as i32;
    // GTK only supports integer window scaling; the remainder goes into DPI.
    let gdk_scale = scale.floor().max(1.0);
    if let Some(xwm) = candle.xwayland.xwm.as_mut() {
        let settings = [
            ("Xft/DPI".to_owned(), XSettingsValue::Integer(dpi * 1024)),
            ("Gdk/WindowScalingFactor".to_owned(), XSettingsValue::Integer(gdk_scale as i32)),
            ("Gdk/UnscaledDPI".to_owned(), XSettingsValue::Integer((dpi as f64 / gdk_scale * 1024.0) as i32)),
        ];
        if let Err(err) = xwm.set_xsettings(settings.into_iter()) {
            warn!("Failed to update XSETTINGS: {err}");
        }
    }
    // A blocking X connection from the compositor thread could deadlock
    // while Xwayland waits on a Wayland roundtrip, so do it on a thread.
    let _ = std::thread::Builder::new().name("xft-dpi".into()).spawn(move || set_xft_dpi(display, dpi));
    debug!(scale, dpi, "Updated Xwayland scale");
}

/// Set `Xft.dpi` in the X resource database (RESOURCE_MANAGER on the root
/// window). Avalonia's X11 backend reads its scale factor from here.
fn set_xft_dpi(display: u32, dpi: i32) {
    use x11rb::{
        connection::Connection,
        protocol::xproto::{AtomEnum, PropMode},
        rust_connection::RustConnection,
        wrapper::ConnectionExt as _,
    };
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let (conn, screen) = RustConnection::connect(Some(&format!(":{display}")))?;
        let root = conn.setup().roots[screen].root;
        let resources = format!("Xft.dpi:\t{dpi}\n");
        conn.change_property8(
            PropMode::REPLACE,
            root,
            AtomEnum::RESOURCE_MANAGER,
            AtomEnum::STRING,
            resources.as_bytes(),
        )?;
        conn.sync()?;
        let _ = conn.flush();
        Ok(())
    })();
    if let Err(err) = result {
        warn!("Failed to set Xft.dpi: {err}");
    }
}

/// Make WAYLAND_DISPLAY (and DISPLAY once Xwayland runs) visible to systemd
/// user services and D-Bus activated programs, most importantly
/// xdg-desktop-portal, which Avalonia uses for file dialogs and settings.
pub fn export_session_environment(candle: &mut Candle, with_display: bool) {
    for command in session_environment_commands(candle, with_display) {
        candle.spawn(&command);
    }
}

/// The commands that do the export, to run with `candle.spawn_env`; none
/// when it is skipped.
pub fn session_environment_commands(candle: &mut Candle, with_display: bool) -> Vec<Vec<String>> {
    if candle.xwayland.display.is_none() && with_display {
        return Vec::new();
    }
    if with_display && let Some(display) = candle.xwayland.display {
        candle.spawn_env.vars.insert("DISPLAY".into(), format!(":{display}").into());
    }
    if std::env::var_os("CANDLE_NO_SESSION_ENV").is_some() {
        return Vec::new();
    }
    // Only meaningful for real sessions; nested/headless runs skip this.
    if !candle.export_session_env {
        return Vec::new();
    }
    let mut vars = vec!["WAYLAND_DISPLAY", "XDG_CURRENT_DESKTOP", "XDG_SESSION_TYPE"];
    if with_display {
        vars.push("DISPLAY");
    }
    let mut commands = Vec::new();
    // Only where systemd is the init system (not on FreeBSD, Alpine, ...);
    // this is how sd_booted(3) tells.
    if std::path::Path::new("/run/systemd/system").is_dir() {
        let mut systemctl =
            vec!["systemctl".to_owned(), "--user".to_owned(), "import-environment".to_owned()];
        systemctl.extend(vars.iter().map(|v| v.to_string()));
        commands.push(systemctl);
    }
    let mut dbus = vec!["dbus-update-activation-environment".to_owned()];
    dbus.extend(vars.iter().map(|v| v.to_string()));
    commands.push(dbus);
    commands
}

/// Run the command given on the command line once Xwayland is up (if it
/// is being started), and stop the compositor when the command exits.
pub fn start_session_command(state: &mut State, command: Vec<String>) {
    let candle = &mut state.candle;
    if candle.xwayland.client.is_none() || candle.xwayland.display.is_some() {
        run_session_command(state, command);
        return;
    }
    candle.xwayland.pending_command = Some(command);
    // Never wait forever on a broken Xwayland.
    let _ = candle.loop_handle.insert_source(Timer::from_duration(Duration::from_secs(10)), |_, _, state| {
        if let Some(command) = state.candle.xwayland.pending_command.take() {
            warn!("Xwayland did not become ready; starting the session command without it");
            run_session_command(state, command);
        }
        TimeoutAction::Drop
    });
}

fn run_session_command(state: &mut State, command: Vec<String>) {
    let candle = &mut state.candle;
    let Some((program, args)) = command.split_first() else {
        return;
    };
    let mut env = candle.spawn_env.clone();
    if let Some(display) = candle.xwayland.display {
        env.vars.insert("DISPLAY".into(), format!(":{display}").into());
    }
    let child =
        std::process::Command::new(program).args(args).envs(env.vars.iter()).stdin(Stdio::null()).spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(err) => {
            error!(?command, "Failed to start session command: {err}");
            candle.loop_signal.stop();
            return;
        }
    };
    info!(?command, pid = child.id(), "Started session command");
    let _ = candle.loop_handle.insert_source(
        Timer::from_duration(Duration::from_millis(100)),
        move |_, _, state| match child.try_wait() {
            Ok(Some(status)) => {
                info!(%status, "Session command exited, stopping compositor");
                // Shell convention: 128 + signal number for signal deaths.
                state.candle.session_command_status = status
                    .code()
                    .or_else(|| std::os::unix::process::ExitStatusExt::signal(&status).map(|s| 128 + s));
                state.candle.loop_signal.stop();
                TimeoutAction::Drop
            }
            Ok(None) => TimeoutAction::ToDuration(Duration::from_millis(100)),
            Err(err) => {
                warn!("Failed to wait for session command: {err}");
                state.candle.loop_signal.stop();
                TimeoutAction::Drop
            }
        },
    );
}

fn find_window(candle: &Candle, window: &X11Surface) -> Option<Window> {
    candle
        .space
        .elements()
        .chain(candle.minimized_windows.iter())
        .chain(candle.hidden_windows.iter())
        .find(|w| w.x11_surface() == Some(window))
        .cloned()
}

impl XwmHandler for State {
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        self.candle.xwayland.xwm.as_mut().expect("X11 event without a window manager")
    }

    fn new_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn new_override_redirect_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Err(err) = window.set_mapped(true) {
            warn!("Failed to map X11 window: {err}");
            return;
        }
        let wants_fullscreen = window.is_fullscreen();
        let wants_maximized = window.is_maximized();
        if let Some(watcher) = &self.candle.xwayland.blur_watcher {
            watcher.watch(window.window_id());
        }
        let window = Window::new_x11_window(window);
        window_state(&window);
        shell::map_x11_window(&mut self.candle, window.clone());
        if wants_fullscreen {
            shell::set_fullscreen(&mut self.candle, &window, true, None);
        } else if wants_maximized {
            shell::set_maximized(&mut self.candle, &window, true);
        }
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        // Menus, tooltips and drop-downs: placed by the client, always on
        // top, never focused.
        let location = window.geometry().loc;
        let window = Window::new_x11_window(window);
        window.override_z_index(RenderZindex::Overlay as u8);
        self.candle.space.map_element(window, location, false);
        self.candle.queue_redraw_all();
    }

    fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(elem) = find_window(&self.candle, &window) {
            shell::remove_window(&mut self.candle, &elem);
        }
        if !window.is_override_redirect() {
            let _ = window.set_mapped(false);
        }
    }

    fn destroyed_window(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(elem) = find_window(&self.candle, &window) {
            shell::remove_window(&mut self.candle, &elem);
        }
    }

    fn configure_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _reorder: Option<Reorder>,
    ) {
        let candle = &mut self.candle;
        let mapped = find_window(candle, &window);
        let mut geo = window.last_configure();
        let constrained = mapped.as_ref().is_some_and(|w| {
            let state = window_state(w);
            state.maximized || state.fullscreen_output.is_some()
        });
        if !constrained {
            if let Some(w) = w {
                geo.size.w = w as i32;
            }
            if let Some(h) = h {
                geo.size.h = h as i32;
            }
            // Unmapped windows may position themselves; mapped ones are
            // placed by the window manager.
            if mapped.is_none() {
                if let Some(x) = x {
                    geo.loc.x = x;
                }
                if let Some(y) = y {
                    geo.loc.y = y;
                }
            }
        }
        // Always answer, so the client is not left waiting.
        if let Err(err) = window.configure(geo) {
            warn!("Failed to configure X11 window: {err}");
        }
    }

    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        geometry: Rectangle<i32, Logical>,
        _above: Option<u32>,
    ) {
        // Override-redirect windows move themselves.
        if !window.is_override_redirect() {
            return;
        }
        if let Some(elem) = find_window(&self.candle, &window) {
            self.candle.space.relocate_element(&elem, geometry.loc);
            self.candle.queue_redraw_all();
        }
    }

    fn maximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(elem) = find_window(&self.candle, &window) {
            shell::set_maximized(&mut self.candle, &elem, true);
        }
    }

    fn unmaximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(elem) = find_window(&self.candle, &window) {
            shell::set_maximized(&mut self.candle, &elem, false);
        }
    }

    fn fullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(elem) = find_window(&self.candle, &window) {
            shell::set_fullscreen(&mut self.candle, &elem, true, None);
        }
    }

    fn unfullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(elem) = find_window(&self.candle, &window) {
            shell::set_fullscreen(&mut self.candle, &elem, false, None);
        }
    }

    fn above_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(window) = find_window(&self.candle, &window) {
            shell::set_above(&mut self.candle, &window, true);
        }
    }

    fn unabove_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(window) = find_window(&self.candle, &window) {
            shell::set_above(&mut self.candle, &window, false);
        }
    }

    fn minimize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(elem) = find_window(&self.candle, &window) {
            shell::minimize(&mut self.candle, &elem);
        }
    }

    fn unminimize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(elem) = find_window(&self.candle, &window) {
            shell::activate_window(&mut self.candle, &elem);
        }
    }

    fn resize_request(&mut self, _xwm: XwmId, window: X11Surface, _button: u32, edges: X11ResizeEdge) {
        let Some(elem) = find_window(&self.candle, &window) else {
            return;
        };
        let seat = self.candle.seat.clone();
        grabs::start_resize(self, &seat, &elem, edges.into(), SERIAL_COUNTER.next_serial());
    }

    fn move_request(&mut self, _xwm: XwmId, window: X11Surface, _button: u32) {
        let Some(elem) = find_window(&self.candle, &window) else {
            return;
        };
        let seat = self.candle.seat.clone();
        grabs::start_move(self, &seat, &elem, SERIAL_COUNTER.next_serial());
    }

    fn active_window_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        _timestamp: u32,
        currently_active: Option<X11Surface>,
    ) {
        // Allow an X11 client to move focus between its own windows, but
        // not to steal focus from other applications.
        let focused_is_same_client = currently_active.is_some_and(|active| {
            self.candle.focused_window.as_ref().and_then(|w| w.x11_surface()).is_some_and(|f| *f == active)
                && active.pid() == window.pid()
        });
        if focused_is_same_client && let Some(elem) = find_window(&self.candle, &window) {
            shell::activate_window(&mut self.candle, &elem);
        }
    }

    fn allow_selection_access(&mut self, xwm: XwmId, _selection: SelectionTarget) -> bool {
        // Only the focused X11 client may read or own the clipboard.
        matches!(
            self.candle.keyboard.current_focus(),
            Some(KeyboardFocusTarget::Window(w))
                if w.x11_surface().and_then(|x| x.xwm_id()) == Some(xwm)
        )
    }

    fn send_selection(&mut self, _xwm: XwmId, selection: SelectionTarget, mime_type: String, fd: OwnedFd) {
        let seat = &self.candle.seat;
        let result = match selection {
            SelectionTarget::Clipboard => {
                // A selection the compositor owns (a screenshot) is ours to send.
                let own = current_data_device_selection_userdata(seat).and_then(|d| match &*d {
                    SelectionData::Png(png) => Some(png.clone()),
                    SelectionData::Xwayland => None,
                });
                match own {
                    Some(png) => {
                        crate::screenshot::send(png, fd);
                        Ok(())
                    }
                    None => {
                        request_data_device_client_selection(seat, mime_type, fd).map_err(|e| e.to_string())
                    }
                }
            }
            SelectionTarget::Primary => {
                request_primary_client_selection(seat, mime_type, fd).map_err(|e| e.to_string())
            }
        };
        if let Err(err) = result {
            warn!(?selection, "Failed to read Wayland selection for Xwayland: {err}");
        }
    }

    fn new_selection(&mut self, _xwm: XwmId, selection: SelectionTarget, mime_types: Vec<String>) {
        let dh = &self.candle.display_handle;
        let seat = &self.candle.seat;
        match selection {
            SelectionTarget::Clipboard => {
                set_data_device_selection(dh, seat, mime_types, SelectionData::Xwayland)
            }
            SelectionTarget::Primary => set_primary_selection(dh, seat, mime_types, SelectionData::Xwayland),
        }
    }

    fn cleared_selection(&mut self, _xwm: XwmId, selection: SelectionTarget) {
        let dh = &self.candle.display_handle;
        let seat = &self.candle.seat;
        match selection {
            SelectionTarget::Clipboard => {
                if current_data_device_selection_userdata(seat)
                    .is_some_and(|d| matches!(&*d, SelectionData::Xwayland))
                {
                    clear_data_device_selection(dh, seat);
                }
            }
            SelectionTarget::Primary => {
                if current_primary_selection_userdata(seat)
                    .is_some_and(|d| matches!(&*d, SelectionData::Xwayland))
                {
                    clear_primary_selection(dh, seat);
                }
            }
        }
    }

    fn disconnected(&mut self, _xwm: XwmId) {
        warn!("Xwayland disconnected");
        let candle = &mut self.candle;
        candle.xwayland.xwm = None;
        candle.xwayland.client = None;
        candle.xwayland.display = None;
        candle.spawn_env.vars.remove("DISPLAY");

        // Drop X11 windows that died with the server.
        let dead: Vec<Window> = candle
            .space
            .elements()
            .chain(candle.minimized_windows.iter())
            .chain(candle.hidden_windows.iter())
            .filter(|w| w.is_x11())
            .cloned()
            .collect();
        for window in dead {
            shell::remove_window(candle, &window);
        }

        if !candle.config.xwayland.enable {
            return;
        }
        let now = Instant::now();
        candle.xwayland.restarts.retain(|t| now.duration_since(*t) < RESTART_WINDOW);
        if candle.xwayland.restarts.len() as u32 >= MAX_RESTARTS {
            error!("Xwayland keeps crashing; not restarting it again");
            return;
        }
        candle.xwayland.restarts.push(now);
        let _ =
            candle.loop_handle.insert_source(Timer::from_duration(Duration::from_secs(1)), |_, _, state| {
                info!("Restarting Xwayland");
                start(state);
                TimeoutAction::Drop
            });
    }
}
