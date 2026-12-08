//! Global compositor state.
//!
//! [`State`] is the type every Wayland protocol is dispatched to. It is split
//! into the [`Backend`] (hardware/rendering) and [`Candle`] (everything else)
//! so that backends can borrow the rest of the compositor mutably while
//! rendering.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Context;
use smithay::{
    backend::renderer::element::{
        RenderElementStates, default_primary_scanout_output_compare, solid::SolidColorBuffer,
    },
    desktop::{
        LayerSurface, PopupManager, Space, Window, WindowSurfaceType, layer_map_for_output,
        utils::{
            OutputPresentationFeedback, surface_presentation_feedback_flags_from_states,
            surface_primary_scanout_output, update_surface_primary_scanout_output,
            with_surfaces_surface_tree,
        },
    },
    input::{
        Seat, SeatState,
        keyboard::{KeyboardHandle, Keycode},
        pointer::PointerHandle,
    },
    output::Output,
    reexports::{
        calloop::{
            Interest, LoopHandle, LoopSignal, Mode, PostAction, RegistrationToken,
            generic::Generic,
            timer::{TimeoutAction, Timer},
        },
        wayland_protocols::ext::session_lock::v1::server::ext_session_lock_v1::ExtSessionLockV1,
        wayland_server::{
            Client, Display, DisplayHandle, Resource,
            backend::{ClientData, ClientId, DisconnectReason, GlobalId},
            protocol::wl_surface::WlSurface,
        },
    },
    utils::{Clock, IsAlive, Logical, Monotonic, Point, Rectangle, SERIAL_COUNTER},
    wayland::seat::WaylandFocus,
    wayland::{
        alpha_modifier::AlphaModifierState,
        commit_timing::{CommitTimerBarrierStateUserData, CommitTimingManagerState},
        compositor::{CompositorClientState, CompositorState},
        content_type::ContentTypeState,
        cursor_shape::CursorShapeManagerState,
        dmabuf::{DmabufFeedback, DmabufGlobal, DmabufState},
        drm_syncobj::DrmSyncobjState,
        fifo::{FifoBarrierCachedState, FifoManagerState},
        fixes::FixesState,
        foreign_toplevel_list::ForeignToplevelListState,
        fractional_scale::FractionalScaleManagerState,
        idle_inhibit::IdleInhibitManagerState,
        idle_notify::IdleNotifierState,
        input_method::InputMethodManagerState,
        keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState,
        output::OutputManagerState,
        pointer_constraints::PointerConstraintsState,
        pointer_gestures::PointerGesturesState,
        pointer_warp::PointerWarpManager,
        presentation::PresentationState,
        relative_pointer::RelativePointerManagerState,
        security_context::{SecurityContext, SecurityContextState},
        selection::{
            data_device::DataDeviceState, ext_data_control::DataControlState as ExtDataControlState,
            primary_selection::PrimarySelectionState,
            wlr_data_control::DataControlState as WlrDataControlState,
        },
        session_lock::{LockSurface, SessionLockManagerState},
        shell::{
            wlr_layer::{KeyboardInteractivity, Layer, WlrLayerShellState},
            xdg::{XdgShellState, dialog::XdgDialogState},
        },
        shm::ShmState,
        single_pixel_buffer::SinglePixelBufferState,
        socket::ListeningSocketSource,
        tablet_manager::TabletManagerState,
        text_input::TextInputManagerState,
        viewporter::ViewporterState,
        virtual_keyboard::VirtualKeyboardManagerState,
        virtual_pointer::VirtualPointerManagerState,
        xdg_activation::XdgActivationState,
        xdg_foreign::XdgForeignState,
        xdg_system_bell::XdgSystemBellState,
        xdg_toplevel_icon::XdgToplevelIconManager,
        xdg_toplevel_tag::XdgToplevelTagManager,
        xwayland_keyboard_grab::XWaylandKeyboardGrabState,
        xwayland_shell::XWaylandShellState,
    },
};
use tracing::{debug, error, info, trace, warn};

use crate::{
    Cli,
    backend::{Backend, RenderResult},
    config::Config,
    cursor::CursorManager,
    protocols::foreign_toplevel::ForeignToplevelManagerState,
    shell::focus::KeyboardFocusTarget,
    utils::{SpawnEnv, is_privileged_client, send_scale_transform_to, spawn},
    xwayland::XwaylandState,
};

/// How long the wallpaper must stay unchanged before the startup cover
/// lifts.
const COVER_SETTLE: Duration = Duration::from_millis(250);

/// The type all Wayland requests are dispatched to.
pub struct State {
    pub backend: Backend,
    pub candle: Candle,
}

/// Per-client data attached to every Wayland connection we accept.
#[derive(Debug, Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
    /// Set for clients that connected through a `wp_security_context_v1`
    /// listener (Flatpak and other sandboxes).
    pub security_context: Option<SecurityContext>,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, client_id: ClientId, reason: DisconnectReason) {
        trace!(?client_id, ?reason, "Client disconnected");
    }
}

/// Where an output is in its render cycle.
///
/// Rendering is driven by vblanks: once a frame has been queued to the
/// display we never render again until it was presented. If a render
/// produced no damage there will be no vblank, so a timer estimates when it
/// would have happened to keep frame callbacks paced at the refresh rate.
#[derive(Debug, Default)]
pub enum RedrawState {
    #[default]
    Idle,
    Queued,
    WaitingForVBlank {
        redraw_needed: bool,
    },
    WaitingForEstimatedVBlank(RegistrationToken),
    WaitingForEstimatedVBlankAndQueued(RegistrationToken),
}

/// Whether an output already shows the lock screen (or the black fallback).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LockRenderState {
    #[default]
    Unlocked,
    Locked,
}

#[derive(Debug)]
pub struct OutputState {
    pub global: GlobalId,
    pub redraw_state: RedrawState,
    pub refresh_interval: Duration,
    pub last_presentation: Option<Duration>,
    pub lock_render_state: LockRenderState,
    pub lock_surface: Option<LockSurface>,
    /// dmabuf feedback for surfaces on this output (render vs scan-out tranches).
    pub dmabuf_feedback: Option<SurfaceDmabufFeedback>,
    /// Cached blur results for surfaces on this output.
    pub blur: crate::blur::BlurCaches,
    /// Opaque backdrop drawn behind the lock surface (or alone, if the lock
    /// client has not provided a surface for this output yet).
    pub lock_backdrop: SolidColorBuffer,
    /// The startup cover (see `animation::Cover`).
    pub cover: SolidColorBuffer,
}

#[derive(Debug, Clone)]
pub struct SurfaceDmabufFeedback {
    pub render: DmabufFeedback,
    pub scanout: DmabufFeedback,
}

/// The session lock state machine (ext-session-lock-v1).
#[derive(Debug, Default)]
pub enum LockState {
    #[default]
    Unlocked,
    /// A client asked to lock; we are blanking outputs before confirming.
    Locking(smithay::wayland::session_lock::SessionLocker),
    /// Locked. Holds the lock object so we can tell a dead lock client apart
    /// from a regular unlock: the session must stay locked if it crashes.
    Locked(ExtSessionLockV1),
}

impl LockState {
    pub fn is_locked(&self) -> bool {
        !matches!(self, LockState::Unlocked)
    }
}

#[derive(Debug)]
pub struct DndIcon {
    pub surface: WlSurface,
    pub offset: Point<i32, Logical>,
}

/// Globals whose behaviour is entirely implemented by Smithay. They are
/// kept so their global IDs stay reachable (e.g. to disable a protocol at
/// runtime) and to document in one place what Candle advertises.
#[allow(dead_code)]
pub struct PassiveGlobals {
    pub xdg_decoration_global: smithay::reexports::wayland_server::backend::GlobalId,
    pub xdg_dialog_state: XdgDialogState,
    pub output_manager_state: OutputManagerState,
    pub idle_inhibit_state: IdleInhibitManagerState,
    pub presentation_state: PresentationState,
    pub fractional_scale_state: FractionalScaleManagerState,
    pub viewporter_state: ViewporterState,
    pub xdg_toplevel_icon_manager: XdgToplevelIconManager,
    pub xdg_toplevel_tag_manager: XdgToplevelTagManager,
    pub xdg_system_bell_state: XdgSystemBellState,
    pub fifo_manager_state: FifoManagerState,
    pub commit_timing_manager_state: CommitTimingManagerState,
    pub content_type_state: ContentTypeState,
    pub cursor_shape_state: CursorShapeManagerState,
    pub single_pixel_buffer_state: SinglePixelBufferState,
    pub text_input_state: TextInputManagerState,
    pub input_method_state: InputMethodManagerState,
    pub virtual_keyboard_state: VirtualKeyboardManagerState,
    pub virtual_pointer_state: VirtualPointerManagerState,
    pub pointer_constraints_state: PointerConstraintsState,
    pub relative_pointer_state: RelativePointerManagerState,
    pub pointer_gestures_state: PointerGesturesState,
    pub pointer_warp_state: PointerWarpManager,
    pub tablet_manager_state: TabletManagerState,
    pub security_context_state: SecurityContextState,
    pub xwayland_keyboard_grab_state: XWaylandKeyboardGrabState,
    pub fixes_state: FixesState,
    pub alpha_modifier_state: AlphaModifierState,
}

pub struct Candle {
    pub config: Config,
    /// `[input]` as `compositor.toml` has it; `config.input` adds the
    /// desktop settings on top.
    pub input_from_file: crate::config::InputConfig,
    /// `[[output]]` as `compositor.toml` has it; `config.outputs` adds
    /// displays.toml (the settings app) on top.
    pub outputs_from_file: Vec<crate::config::OutputConfig>,
    /// The displays changed: rewrite the status file for settings apps.
    pub outputs_status_dirty: bool,
    pub display_handle: DisplayHandle,
    pub loop_handle: LoopHandle<'static, State>,
    pub loop_signal: LoopSignal,
    pub clock: Clock<Monotonic>,
    pub socket_name: String,
    pub spawn_env: SpawnEnv,
    pub start_time: Instant,

    // Window management.
    pub space: Space<Window>,
    pub popups: PopupManager,
    /// Toplevels that exist but have not committed a buffer yet (or have
    /// been unmapped by the client). Mapped on their first buffer commit.
    pub unmapped_windows: Vec<Window>,
    /// Minimized windows; not part of the space while minimized.
    pub minimized_windows: Vec<Window>,
    /// Windows on desktops other than the active one.
    pub hidden_windows: Vec<Window>,
    pub workspaces: crate::shell::workspaces::Workspaces,
    pub workspace_manager_state: crate::protocols::workspace::WorkspaceManagerState,
    pub output_state: HashMap<Output, OutputState>,

    // Protocol state.
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub xdg_activation_state: XdgActivationState,
    pub xdg_foreign_state: XdgForeignState,
    pub layer_shell_state: WlrLayerShellState,
    pub shm_state: ShmState,
    pub dmabuf_state: DmabufState,
    pub dmabuf_global: Option<DmabufGlobal>,
    pub syncobj_state: Option<DrmSyncobjState>,
    pub seat_state: SeatState<State>,
    pub data_device_state: DataDeviceState,
    pub primary_selection_state: PrimarySelectionState,
    pub wlr_data_control_state: WlrDataControlState,
    pub ext_data_control_state: ExtDataControlState,
    pub keyboard_shortcuts_inhibit_state: KeyboardShortcutsInhibitState,
    pub session_lock_state: SessionLockManagerState,
    pub idle_notifier_state: IdleNotifierState<State>,
    pub foreign_toplevel_list_state: ForeignToplevelListState,
    pub foreign_toplevel_manager_state: ForeignToplevelManagerState,
    pub blur_protocol_state: crate::protocols::blur::BlurProtocolState,
    pub xwayland_shell_state: XWaylandShellState,

    #[allow(dead_code)]
    pub globals: PassiveGlobals,

    // Input.
    pub seat: Seat<State>,
    pub keyboard: KeyboardHandle<State>,
    pub pointer: PointerHandle<State>,
    pub cursor: CursorManager,
    pub dnd_icon: Option<DndIcon>,
    /// Key presses consumed by compositor bindings; their releases are
    /// swallowed too so clients never see an unbalanced release.
    pub suppressed_keys: HashSet<Keycode>,
    /// Super key pressed on its own, waiting to see whether it is a tap.
    pub super_tap: Option<Keycode>,
    /// A held volume or brightness key and the timer repeating its action.
    pub binding_repeat: Option<(Keycode, smithay::reexports::calloop::RegistrationToken)>,
    /// The open window menu, if any.
    pub window_menu: Option<crate::shell::window_menu::WindowMenu>,
    /// Layer surface with on-demand keyboard interactivity the user clicked.
    pub layer_focus: Option<LayerSurface>,
    /// The window that should have keyboard focus when nothing more
    /// important (lock screen, exclusive layer surface) claims it.
    pub focused_window: Option<Window>,
    /// Last location of the pointer inside a surface with an active pointer
    /// constraint, as hinted by the client.
    pub pointer_hint: Option<(WlSurface, Point<f64, Logical>)>,
    pub last_pointer_motion: Instant,
    /// A virtual keyboard installed its own keymap on the seat.
    pub keymap_overridden: bool,

    // Session lock.
    pub lock_state: LockState,

    // Idle inhibition: surfaces with an active inhibitor.
    pub idle_inhibitors: HashSet<WlSurface>,

    pub xwayland: XwaylandState,
    /// Export the session environment to systemd/D-Bus (real sessions only).
    pub export_session_env: bool,
    /// Exit status of the command passed on the command line, if it exited.
    pub session_command_status: Option<i32>,
    /// Clients whose blocked commits can be applied (barriers released).
    pub pending_unblock: Vec<Client>,
    /// The "translucency" desktop setting; blur only runs while it is on.
    pub translucency: bool,
    /// Processes that asked (over D-Bus) for blur behind their windows:
    /// Avalonia apps, whose Wayland backend has no blur protocol.
    pub blur_pids: std::collections::HashSet<u32>,
    /// Screen readers watching or grabbing keys (see `a11y.rs`).
    pub a11y_keyboard: crate::a11y::KeyboardMonitor,
    /// Whether blur is on, for those processes to follow.
    pub blur_watch: tokio::sync::watch::Sender<bool>,
    /// Screen sharing streams.
    pub screencasts: crate::screencast::ScreenCasts,
    /// The screen sharing streams running, by id, for the D-Bus service
    /// (the taskbar shows whether there are any; the portal hears when
    /// one ends).
    pub sharing_watch: tokio::sync::watch::Sender<Vec<u64>>,
    /// The share picker while it is open.
    pub share_picker: Option<crate::shell::share_picker::SharePicker>,
    /// Goes up with every redraw request: something on screen changed.
    pub damage_serial: u64,
    /// Dark title bars and menus, following the desktop colour scheme.
    pub dark: bool,
    /// Last keyboard, pointer or touch input, for turning screens off.
    pub last_activity: std::time::Instant,
    /// Idle time before the screens go off; `None` for never.
    pub screen_off_after: Option<std::time::Duration>,
    pub screens_off: bool,
    /// Where a dragged window would snap, shown while dragging.
    pub snap_preview: Option<crate::shell::snap::Preview>,
    /// Where the divider between snapped halves is on each screen (by
    /// name), as a fraction of its width; the middle when not there.
    pub snap_splits: HashMap<String, f64>,
    /// The windows offered for the other half after snapping one.
    pub snap_assist: Option<crate::shell::snap_assist::SnapAssist>,
    /// The Alt+Tab switcher while it is open.
    pub switcher: Option<crate::shell::switcher::Switcher>,
    /// Windows and popups opening, desktops switching.
    pub animations: crate::animation::Animations,
    /// Running the login screen (`--greeter`).
    pub greeter: bool,
    /// The welcome screen, while the session starts under it.
    pub welcome: Option<crate::shell::welcome::Welcome>,
    /// The login screen let someone in: black until it exits.
    pub logged_in: bool,
    /// Wallpaper surfaces under the startup cover: their last commit and
    /// when it came, to lift the cover once they stop changing.
    pub cover_settle: HashMap<
        smithay::reexports::wayland_server::backend::ObjectId,
        (smithay::backend::renderer::utils::CommitCounter, Instant),
    >,
    pub night_shift: crate::night_shift::NightShift,
    /// The temperature last set, and whether the gamma is not neutral.
    pub night_shift_applied: u32,
    pub night_shift_was_on: bool,
    /// A visible surface keeps the screen awake (idle inhibitor).
    pub idle_inhibited: bool,
    /// Hands finished screenshots back for the clipboard.
    pub screenshot_clipboard: smithay::reexports::calloop::channel::Sender<Arc<Vec<u8>>>,
}

impl Candle {
    pub fn new(
        mut config: Config,
        cli: &Cli,
        loop_handle: LoopHandle<'static, State>,
        loop_signal: LoopSignal,
        display: Display<State>,
        backend: &Backend,
    ) -> anyhow::Result<Self> {
        let dh = display.handle();
        // Start under a cover (see `animation::Cover`) on a real screen.
        let covered =
            matches!(backend, Backend::Udev(_)) || std::env::var_os("CANDLE_STARTUP_COVER").is_some();
        let screenshot_clipboard = crate::screenshot::clipboard_channel(&loop_handle)?;
        crate::desktop_settings::watch(&loop_handle);
        crate::screen_power::watch(&loop_handle);
        crate::night_shift::watch(&loop_handle);
        let desktop_settings = crate::desktop_settings::DesktopSettings::load();
        let input_from_file = config.input.clone();
        config.input = desktop_settings.input(&input_from_file);
        let outputs_from_file = config.outputs.clone();
        config.outputs = crate::displays::merged(&outputs_from_file, crate::displays::load());
        crate::displays::watch(&loop_handle);
        let clock = Clock::<Monotonic>::new();

        // Listen on the Wayland socket.
        let source = match &cli.socket {
            Some(name) => ListeningSocketSource::with_name(name),
            None => ListeningSocketSource::new_auto(),
        }
        .context("failed to bind the Wayland socket")?;
        let socket_name = source.socket_name().to_string_lossy().into_owned();
        loop_handle
            .insert_source(source, |stream, _, state| {
                if let Err(err) =
                    state.candle.display_handle.insert_client(stream, Arc::new(ClientState::default()))
                {
                    warn!("Failed to accept a Wayland client: {err}");
                }
            })
            .map_err(|err| anyhow::anyhow!("failed to register the Wayland socket: {err}"))?;
        info!(socket = socket_name, "Listening for Wayland clients");

        loop_handle
            .insert_source(Generic::new(display, Interest::READ, Mode::Level), |_, display, state| {
                // SAFETY: the display is never dropped while the source is alive.
                unsafe {
                    display.get_mut().dispatch_clients(state).unwrap();
                }
                Ok(PostAction::Continue)
            })
            .map_err(|err| anyhow::anyhow!("failed to register the Wayland display: {err}"))?;

        // Core protocols. wl_compositor v6 is required for
        // preferred_buffer_scale/transform, which Avalonia binds (4..=6).
        let compositor_state = CompositorState::new_v6::<State>(&dh);
        let xdg_shell_state = XdgShellState::new_with_capabilities::<State>(
            &dh,
            [
                smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::WmCapabilities::Fullscreen,
                smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::WmCapabilities::Maximize,
                smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::WmCapabilities::Minimize,
            ],
        );
        let xdg_decoration_global = crate::handlers::decoration::create_global(&dh);
        let xdg_dialog_state = XdgDialogState::new::<State>(&dh);
        let xdg_activation_state = XdgActivationState::new::<State>(&dh);
        let xdg_foreign_state = XdgForeignState::new::<State>(&dh);
        let layer_shell_state = WlrLayerShellState::new_with_filter::<State, _>(&dh, is_privileged_client);
        let shm_state = ShmState::new::<State>(&dh, Vec::new());
        let output_manager_state = OutputManagerState::new_with_xdg_output::<State>(&dh);
        let mut seat_state = SeatState::new();
        let data_device_state = DataDeviceState::new::<State>(&dh);
        let primary_selection_state = PrimarySelectionState::new::<State>(&dh);
        let wlr_data_control_state =
            WlrDataControlState::new::<State, _>(&dh, Some(&primary_selection_state), is_privileged_client);
        let ext_data_control_state =
            ExtDataControlState::new::<State, _>(&dh, Some(&primary_selection_state), is_privileged_client);
        let keyboard_shortcuts_inhibit_state = KeyboardShortcutsInhibitState::new::<State>(&dh);
        let session_lock_state = SessionLockManagerState::new::<State, _>(&dh, is_privileged_client);
        let idle_notifier_state = IdleNotifierState::new(&dh, loop_handle.clone());
        let idle_inhibit_state = IdleInhibitManagerState::new::<State>(&dh);
        let presentation_state = PresentationState::new::<State>(&dh, clock.id() as u32);
        let fractional_scale_state = FractionalScaleManagerState::new::<State>(&dh);
        let viewporter_state = ViewporterState::new::<State>(&dh);
        let foreign_toplevel_list_state =
            ForeignToplevelListState::new_with_filter::<State>(&dh, is_privileged_client);
        let blur_protocol_state = crate::protocols::blur::BlurProtocolState::new::<State>(&dh);
        let foreign_toplevel_manager_state =
            ForeignToplevelManagerState::new::<State, _>(&dh, is_privileged_client);
        let workspace_manager_state =
            crate::protocols::workspace::WorkspaceManagerState::new::<State, _>(&dh, is_privileged_client);
        let xwayland_shell_state = XWaylandShellState::new::<State>(&dh);
        let xdg_toplevel_icon_manager = XdgToplevelIconManager::new::<State>(&dh);
        let xdg_toplevel_tag_manager = XdgToplevelTagManager::new::<State>(&dh);
        let xdg_system_bell_state = XdgSystemBellState::new::<State>(&dh);
        let fifo_manager_state = FifoManagerState::new::<State>(&dh);
        let commit_timing_manager_state = CommitTimingManagerState::new::<State>(&dh);
        let content_type_state = ContentTypeState::new::<State>(&dh);
        let cursor_shape_state = CursorShapeManagerState::new::<State>(&dh);
        let single_pixel_buffer_state = SinglePixelBufferState::new::<State>(&dh);
        let text_input_state = TextInputManagerState::new::<State>(&dh);
        let input_method_state = InputMethodManagerState::new::<State, _>(&dh, is_privileged_client);
        let virtual_keyboard_state = VirtualKeyboardManagerState::new::<State, _>(&dh, is_privileged_client);
        let virtual_pointer_state = VirtualPointerManagerState::new::<State, _>(&dh, is_privileged_client);
        let pointer_constraints_state = PointerConstraintsState::new::<State>(&dh);
        let relative_pointer_state = RelativePointerManagerState::new::<State>(&dh);
        let pointer_gestures_state = PointerGesturesState::new::<State>(&dh);
        let pointer_warp_state = PointerWarpManager::new::<State>(&dh);
        let tablet_manager_state = TabletManagerState::new::<State>(&dh);
        // Nested security contexts are not allowed: a sandboxed client must
        // not be able to mint new, possibly less restricted, sandboxes.
        let security_context_state = SecurityContextState::new::<State, _>(&dh, |client| {
            client.get_data::<ClientState>().is_none_or(|data| data.security_context.is_none())
        });
        let xwayland_keyboard_grab_state = XWaylandKeyboardGrabState::new::<State>(&dh);
        let fixes_state = FixesState::new::<State>(&dh);
        let alpha_modifier_state = AlphaModifierState::new::<State>(&dh);

        // Seat.
        let seat_name = backend.seat_name();
        let mut seat = seat_state.new_wl_seat(&dh, seat_name);
        let kb = &config.input.keyboard;
        let keyboard = match seat.add_keyboard(kb.xkb_config(), kb.repeat_delay, kb.repeat_rate) {
            Ok(keyboard) => keyboard,
            Err(err) => {
                error!("Invalid keyboard configuration ({err}); falling back to the default keymap");
                seat.add_keyboard(Default::default(), kb.repeat_delay, kb.repeat_rate)
                    .context("failed to create a keyboard with the default keymap")?
            }
        };
        let pointer = seat.add_pointer();

        let cursor = CursorManager::new(&config.cursor_theme(), config.cursor_size());

        let mut spawn_env = SpawnEnv::default();
        spawn_env.vars.insert("WAYLAND_DISPLAY".into(), socket_name.clone().into());
        spawn_env.vars.insert("XDG_SESSION_TYPE".into(), "wayland".into());
        spawn_env.vars.insert("XDG_CURRENT_DESKTOP".into(), "Candle".into());
        spawn_env.vars.insert("XDG_SESSION_DESKTOP".into(), "Candle".into());
        for (key, value) in &config.environment {
            spawn_env.vars.insert(key.clone(), value.into());
        }
        // Children must not inherit our DISPLAY when running nested: it
        // points at the host X server, not our Xwayland.
        spawn_env.vars.remove("DISPLAY");

        let blur_on = config.blur.enable && desktop_settings.translucency;
        Ok(Self {
            config,
            display_handle: dh,
            loop_handle,
            loop_signal,
            clock,
            socket_name,
            spawn_env,
            start_time: Instant::now(),

            space: Space::default(),
            popups: PopupManager::default(),
            unmapped_windows: Vec::new(),
            minimized_windows: Vec::new(),
            hidden_windows: Vec::new(),
            workspaces: Default::default(),
            workspace_manager_state,
            output_state: HashMap::new(),

            compositor_state,
            xdg_shell_state,
            xdg_activation_state,
            xdg_foreign_state,
            layer_shell_state,
            shm_state,
            dmabuf_state: DmabufState::new(),
            dmabuf_global: None,
            syncobj_state: None,
            seat_state,
            data_device_state,
            primary_selection_state,
            wlr_data_control_state,
            ext_data_control_state,
            keyboard_shortcuts_inhibit_state,
            session_lock_state,
            idle_notifier_state,
            foreign_toplevel_list_state,
            foreign_toplevel_manager_state,
            blur_protocol_state,
            xwayland_shell_state,

            globals: PassiveGlobals {
                xdg_decoration_global,
                xdg_dialog_state,
                output_manager_state,
                idle_inhibit_state,
                presentation_state,
                fractional_scale_state,
                viewporter_state,
                xdg_toplevel_icon_manager,
                xdg_toplevel_tag_manager,
                xdg_system_bell_state,
                fifo_manager_state,
                commit_timing_manager_state,
                content_type_state,
                cursor_shape_state,
                single_pixel_buffer_state,
                text_input_state,
                input_method_state,
                virtual_keyboard_state,
                virtual_pointer_state,
                pointer_constraints_state,
                relative_pointer_state,
                pointer_gestures_state,
                pointer_warp_state,
                tablet_manager_state,
                security_context_state,
                xwayland_keyboard_grab_state,
                fixes_state,
                alpha_modifier_state,
            },

            seat,
            keyboard,
            pointer,
            cursor,
            dnd_icon: None,
            suppressed_keys: HashSet::new(),
            super_tap: None,
            binding_repeat: None,
            window_menu: None,
            layer_focus: None,
            focused_window: None,
            pointer_hint: None,
            last_pointer_motion: Instant::now(),
            keymap_overridden: false,

            lock_state: LockState::Unlocked,
            idle_inhibitors: HashSet::new(),

            xwayland: XwaylandState::default(),
            export_session_env: !cli.no_session_env && !cli.greeter && matches!(backend, Backend::Udev(_)),
            session_command_status: None,
            pending_unblock: Vec::new(),
            screenshot_clipboard,
            translucency: desktop_settings.translucency,
            blur_pids: Default::default(),
            a11y_keyboard: Default::default(),
            blur_watch: tokio::sync::watch::channel(blur_on).0,
            screencasts: Default::default(),
            sharing_watch: tokio::sync::watch::channel(Vec::new()).0,
            share_picker: None,
            damage_serial: 0,
            input_from_file,
            outputs_from_file,
            outputs_status_dirty: true,
            dark: false,
            last_activity: std::time::Instant::now(),
            screen_off_after: desktop_settings.screen_off_after,
            screens_off: false,
            snap_preview: None,
            snap_splits: HashMap::new(),
            snap_assist: None,
            switcher: None,
            animations: {
                let mut animations = crate::animation::Animations::default();
                // On a real screen, start on the welcome screen (the login
                // screen: black) until the desktop is drawn.
                animations.cover = covered.then(|| {
                    if cli.greeter {
                        crate::animation::Cover::new()
                    } else {
                        crate::animation::Cover::welcome()
                    }
                });
                animations
            },
            // Made now, so its first frame has the wallpaper.
            welcome: covered.then(crate::shell::welcome::Welcome::new),
            greeter: cli.greeter,
            logged_in: false,
            cover_settle: HashMap::new(),
            night_shift: desktop_settings.night_shift.clone(),
            night_shift_applied: crate::night_shift::NEUTRAL,
            night_shift_was_on: false,
            idle_inhibited: false,
        })
    }

    // ---------------------------------------------------------------------
    // Outputs
    // ---------------------------------------------------------------------

    /// Register a new output: create its `wl_output` global, position it in
    /// the global space and schedule a first frame.
    pub fn add_output(&mut self, output: Output, refresh_interval: Duration) {
        let config = self.config.output(&output.name()).cloned();
        let position = config
            .as_ref()
            .and_then(|c| c.position)
            .map(|p| Point::from((p.x, p.y)))
            .unwrap_or_else(|| self.next_free_output_position());
        output.change_current_state(None, None, None, Some(position));
        let global = output.create_global::<State>(&self.display_handle);
        self.space.map_output(&output, position);
        info!(
            name = output.name(),
            ?position,
            scale = output.current_scale().fractional_scale(),
            "Output added"
        );
        self.output_state.insert(
            output.clone(),
            OutputState {
                global,
                redraw_state: RedrawState::Queued,
                refresh_interval,
                last_presentation: None,
                lock_render_state: LockRenderState::Unlocked,
                lock_surface: None,
                dmabuf_feedback: None,
                blur: Default::default(),
                lock_backdrop: SolidColorBuffer::default(),
                cover: SolidColorBuffer::default(),
            },
        );
        self.on_outputs_changed();
    }

    pub fn remove_output(&mut self, output: &Output) {
        info!(name = output.name(), "Output removed");
        if let Some(state) = self.output_state.remove(output) {
            match state.redraw_state {
                RedrawState::WaitingForEstimatedVBlank(token)
                | RedrawState::WaitingForEstimatedVBlankAndQueued(token) => self.loop_handle.remove(token),
                _ => {}
            }
            // Removing the global outright would race with clients still
            // binding it; disable first and destroy after a grace period.
            self.display_handle.disable_global::<State>(state.global.clone());
            let dh = self.display_handle.clone();
            let global = state.global;
            let _ = self.loop_handle.insert_source(
                Timer::from_duration(Duration::from_secs(10)),
                move |_, _, _| {
                    dh.remove_global::<State>(global.clone());
                    TimeoutAction::Drop
                },
            );
        }
        // Close layer surfaces bound to the output: the protocol requires
        // clients to recreate them on another output.
        // Forget them too: a display that comes back (a new mode) can be the
        // same Output, and must not show the old surfaces again.
        let layers: Vec<_> = layer_map_for_output(output).layers().cloned().collect();
        for layer in layers {
            layer.layer_surface().send_close();
            layer_map_for_output(output).unmap_layer(&layer);
        }
        self.space.unmap_output(output);
        output.leave_all();
        self.on_outputs_changed();
    }

    fn next_free_output_position(&self) -> Point<i32, Logical> {
        let x = self
            .space
            .outputs()
            .filter_map(|o| self.space.output_geometry(o))
            .map(|geo| geo.loc.x + geo.size.w)
            .max()
            .unwrap_or(0);
        Point::from((x, 0))
    }

    /// Called whenever an output was added, removed or changed mode, scale
    /// or transform.
    pub fn on_outputs_changed(&mut self) {
        self.outputs_status_dirty = true;
        // Re-map outputs at their (possibly new) logical size.
        let outputs: Vec<_> = self.space.outputs().cloned().collect();
        for output in &outputs {
            if let Some(loc) = self.space.output_geometry(output).map(|g| g.loc) {
                self.space.map_output(output, loc);
            }
            layer_map_for_output(output).arrange();
            self.configure_lock_surface(output);
        }
        crate::shell::fixup_window_positions(self);
        crate::xwayland::update_scale(self);
        crate::protocols::workspace::refresh(self);
        self.queue_redraw_all();
    }

    /// The output containing the pointer, or the first output.
    pub fn active_output(&self) -> Option<Output> {
        let pos = self.pointer.current_location();
        self.space.output_under(pos).next().or_else(|| self.space.outputs().next()).cloned()
    }

    /// Area of an output not covered by exclusive zones of layer surfaces,
    /// in global coordinates.
    pub fn usable_area(&self, output: &Output) -> Rectangle<i32, Logical> {
        let Some(geo) = self.space.output_geometry(output) else {
            return Rectangle::default();
        };
        let map = layer_map_for_output(output);
        let zone = map.non_exclusive_zone();
        Rectangle::new(geo.loc + zone.loc, zone.size)
    }

    // ---------------------------------------------------------------------
    // Redraw scheduling
    // ---------------------------------------------------------------------

    pub fn queue_redraw(&mut self, output: &Output) {
        self.damage_serial = self.damage_serial.wrapping_add(1);
        let Some(state) = self.output_state.get_mut(output) else {
            return;
        };
        state.redraw_state = match std::mem::take(&mut state.redraw_state) {
            RedrawState::Idle => RedrawState::Queued,
            RedrawState::WaitingForEstimatedVBlank(token) => {
                RedrawState::WaitingForEstimatedVBlankAndQueued(token)
            }
            RedrawState::WaitingForVBlank { .. } => RedrawState::WaitingForVBlank { redraw_needed: true },
            other => other,
        };
    }

    /// The screen sharing streams changed: tell the taskbar, and redraw
    /// (shared windows are outlined).
    pub fn screencasts_changed(&mut self) {
        let ids = self.screencasts.ids();
        self.sharing_watch.send_if_modified(|running| std::mem::replace(running, ids.clone()) != ids);
        self.queue_redraw_all();
    }

    /// Lift the startup cover once the desktop is drawn: the lock screen on
    /// every screen (the login screen, or a session that starts locked), or
    /// the shell's wallpaper on every screen and its taskbar; once a window
    /// opens (a session without the shell); or after a while regardless.
    pub fn check_cover(&mut self) {
        let Some(cover) = self.animations.cover else {
            return;
        };
        // The login screen stays black once someone logged in, until it
        // exits and their session starts.
        if cover.is_lifted() || self.logged_in {
            return;
        }
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        let drawn = |surface: &WlSurface| crate::shell::has_buffer(surface);
        let has_layer = |output: &Output, namespace: &str| {
            layer_map_for_output(output).layers().any(|l| l.namespace() == namespace && drawn(l.wl_surface()))
        };
        // A wallpaper is drawn once it stops changing: the shell's first
        // frame can come before the picture is in it.
        let now = Instant::now();
        let settled = &mut self.cover_settle;
        let wallpaper_settled = |output: &Output,
                                 settled: &mut HashMap<
            smithay::reexports::wayland_server::backend::ObjectId,
            (smithay::backend::renderer::utils::CommitCounter, Instant),
        >| {
            layer_map_for_output(output).layers().any(|l| {
                if l.namespace() != "candle-wallpaper" || !drawn(l.wl_surface()) {
                    return false;
                }
                let Some(commit) =
                    smithay::backend::renderer::utils::with_renderer_surface_state(l.wl_surface(), |s| {
                        s.current_commit()
                    })
                else {
                    return false;
                };
                let entry = settled.entry(l.wl_surface().id()).or_insert((commit, now));
                if entry.0 != commit {
                    *entry = (commit, now);
                }
                now.duration_since(entry.1) >= COVER_SETTLE
            })
        };
        let lock_ready = self.lock_state.is_locked()
            && !outputs.is_empty()
            && outputs.iter().all(|o| {
                self.output_state
                    .get(o)
                    .and_then(|s| s.lock_surface.as_ref())
                    .is_some_and(|l| drawn(l.wl_surface()))
            });
        let desktop_ready = !outputs.is_empty()
            && outputs.iter().all(|o| wallpaper_settled(o, settled))
            && outputs.iter().any(|o| has_layer(o, "candle-shell"));
        let window = self.space.elements().next().is_some();
        if lock_ready || desktop_ready || window || cover.since.elapsed() >= crate::animation::COVER_TIMEOUT {
            debug!(lock_ready, desktop_ready, window, "Lifting the startup cover");
            self.cover_settle.clear();
            self.animations.lift_cover();
            self.queue_redraw_all();
        }
    }

    /// Whether to blur behind surfaces right now.
    pub fn blur_enabled(&self) -> bool {
        self.config.blur.enable && self.translucency
    }

    pub fn queue_redraw_all(&mut self) {
        let outputs: Vec<_> = self.output_state.keys().cloned().collect();
        for output in outputs {
            self.queue_redraw(&output);
        }
    }

    /// Queue a redraw on every output showing (part of) this surface tree.
    pub fn queue_redraw_for_surface(&mut self, surface: &WlSurface) {
        let root = crate::shell::root_surface(surface);
        if let Some(window) = self.window_for_surface(&root) {
            for output in self.space.outputs_for_element(&window) {
                self.queue_redraw(&output);
            }
            return;
        }
        let layer_output = self
            .space
            .outputs()
            .find(|o| layer_map_for_output(o).layer_for_surface(&root, WindowSurfaceType::ALL).is_some());
        if let Some(output) = layer_output.cloned() {
            self.queue_redraw(&output);
            return;
        }
        // Cursor, drag icon, lock surface, popups of unknown parents: cheap
        // enough to just repaint everything (damage tracking keeps it cheap).
        self.queue_redraw_all();
    }

    /// The backend presented a frame (or the estimated vblank timer fired
    /// when nothing was submitted).
    pub fn on_vblank(&mut self, output: &Output, presentation_time: Duration) {
        let Some(state) = self.output_state.get_mut(output) else {
            return;
        };
        state.last_presentation = Some(presentation_time);
        let redraw_needed = match std::mem::take(&mut state.redraw_state) {
            RedrawState::WaitingForVBlank { redraw_needed } => redraw_needed,
            other => {
                warn!(output = output.name(), state = ?other, "Unexpected vblank");
                false
            }
        };
        state.redraw_state = if redraw_needed || self.cursor.is_animated() || self.animations.is_active() {
            RedrawState::Queued
        } else {
            RedrawState::Idle
        };
        if !redraw_needed {
            // Nothing to draw, but clients throttled on this output still
            // deserve their frame callbacks.
            self.send_frame_callbacks(output);
        }
    }

    fn on_estimated_vblank_timer(&mut self, output: &Output) {
        let Some(state) = self.output_state.get_mut(output) else {
            return;
        };
        state.redraw_state = match std::mem::take(&mut state.redraw_state) {
            RedrawState::WaitingForEstimatedVBlank(_) if self.animations.is_active() => RedrawState::Queued,
            RedrawState::WaitingForEstimatedVBlank(_) => RedrawState::Idle,
            RedrawState::WaitingForEstimatedVBlankAndQueued(_) => RedrawState::Queued,
            other => other,
        };
        if matches!(state.redraw_state, RedrawState::Idle) {
            self.send_frame_callbacks(output);
        }
    }

    fn arm_estimated_vblank_timer(&mut self, output: &Output) {
        let Some(state) = self.output_state.get_mut(output) else {
            return;
        };
        if matches!(
            state.redraw_state,
            RedrawState::WaitingForEstimatedVBlank(_) | RedrawState::WaitingForEstimatedVBlankAndQueued(_)
        ) {
            return;
        }
        let now: Duration = self.clock.now().into();
        let interval = state.refresh_interval.max(Duration::from_millis(1));
        let delay = match state.last_presentation {
            Some(last) if last <= now => {
                let since = now - last;
                let periods = since.as_nanos() / interval.as_nanos() + 1;
                (last + interval * periods as u32).saturating_sub(now)
            }
            _ => interval,
        };
        let output_clone = output.clone();
        let token = self
            .loop_handle
            .insert_source(Timer::from_duration(delay), move |_, _, state| {
                state.candle.on_estimated_vblank_timer(&output_clone);
                TimeoutAction::Drop
            })
            .expect("failed to insert the estimated vblank timer");
        state.redraw_state = RedrawState::WaitingForEstimatedVBlank(token);
    }

    /// Record the result of a render on an output.
    pub fn after_render(&mut self, output: &Output, result: RenderResult) {
        match result {
            RenderResult::Submitted => {
                if let Some(state) = self.output_state.get_mut(output) {
                    state.redraw_state = RedrawState::WaitingForVBlank { redraw_needed: false };
                }
                self.mark_lock_rendered(output);
            }
            RenderResult::NoDamage => {
                self.mark_lock_rendered(output);
                self.arm_estimated_vblank_timer(output);
            }
            RenderResult::Skipped => {
                // The backend could not render (session paused, output off).
                // Go idle; the next queue_redraw will try again.
                if let Some(state) = self.output_state.get_mut(output) {
                    state.redraw_state = RedrawState::Idle;
                }
                // Screens switched off show nothing, so locking need not
                // wait for them; they wake to the lock screen.
                if self.screens_off {
                    self.mark_lock_rendered(output);
                }
            }
        }
        if result != RenderResult::Skipped {
            self.send_frame_callbacks(output);
        }
    }

    /// Outputs with a queued redraw that are ready to render now.
    pub fn outputs_to_redraw(&mut self) -> Vec<Output> {
        let mut outputs = Vec::new();
        for (output, state) in self.output_state.iter_mut() {
            match state.redraw_state {
                RedrawState::Queued => outputs.push(output.clone()),
                RedrawState::WaitingForEstimatedVBlankAndQueued(token) => {
                    self.loop_handle.remove(token);
                    state.redraw_state = RedrawState::Queued;
                    outputs.push(output.clone());
                }
                _ => {}
            }
        }
        outputs
    }

    // ---------------------------------------------------------------------
    // Per-frame client bookkeeping
    // ---------------------------------------------------------------------

    /// Release commit-timing barriers that target this frame. Called right
    /// before rendering an output. Returns whether commits targeting later
    /// frames are still waiting, in which case the output must keep
    /// repainting until they are due.
    fn pre_repaint(&mut self, output: &Output, frame_target: Duration) -> bool {
        let frame_target = smithay::utils::Time::<Monotonic>::from(frame_target);
        #[allow(clippy::mutable_key_type)]
        let mut clients: HashMap<ClientId, Client> = HashMap::new();
        let mut still_waiting = false;
        let mut visit = |surface: &WlSurface, states: &smithay::wayland::compositor::SurfaceData| {
            if let Some(mut timer) =
                states.data_map.get::<CommitTimerBarrierStateUserData>().map(|t| t.lock().unwrap())
            {
                timer.signal_until(frame_target);
                still_waiting |= timer.next_deadline().is_some();
                if let Some(client) = surface.client() {
                    clients.insert(client.id(), client);
                }
            }
        };
        for window in self.space.elements_for_output(output) {
            window.with_surfaces(&mut visit);
        }
        {
            let map = layer_map_for_output(output);
            for layer in map.layers() {
                layer.with_surfaces(&mut visit);
            }
        }
        if let Some(lock) = self.output_state.get(output).and_then(|s| s.lock_surface.as_ref()) {
            with_surfaces_surface_tree(lock.wl_surface(), &mut visit);
        }
        if let Some(surface) = self.cursor.surface() {
            with_surfaces_surface_tree(&surface, &mut visit);
        }
        if let Some(icon) = &self.dnd_icon {
            with_surfaces_surface_tree(&icon.surface, &mut visit);
        }
        self.pending_unblock.extend(clients.into_values());
        still_waiting
    }

    /// Visit every surface tree that can appear on `output`.
    fn for_each_surface_on_output(
        &self,
        output: &Output,
        mut f: impl FnMut(&WlSurface, &smithay::wayland::compositor::SurfaceData),
    ) {
        for window in self.space.elements_for_output(output) {
            window.with_surfaces(&mut f);
        }
        {
            let map = layer_map_for_output(output);
            for layer in map.layers() {
                layer.with_surfaces(&mut f);
            }
        }
        if let Some(lock) = self.output_state.get(output).and_then(|s| s.lock_surface.as_ref()) {
            with_surfaces_surface_tree(lock.wl_surface(), &mut f);
        }
        if let Some(surface) = self.cursor.surface() {
            with_surfaces_surface_tree(&surface, &mut f);
        }
        if let Some(icon) = &self.dnd_icon {
            with_surfaces_surface_tree(&icon.surface, &mut f);
        }
    }

    /// After a frame was rendered: remember which output each surface is
    /// primarily shown on, so scale, dmabuf feedback and frame callbacks
    /// follow the right monitor.
    pub fn update_primary_scanout_output(&self, output: &Output, states: &RenderElementStates) {
        self.for_each_surface_on_output(output, |surface, data| {
            update_surface_primary_scanout_output(
                surface,
                output,
                data,
                None,
                states,
                default_primary_scanout_output_compare,
            );
        });
    }

    /// Collect presentation feedback for everything that was just rendered.
    pub fn take_presentation_feedback(
        &self,
        output: &Output,
        states: &RenderElementStates,
    ) -> OutputPresentationFeedback {
        let mut feedback = OutputPresentationFeedback::new(output);
        for window in self.space.elements_for_output(output) {
            window.take_presentation_feedback(&mut feedback, surface_primary_scanout_output, |surface, _| {
                surface_presentation_feedback_flags_from_states(surface, None, states)
            });
        }
        let map = layer_map_for_output(output);
        for layer in map.layers() {
            layer.take_presentation_feedback(&mut feedback, surface_primary_scanout_output, |surface, _| {
                surface_presentation_feedback_flags_from_states(surface, None, states)
            });
        }
        feedback
    }

    /// Send per-surface dmabuf feedback after a render, so clients can pick
    /// buffer formats that allow direct scan-out on this output's planes.
    pub fn send_dmabuf_feedback(&self, output: &Output, states: &RenderElementStates) {
        let Some(feedback) = self.output_state.get(output).and_then(|s| s.dmabuf_feedback.as_ref()) else {
            return;
        };
        let select = |surface: &WlSurface, data: &smithay::wayland::compositor::SurfaceData| {
            let _ = data;
            smithay::backend::renderer::element::utils::select_dmabuf_feedback(
                surface,
                states,
                &feedback.render,
                &feedback.scanout,
            )
        };
        for window in self.space.elements_for_output(output) {
            window.send_dmabuf_feedback(output, surface_primary_scanout_output, select);
        }
        let map = layer_map_for_output(output);
        for layer in map.layers() {
            layer.send_dmabuf_feedback(output, surface_primary_scanout_output, select);
        }
    }

    /// Send frame callbacks, preferred scale/transform and FIFO barrier
    /// releases for surfaces on this output.
    pub fn send_frame_callbacks(&mut self, output: &Output) {
        let now = self.clock.now();
        // Surfaces that are not primarily displayed on any output (hidden
        // behind others, minimized, off-screen) still get throttled frame
        // callbacks so clients blocked in eglSwapBuffers keep running.
        let throttle = Some(Duration::from_secs(1));
        // Under the startup cover everything counts as shown, so the
        // desktop draws at full speed behind it.
        let covered = self.animations.cover.is_some_and(|c| !c.is_lifted());
        let primary = |surface: &WlSurface, states: &smithay::wayland::compositor::SurfaceData| {
            if covered { Some(output.clone()) } else { surface_primary_scanout_output(surface, states) }
        };

        #[allow(clippy::mutable_key_type)]
        let mut fifo_clients: HashMap<ClientId, Client> = HashMap::new();
        let mut release_fifo = |surface: &WlSurface, states: &smithay::wayland::compositor::SurfaceData| {
            let primary = surface_primary_scanout_output(surface, states);
            if primary.as_ref().is_none_or(|o| o == output) {
                let barrier = states.cached_state.get::<FifoBarrierCachedState>().current().barrier.take();
                if let Some(barrier) = barrier {
                    barrier.signal();
                    if let Some(client) = surface.client() {
                        fifo_clients.insert(client.id(), client);
                    }
                }
            }
        };

        for window in self.space.elements_for_output(output) {
            window.with_surfaces(|surface, states| {
                if surface_primary_scanout_output(surface, states).as_ref() == Some(output) {
                    send_scale_transform_to(surface, states, output);
                }
                release_fifo(surface, states);
            });
            window.send_frame(output, now, throttle, primary);
        }

        {
            let map = layer_map_for_output(output);
            for layer in map.layers() {
                layer.with_surfaces(|surface, states| {
                    send_scale_transform_to(surface, states, output);
                    release_fifo(surface, states);
                });
                layer.send_frame(output, now, throttle, primary);
            }
        }

        if let Some(lock) = self.output_state.get(output).and_then(|s| s.lock_surface.clone()) {
            smithay::desktop::utils::send_frames_surface_tree(
                lock.wl_surface(),
                output,
                now,
                None,
                |_, _| Some(output.clone()),
            );
            with_surfaces_surface_tree(lock.wl_surface(), |surface, states| {
                send_scale_transform_to(surface, states, output);
                release_fifo(surface, states);
            });
        }

        // Windows not on any output (minimized/unmapped) get slow callbacks
        // from whichever output renders first.
        if self.space.outputs().next() == Some(output) {
            for window in self
                .minimized_windows
                .iter()
                .chain(self.unmapped_windows.iter())
                .chain(self.hidden_windows.iter())
            {
                window.send_frame(output, now, throttle, |_, _| None);
            }
        }

        if let Some(surface) = self.cursor.surface() {
            smithay::desktop::utils::send_frames_surface_tree(
                &surface,
                output,
                now,
                throttle,
                surface_primary_scanout_output,
            );
        }
        if let Some(icon) = &self.dnd_icon {
            smithay::desktop::utils::send_frames_surface_tree(
                &icon.surface,
                output,
                now,
                throttle,
                surface_primary_scanout_output,
            );
        }

        self.pending_unblock.extend(fifo_clients.into_values());
    }

    // ---------------------------------------------------------------------
    // Session lock
    // ---------------------------------------------------------------------

    fn mark_lock_rendered(&mut self, output: &Output) {
        let locked = self.lock_state.is_locked();
        if let Some(state) = self.output_state.get_mut(output) {
            state.lock_render_state =
                if locked { LockRenderState::Locked } else { LockRenderState::Unlocked };
        }
        self.maybe_confirm_lock();
    }

    /// Confirm a pending lock once every output shows the lock screen. The
    /// protocol forbids sending `locked` before that.
    pub fn maybe_confirm_lock(&mut self) {
        if !matches!(self.lock_state, LockState::Locking(_)) {
            return;
        }
        let all_locked = self.output_state.values().all(|s| s.lock_render_state == LockRenderState::Locked);
        if !all_locked {
            return;
        }
        let LockState::Locking(locker) = std::mem::take(&mut self.lock_state) else { unreachable!() };
        let lock = locker.ext_session_lock().clone();
        locker.lock();
        info!("Session locked");
        self.lock_state = LockState::Locked(lock);
    }

    pub fn configure_lock_surface(&mut self, output: &Output) {
        let size = crate::utils::output_logical_size(output);
        let Some(lock) = self.output_state.get(output).and_then(|s| s.lock_surface.clone()) else {
            return;
        };
        lock.with_pending_state(|state| {
            state.size = Some((size.w.max(1) as u32, size.h.max(1) as u32).into());
        });
        lock.send_configure();
    }

    // ---------------------------------------------------------------------
    // Focus
    // ---------------------------------------------------------------------

    /// Find the mapped (or minimized/unmapped) window owning a toplevel
    /// `wl_surface`.
    pub fn window_for_surface(&self, surface: &WlSurface) -> Option<Window> {
        self.space
            .elements()
            .chain(self.minimized_windows.iter())
            .chain(self.unmapped_windows.iter())
            .chain(self.hidden_windows.iter())
            .find(|w| w.wl_surface().as_deref() == Some(surface))
            .cloned()
    }

    pub fn mapped_window_for_surface(&self, surface: &WlSurface) -> Option<Window> {
        self.space.elements().find(|w| w.wl_surface().as_deref() == Some(surface)).cloned()
    }

    pub fn layer_for_surface(&self, surface: &WlSurface) -> Option<(Output, LayerSurface)> {
        self.space.outputs().find_map(|o| {
            let map = layer_map_for_output(o);
            map.layer_for_surface(surface, WindowSurfaceType::ALL).cloned().map(|layer| (o.clone(), layer))
        })
    }

    /// Which surface should have keyboard focus right now.
    ///
    /// Priority: lock screen > exclusive layer surface (top/overlay) >
    /// clicked on-demand layer surface > focused window.
    fn compute_keyboard_focus(&mut self) -> Option<KeyboardFocusTarget> {
        if self.lock_state.is_locked() {
            let output = self.active_output()?;
            return self
                .output_state
                .get(&output)
                .and_then(|s| s.lock_surface.clone())
                .or_else(|| {
                    // Fall back to the lock surface of any output.
                    self.output_state.values().find_map(|s| s.lock_surface.clone())
                })
                .map(|lock| KeyboardFocusTarget::LockSurface(lock.wl_surface().clone()));
        }

        // Exclusive layer surfaces on top/overlay always win, topmost first.
        for output in self.space.outputs() {
            let map = layer_map_for_output(output);
            for layer in [Layer::Overlay, Layer::Top] {
                if let Some(surface) = map
                    .layers_on(layer)
                    .rev()
                    .find(|l| l.cached_state().keyboard_interactivity == KeyboardInteractivity::Exclusive)
                {
                    return Some(KeyboardFocusTarget::LayerSurface(surface.clone()));
                }
            }
        }

        if let Some(layer) = &self.layer_focus {
            let still_wants_focus = layer.alive()
                && layer.can_receive_keyboard_focus()
                && self.layer_for_surface(layer.wl_surface()).is_some();
            if still_wants_focus {
                return Some(KeyboardFocusTarget::LayerSurface(layer.clone()));
            }
            self.layer_focus = None;
        }

        if let Some(window) = &self.focused_window
            && window.alive()
            && self.space.elements().any(|w| w == window)
        {
            return Some(KeyboardFocusTarget::Window(window.clone()));
        }
        // The focused window went away: fall back to the topmost window.
        self.focused_window = self.space.elements().rev().find(|w| w.alive()).cloned();
        self.focused_window.clone().map(KeyboardFocusTarget::Window)
    }

    /// Focus and raise a window (and keep its transient children above it).
    /// Keyboard focus follows in [`State::update_keyboard_focus`], at the
    /// latest before the next flush.
    pub fn focus_window(&mut self, window: &Window) {
        // A window with a modal dialog hands focus to the dialog instead.
        let target = crate::shell::modal_child_of(self, window).unwrap_or_else(|| window.clone());
        crate::shell::raise_window(self, &target);
        self.focused_window = Some(target);
        self.layer_focus = None;
    }

    // ---------------------------------------------------------------------
    // Main loop
    // ---------------------------------------------------------------------

    /// Per-iteration housekeeping.
    pub fn refresh(&mut self) {
        self.space.refresh();
        self.popups.cleanup();
        crate::shell::refresh_windows(self);
        for output in self.space.outputs() {
            layer_map_for_output(output).cleanup();
        }
        self.check_cover();

        if self.dnd_icon.as_ref().is_some_and(|icon| !icon.surface.alive()) {
            self.dnd_icon = None;
        }
        self.cursor.cleanup();

        self.idle_inhibitors.retain(|s| s.alive());
        let inhibited = self.idle_inhibitors.iter().any(|surface| {
            // Only visible surfaces may inhibit idling.
            let root = crate::shell::root_surface(surface);
            self.mapped_window_for_surface(&root).is_some() || self.layer_for_surface(&root).is_some()
        });
        self.idle_notifier_state.set_is_inhibited(inhibited);
        self.idle_inhibited = inhibited;
        self.foreign_toplevel_refresh();
    }

    pub fn spawn(&self, command: &[String]) {
        let mut env = self.spawn_env.clone();
        if let Some(display) = self.xwayland.display {
            env.vars.insert("DISPLAY".into(), format!(":{display}").into());
        }
        spawn(command, &env);
    }

    pub fn foreign_toplevel_refresh(&mut self) {
        crate::protocols::foreign_toplevel::refresh(self);
    }
}

/// Short human-readable description of a focus target, for logs.
fn focus_name(target: &KeyboardFocusTarget) -> String {
    use crate::shell::WindowExt;
    match target {
        KeyboardFocusTarget::Window(w) => format!("window {:?} ({})", w.title(), w.app_id()),
        KeyboardFocusTarget::LayerSurface(l) => format!("layer surface {:?}", l.namespace()),
        KeyboardFocusTarget::Popup(_) => "popup".to_owned(),
        KeyboardFocusTarget::LockSurface(_) => "lock surface".to_owned(),
    }
}

impl State {
    /// Called once the backend created its outputs.
    pub fn post_backend_init(&mut self, cli: &Cli) {
        let candle = &mut self.candle;
        // Look again while the cover is up: the desktop settling and the
        // time running out happen without any event to check on.
        if candle.animations.cover.is_some() {
            use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
            let _ = candle.loop_handle.insert_source(Timer::from_duration(COVER_SETTLE), |_, _, state| {
                state.candle.check_cover();
                match state.candle.animations.cover {
                    Some(cover) if !cover.is_lifted() => TimeoutAction::ToDuration(COVER_SETTLE / 2),
                    _ => TimeoutAction::Drop,
                }
            });
        }
        // The login screen has no session bus, portal or apps to serve.
        if !cli.greeter {
            // The colour scheme comes from the portal, which must not start
            // before it can see the display: the watcher exports first.
            let export = crate::xwayland::session_environment_commands(candle, false);
            crate::appearance::watch(&candle.loop_handle, export, candle.spawn_env.clone());
            crate::dbus::serve(
                &candle.loop_handle,
                candle.blur_watch.subscribe(),
                candle.sharing_watch.subscribe(),
            );
        }
        // The screen reader works at the login screen too (its greeter
        // script gives it a session bus).
        crate::a11y::serve(&candle.loop_handle);
        if candle.config.xwayland.enable && !cli.no_xwayland {
            crate::xwayland::start(self);
        }

        let candle = &mut self.candle;
        let startup: Vec<Vec<String>> =
            candle.config.spawn_at_startup.0.iter().map(|s| s.command.clone()).collect();
        for command in startup {
            candle.spawn(&command);
        }

        info!(
            wayland_display = self.candle.socket_name,
            display = ?self.candle.xwayland.display,
            "Candle is ready"
        );
        if !cli.command.is_empty() {
            crate::xwayland::start_session_command(self, cli.command.clone());
        }
    }

    pub fn refresh_and_flush(&mut self) {
        self.candle.refresh();
        crate::displays::write_status_if_dirty(self);
        crate::shell::window_menu::refresh(self);
        crate::shell::snap_assist::refresh(self);
        crate::shell::share_picker::refresh(self);
        self.update_keyboard_focus();
        crate::shell::send_pending_configures(&self.candle);
        self.process_pending_unblocks();
        self.redraw_queued_outputs();
        self.process_pending_unblocks();
        if let Err(err) = self.candle.display_handle.flush_clients() {
            warn!("Failed to flush clients: {err}");
        }
    }

    /// Apply commits that were waiting on a released commit-timing or FIFO
    /// barrier.
    pub fn process_pending_unblocks(&mut self) {
        if self.candle.pending_unblock.is_empty() {
            return;
        }
        let dh = self.candle.display_handle.clone();
        let clients: HashMap<ClientId, Client> =
            std::mem::take(&mut self.candle.pending_unblock).into_iter().map(|c| (c.id(), c)).collect();
        for client in clients.into_values() {
            crate::handlers::client_compositor_state(&client).blocker_cleared(self, &dh);
        }
    }

    pub fn redraw_queued_outputs(&mut self) {
        for output in self.candle.outputs_to_redraw() {
            // Release commit-timing barriers targeting this frame and apply
            // the unblocked commits before drawing.
            let interval = self
                .candle
                .output_state
                .get(&output)
                .map(|s| s.refresh_interval)
                .unwrap_or(Duration::from_micros(16_667));
            let now: Duration = self.candle.clock.now().into();
            let timers_pending = self.candle.pre_repaint(&output, now + interval);
            self.process_pending_unblocks();

            let result = self.backend.render(&mut self.candle, &output);
            self.candle.after_render(&output, result);
            if timers_pending {
                self.candle.queue_redraw(&output);
            }
        }
    }

    /// Apply keyboard focus as computed by [`Candle`]'s focus policy.
    pub fn update_keyboard_focus(&mut self) {
        let keyboard = self.candle.keyboard.clone();
        // Popup grabs and Xwayland keyboard grabs manage focus themselves,
        // except that the lock screen always wins.
        if keyboard.is_grabbed() && !self.candle.lock_state.is_locked() {
            return;
        }

        let target = self.candle.compute_keyboard_focus();

        // Activation follows keyboard focus. Kept in sync on every call; only
        // actual changes produce a configure.
        let new_window = match &target {
            Some(KeyboardFocusTarget::Window(w)) => Some(w.clone()),
            _ => None,
        };
        for window in self.candle.space.elements() {
            let active = Some(window) == new_window.as_ref();
            // Avoid needless X11 property updates for Xwayland windows.
            if crate::shell::WindowExt::is_activated(window) != active {
                window.set_activated(active);
            }
        }
        if keyboard.current_focus() == target {
            return;
        }

        if let Some(x11) = new_window.as_ref().and_then(|w| w.x11_surface()) {
            self.candle.xwayland.raise_window(x11);
        }

        debug!(target = target.as_ref().map(focus_name), "Keyboard focus changed");
        keyboard.set_focus(self, target, SERIAL_COUNTER.next_serial());
        self.candle.foreign_toplevel_refresh();
    }

    pub fn shutdown(&mut self) {
        info!("Shutting down");
        self.candle.xwayland.shutdown();
    }
}
