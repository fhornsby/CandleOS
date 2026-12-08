//! Protocol conformance checks for Candle.
//!
//! Connects to `$WAYLAND_DISPLAY` and verifies that the compositor provides
//! what Candle clients depend on:
//!
//! * **Avalonia**: the globals and versions bound by Avalonia's native
//!   Wayland backend (`Avalonia.Wayland`, 12.1, `WaylandGlobals.cs`), then a
//!   client flow modelled on it: an xdg toplevel with xdg-decoration,
//!   fractional scale and viewporter, a popup, maximize/unmaximize,
//!   xdg-foreign export (used to parent portal dialogs), xdg-output and
//!   keyboard focus.
//! * **Shell**: what the iced-based shell needs: a layer-shell panel with
//!   an exclusive zone, and wlr-foreign-toplevel-management for the dock.
//!
//! Exit status is non-zero if any required check fails.

use std::{
    ffi::CString,
    os::fd::{AsFd, FromRawFd, OwnedFd},
    time::{Duration, Instant},
};

use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_keyboard::{self, WlKeyboard},
        wl_output::{self, WlOutput},
        wl_region::WlRegion,
        wl_registry::WlRegistry,
        wl_seat::{self, WlSeat},
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::{self, WlSurface},
    },
};
use wayland_protocols::ext::background_effect::v1::client::{
    ext_background_effect_manager_v1::{self, ExtBackgroundEffectManagerV1},
    ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
};
use wayland_protocols::{
    wp::{
        fractional_scale::v1::client::{
            wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
            wp_fractional_scale_v1::{self, WpFractionalScaleV1},
        },
        viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
    },
    xdg::{
        decoration::zv1::client::{
            zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
            zxdg_toplevel_decoration_v1::{self, ZxdgToplevelDecorationV1},
        },
        foreign::zv2::client::{
            zxdg_exported_v2::{self, ZxdgExportedV2},
            zxdg_exporter_v2::ZxdgExporterV2,
        },
        shell::client::{
            xdg_popup::{self, XdgPopup},
            xdg_positioner::{self, XdgPositioner},
            xdg_surface::{self, XdgSurface},
            xdg_toplevel::{self, XdgToplevel},
            xdg_wm_base::{self, XdgWmBase},
        },
        xdg_output::zv1::client::{
            zxdg_output_manager_v1::ZxdgOutputManagerV1,
            zxdg_output_v1::{self, ZxdgOutputV1},
        },
    },
};
use wayland_protocols_wlr::{
    foreign_toplevel::v1::client::{
        zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
        zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
    },
    layer_shell::v1::client::{
        zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
        zwlr_layer_surface_v1::{self, ZwlrLayerSurfaceV1},
    },
};

const TITLE: &str = "candle-protocol-check";
const APP_ID: &str = "io.github.fhornsby.Candle.ProtocolCheck";
const TIMEOUT: Duration = Duration::from_secs(5);

/// A global a client binds, with the version range it accepts.
struct Requirement {
    interface: &'static str,
    min: u32,
    /// Highest version the client binds (informational).
    max: u32,
    required: bool,
    gpu_only: bool,
    why: &'static str,
}

/// Globals bound by Avalonia.Wayland 12.1 (`WaylandGlobals.cs`,
/// `WaylandOutputsTracker.cs`, `WaylandInputDispatcher.cs`).
const AVALONIA: &[Requirement] = &[
    Requirement {
        interface: "wl_compositor",
        min: 4,
        max: 6,
        required: true,
        gpu_only: false,
        why: "surfaces (BindRequired 4..6)",
    },
    Requirement {
        interface: "wl_shm",
        min: 1,
        max: 1,
        required: true,
        gpu_only: false,
        why: "cursors and software rendering (BindRequired 1)",
    },
    Requirement {
        interface: "xdg_wm_base",
        min: 3,
        max: 4,
        required: true,
        gpu_only: false,
        why: "windows and popups, popup reposition (BindRequired 3..4)",
    },
    Requirement {
        interface: "wl_seat",
        min: 5,
        max: 9,
        required: true,
        gpu_only: false,
        why: "input; seats below v5 are ignored",
    },
    Requirement {
        interface: "wl_output",
        min: 2,
        max: 4,
        required: true,
        gpu_only: false,
        why: "screens; outputs below v2 are ignored",
    },
    Requirement {
        interface: "wl_data_device_manager",
        min: 3,
        max: 3,
        required: true,
        gpu_only: false,
        why: "clipboard and drag-and-drop",
    },
    Requirement {
        interface: "zwp_linux_dmabuf_v1",
        min: 4,
        max: 4,
        required: true,
        gpu_only: true,
        why: "Mesa EGL (WSI swapchain) and the dmabuf swapchain",
    },
    Requirement {
        interface: "wp_fractional_scale_manager_v1",
        min: 1,
        max: 1,
        required: true,
        gpu_only: false,
        why: "fractional HiDPI (needs wp_viewporter)",
    },
    Requirement {
        interface: "wp_viewporter",
        min: 1,
        max: 1,
        required: true,
        gpu_only: false,
        why: "fractional HiDPI",
    },
    Requirement {
        interface: "zwp_text_input_manager_v3",
        min: 1,
        max: 1,
        required: true,
        gpu_only: false,
        why: "input methods (IME)",
    },
    Requirement {
        interface: "zxdg_exporter_v2",
        min: 1,
        max: 1,
        required: true,
        gpu_only: false,
        why: "parenting xdg-desktop-portal dialogs",
    },
    Requirement {
        interface: "zxdg_output_manager_v1",
        min: 3,
        max: 3,
        required: true,
        gpu_only: false,
        why: "logical screen geometry",
    },
    Requirement {
        interface: "zxdg_decoration_manager_v1",
        min: 1,
        max: 1,
        required: true,
        gpu_only: false,
        why: "decoration negotiation",
    },
];

/// Height of the compositor's title bar (`shell::decorations::TITLEBAR_HEIGHT`).
const TITLEBAR_HEIGHT: i32 = 38;

/// Globals the Candle shell (iced) and session components rely on.
const SHELL: &[Requirement] = &[
    Requirement {
        interface: "ext_background_effect_manager_v1",
        min: 1,
        max: 1,
        required: true,
        gpu_only: false,
        why: "blur behind translucent surfaces (standard protocol)",
    },
    Requirement {
        interface: "org_kde_kwin_blur_manager",
        min: 1,
        max: 1,
        required: true,
        gpu_only: false,
        why: "blur behind translucent surfaces (KDE/Qt apps)",
    },
    Requirement {
        interface: "zwlr_layer_shell_v1",
        min: 4,
        max: 5,
        required: true,
        gpu_only: false,
        why: "panel, dock, quick settings, notifications",
    },
    Requirement {
        interface: "zwlr_foreign_toplevel_manager_v1",
        min: 3,
        max: 3,
        required: true,
        gpu_only: false,
        why: "dock/taskbar window list and control",
    },
    Requirement {
        interface: "ext_foreign_toplevel_list_v1",
        min: 1,
        max: 1,
        required: true,
        gpu_only: false,
        why: "window list, capture source identifiers",
    },
    Requirement {
        interface: "ext_session_lock_manager_v1",
        min: 1,
        max: 1,
        required: true,
        gpu_only: false,
        why: "lock screen",
    },
    Requirement {
        interface: "ext_idle_notifier_v1",
        min: 1,
        max: 2,
        required: true,
        gpu_only: false,
        why: "idle daemon (dim, lock, suspend)",
    },
    Requirement {
        interface: "zwp_idle_inhibit_manager_v1",
        min: 1,
        max: 1,
        required: true,
        gpu_only: false,
        why: "video players keeping the screen on",
    },
    Requirement {
        interface: "xdg_activation_v1",
        min: 1,
        max: 1,
        required: true,
        gpu_only: false,
        why: "launching and focusing apps from the shell",
    },
    Requirement {
        interface: "wp_cursor_shape_manager_v1",
        min: 1,
        max: 2,
        required: true,
        gpu_only: false,
        why: "themed cursors without client cursor surfaces",
    },
    Requirement {
        interface: "zwlr_data_control_manager_v1",
        min: 2,
        max: 2,
        required: false,
        gpu_only: false,
        why: "clipboard manager",
    },
    Requirement {
        interface: "ext_data_control_manager_v1",
        min: 1,
        max: 1,
        required: false,
        gpu_only: false,
        why: "clipboard manager (standard)",
    },
    Requirement {
        interface: "zwp_input_method_manager_v2",
        min: 1,
        max: 1,
        required: false,
        gpu_only: false,
        why: "on-screen keyboard / IME frameworks",
    },
    Requirement {
        interface: "zwp_virtual_keyboard_manager_v1",
        min: 1,
        max: 1,
        required: false,
        gpu_only: false,
        why: "on-screen keyboard",
    },
    Requirement {
        interface: "wp_presentation",
        min: 1,
        max: 2,
        required: false,
        gpu_only: false,
        why: "frame timing for animations and video",
    },
    Requirement {
        interface: "wp_linux_drm_syncobj_manager_v1",
        min: 1,
        max: 1,
        required: false,
        gpu_only: true,
        why: "explicit sync (NVIDIA, Vulkan)",
    },
];

// -------------------------------------------------------------------------

#[derive(Default)]
struct App {
    // ext-background-effect
    blur_capabilities: Option<u32>,
    // xdg toplevel
    toplevel_configure_serial: Option<u32>,
    toplevel_states: Vec<u32>,
    toplevel_size: (i32, i32),
    toplevel_bounds: Option<(i32, i32)>,
    toplevel_configures: u32,
    wm_capabilities: Option<Vec<u32>>,
    closed: bool,
    decoration_mode: Option<WEnum<zxdg_toplevel_decoration_v1::Mode>>,
    preferred_scale: Option<u32>,
    preferred_buffer_scale: Option<i32>,
    entered_outputs: u32,
    frames_done: u32,
    // popup
    popup_configure_serial: Option<u32>,
    popup_geometry: Option<(i32, i32, i32, i32)>,
    popup_done: bool,
    // seat
    keymap: bool,
    keyboard_entered: bool,
    // xdg-foreign
    exported_handle: Option<String>,
    // outputs
    output_done: bool,
    output_mode: Option<(i32, i32)>,
    output_scale: Option<i32>,
    xdg_output_logical: Option<(i32, i32)>,
    xdg_output_name: Option<String>,
    // layer shell
    layer_configure: Option<(u32, u32, u32)>,
    layer_closed: bool,
    // foreign toplevel management
    foreign_toplevels: Vec<ForeignToplevel>,
    // shm
    shm_formats: Vec<u32>,
}

#[derive(Default, Clone)]
struct ForeignToplevel {
    handle: Option<ZwlrForeignToplevelHandleV1>,
    title: String,
    app_id: String,
    states: Vec<u32>,
    done: bool,
}

/// Which object an xdg_surface belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Toplevel,
    Popup,
}

struct Checks {
    passed: u32,
    failed: u32,
    warnings: u32,
}

impl Checks {
    fn check(&mut self, ok: bool, name: &str, detail: impl AsRef<str>) -> bool {
        if ok {
            self.passed += 1;
            println!("  PASS  {name}  {}", detail.as_ref());
        } else {
            self.failed += 1;
            println!("  FAIL  {name}  {}", detail.as_ref());
        }
        ok
    }

    fn warn(&mut self, name: &str, detail: impl AsRef<str>) {
        self.warnings += 1;
        println!("  WARN  {name}  {}", detail.as_ref());
    }
}

fn wait_for(queue: &mut EventQueue<App>, app: &mut App, mut done: impl FnMut(&App) -> bool) -> bool {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if queue.roundtrip(app).is_err() {
            return false;
        }
        if done(app) {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// An ARGB8888 shm buffer filled with one colour.
fn shm_buffer(shm: &WlShm, qh: &QueueHandle<App>, width: i32, height: i32, argb: u32) -> WlBuffer {
    let stride = width * 4;
    let size = (stride * height) as usize;
    let name = CString::new("candle-protocol-check").unwrap();
    // SAFETY: plain libc calls on a fresh memfd we own.
    let fd = unsafe {
        let raw = libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC);
        assert!(raw >= 0, "memfd_create failed");
        assert_eq!(libc::ftruncate(raw, size as libc::off_t), 0, "ftruncate failed");
        let ptr = libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            raw,
            0,
        );
        assert_ne!(ptr, libc::MAP_FAILED, "mmap failed");
        let pixels = std::slice::from_raw_parts_mut(ptr as *mut u32, size / 4);
        pixels.fill(argb);
        libc::munmap(ptr, size);
        OwnedFd::from_raw_fd(raw)
    };
    let pool = shm.create_pool(fd.as_fd(), size as i32, qh, ());
    let buffer = pool.create_buffer(0, width, height, stride, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    buffer
}

fn bind<I, U>(globals: &GlobalList, qh: &QueueHandle<App>, min: u32, max: u32, data: U) -> Option<I>
where
    I: wayland_client::Proxy + 'static,
    App: Dispatch<I, U>,
    U: Send + Sync + 'static,
{
    globals.bind::<I, App, U>(qh, min..=max, data).ok()
}

fn check_globals(
    checks: &mut Checks,
    globals: &GlobalList,
    list: &[Requirement],
    label: &str,
    gpu_expected: bool,
) {
    println!("\n{label} globals");
    let advertised = globals.contents().clone_list();
    for req in list {
        let found = advertised.iter().find(|g| g.interface == req.interface);
        match found {
            Some(g) if g.version >= req.min => {
                checks.check(
                    true,
                    req.interface,
                    format!(
                        "v{} advertised, client binds {}..={} ({})",
                        g.version, req.min, req.max, req.why
                    ),
                );
            }
            Some(g) => {
                checks.check(
                    !req.required,
                    req.interface,
                    format!("v{} advertised but v{} needed ({})", g.version, req.min, req.why),
                );
            }
            None if req.gpu_only && !gpu_expected => {
                checks.warn(
                    req.interface,
                    format!("not advertised; expected only with a GPU backend ({})", req.why),
                );
            }
            None if !req.required => checks.warn(req.interface, format!("not advertised ({})", req.why)),
            None => {
                checks.check(false, req.interface, format!("not advertised ({})", req.why));
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let gpu_expected = args.iter().any(|a| a == "--expect-gpu");
    let profile = args
        .iter()
        .position(|a| a == "--profile")
        .and_then(|i| args.get(i + 1).cloned())
        .unwrap_or_else(|| "all".to_owned());
    let (avalonia, shell) = match profile.as_str() {
        "avalonia" => (true, false),
        "shell" => (false, true),
        "all" => (true, true),
        other => {
            eprintln!("unknown profile {other}; use avalonia, shell or all");
            std::process::exit(2);
        }
    };

    let conn = match Connection::connect_to_env() {
        Ok(conn) => conn,
        Err(err) => {
            eprintln!("cannot connect to the Wayland display: {err}");
            std::process::exit(2);
        }
    };
    let (globals, mut queue) = registry_queue_init::<App>(&conn).expect("registry init failed");
    let qh = queue.handle();
    let mut app = App::default();
    let mut checks = Checks { passed: 0, failed: 0, warnings: 0 };

    if avalonia {
        check_globals(&mut checks, &globals, AVALONIA, "Avalonia.Wayland", gpu_expected);
    }
    if shell {
        check_globals(&mut checks, &globals, SHELL, "Candle shell", gpu_expected);
    }

    // Bind like Avalonia: Math.Min(advertised, supported) within its range.
    let compositor: WlCompositor = bind(&globals, &qh, 4, 6, ()).expect("wl_compositor");
    let shm: WlShm = bind(&globals, &qh, 1, 1, ()).expect("wl_shm");
    let wm_base: XdgWmBase = bind(&globals, &qh, 3, 4, ()).expect("xdg_wm_base");
    let seat: Option<WlSeat> = bind(&globals, &qh, 5, 9, ());
    let output: Option<WlOutput> = bind(&globals, &qh, 2, 4, ());
    let decoration_manager: Option<ZxdgDecorationManagerV1> = bind(&globals, &qh, 1, 1, ());
    let fractional_manager: Option<WpFractionalScaleManagerV1> = bind(&globals, &qh, 1, 1, ());
    let viewporter: Option<WpViewporter> = bind(&globals, &qh, 1, 1, ());
    let exporter: Option<ZxdgExporterV2> = bind(&globals, &qh, 1, 1, ());
    let xdg_output_manager: Option<ZxdgOutputManagerV1> = bind(&globals, &qh, 3, 3, ());
    queue.roundtrip(&mut app).expect("roundtrip");

    println!("\nOutputs and shm");
    let ok = wait_for(&mut queue, &mut app, |a| a.output_done);
    checks.check(
        ok && app.output_mode.is_some(),
        "wl_output",
        format!("mode {:?}, scale {:?}", app.output_mode, app.output_scale),
    );
    if let (Some(manager), Some(output)) = (&xdg_output_manager, &output) {
        let _xdg_output = manager.get_xdg_output(output, &qh, ());
        let ok =
            wait_for(&mut queue, &mut app, |a| a.xdg_output_logical.is_some() && a.xdg_output_name.is_some());
        checks.check(
            ok,
            "zxdg_output_v1",
            format!("logical size {:?}, name {:?}", app.xdg_output_logical, app.xdg_output_name),
        );
    }
    checks.check(
        app.shm_formats.contains(&(wl_shm::Format::Argb8888 as u32)),
        "wl_shm formats",
        "ARGB8888 supported (Avalonia's cursor and framebuffer format)",
    );

    // Shell: a top panel with an exclusive zone, before the window maps,
    // so we can verify that maximized windows avoid it.
    let mut panel: Option<(WlSurface, ZwlrLayerSurfaceV1)> = None;
    if shell && let Some(layer_shell) = bind::<ZwlrLayerShellV1, _>(&globals, &qh, 4, 5, ()) {
        println!("\nLayer shell");
        let surface = compositor.create_surface(&qh, ());
        let layer = layer_shell.get_layer_surface(
            &surface,
            output.as_ref(),
            zwlr_layer_shell_v1::Layer::Top,
            "panel".into(),
            &qh,
            (),
        );
        layer.set_anchor(
            zwlr_layer_surface_v1::Anchor::Top
                | zwlr_layer_surface_v1::Anchor::Left
                | zwlr_layer_surface_v1::Anchor::Right,
        );
        layer.set_size(0, 40);
        layer.set_exclusive_zone(40);
        surface.commit();
        let ok = wait_for(&mut queue, &mut app, |a| a.layer_configure.is_some());
        checks.check(
            ok,
            "layer surface configure",
            format!("{:?} (serial, width, height)", app.layer_configure),
        );
        if let Some((serial, w, h)) = app.layer_configure {
            layer.ack_configure(serial);
            let buffer = shm_buffer(&shm, &qh, w.max(1) as i32, h.max(1) as i32, 0xff20_2833);
            surface.attach(Some(&buffer), 0, 0);
            surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
            surface.commit();
            checks.check(
                w > 0 && h == 40,
                "layer surface size",
                format!("{w}x{h} for a full-width 40px panel"),
            );
        }
        panel = Some((surface, layer));
    }

    if !avalonia {
        finish(checks);
    }

    println!("\nAvalonia-style toplevel");
    let surface = compositor.create_surface(&qh, ());
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, Role::Toplevel);
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    toplevel.set_title(TITLE.into());
    toplevel.set_app_id(APP_ID.into());
    toplevel.set_min_size(200, 150);
    let decoration = decoration_manager.as_ref().map(|m| m.get_toplevel_decoration(&toplevel, &qh, ()));
    if let Some(decoration) = &decoration {
        // Avalonia asks for server-side decorations unless forced to draw
        // its own.
        decoration.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
    }
    let _fractional = fractional_manager.as_ref().map(|m| m.get_fractional_scale(&surface, &qh, ()));
    let viewport: Option<WpViewport> = viewporter.as_ref().map(|v| v.get_viewport(&surface, &qh, ()));
    surface.commit();

    let ok = wait_for(&mut queue, &mut app, |a| a.toplevel_configure_serial.is_some());
    checks.check(
        ok,
        "initial configure",
        format!("size {:?}, bounds {:?}", app.toplevel_size, app.toplevel_bounds),
    );
    if decoration.is_some() {
        let mode = app.decoration_mode;
        checks.check(
            matches!(mode, Some(WEnum::Value(zxdg_toplevel_decoration_v1::Mode::ServerSide))),
            "xdg-decoration mode",
            format!("{mode:?}: clients get the server-side decorations they ask for"),
        );
    }
    // Background blur (ext-background-effect-v1): the capability and a
    // region on a real surface.
    let blur_manager: Option<ExtBackgroundEffectManagerV1> = bind(&globals, &qh, 1, 1, ());
    if let Some(manager) = &blur_manager {
        queue.roundtrip(&mut app).ok();
        let blur = ext_background_effect_manager_v1::Capability::Blur.bits();
        checks.check(
            app.blur_capabilities.is_some_and(|c| c & blur != 0),
            "background blur capability",
            format!("capabilities {:?}", app.blur_capabilities),
        );
        let effect = manager.get_background_effect(&surface, &qh, ());
        let region = compositor.create_region(&qh, ());
        region.add(0, 0, 200, 100);
        effect.set_blur_region(Some(&region));
        region.destroy();
        surface.commit();
        checks.check(queue.roundtrip(&mut app).is_ok(), "blur region", "set on the toplevel without error");
    }
    if fractional_manager.is_some() {
        checks.check(
            app.preferred_scale.is_some(),
            "fractional scale before first buffer",
            format!("preferred_scale = {:?}/120", app.preferred_scale),
        );
    }

    let scale_120 = app.preferred_scale.unwrap_or(120);
    let (logical_w, logical_h) = match app.toplevel_size {
        (w, h) if w > 0 && h > 0 => (w, h),
        _ => (640, 480),
    };
    let buffer_w = (logical_w as u64 * scale_120 as u64 / 120) as i32;
    let buffer_h = (logical_h as u64 * scale_120 as u64 / 120) as i32;
    let serial = app.toplevel_configure_serial.take().unwrap_or(0);
    xdg_surface.ack_configure(serial);
    xdg_surface.set_window_geometry(0, 0, logical_w, logical_h);
    let buffer = shm_buffer(&shm, &qh, buffer_w, buffer_h, 0xff3a_7bd5);
    surface.attach(Some(&buffer), 0, 0);
    if let Some(viewport) = &viewport {
        viewport.set_destination(logical_w, logical_h);
    }
    surface.damage_buffer(0, 0, buffer_w, buffer_h);
    let _frame = surface.frame(&qh, ());
    surface.commit();

    let ok = wait_for(&mut queue, &mut app, |a| a.frames_done > 0);
    checks.check(ok, "frame callback", "first frame presented");
    let ok = wait_for(&mut queue, &mut app, |a| a.entered_outputs > 0);
    checks.check(ok, "wl_surface.enter", "window is shown on an output");
    let activated = wait_for(&mut queue, &mut app, |a| {
        a.toplevel_states.contains(&(xdg_toplevel::State::Activated as u32))
    });
    checks.check(activated, "activated", "new windows are activated");

    if let Some(seat) = &seat {
        let _keyboard = seat.get_keyboard(&qh, ());
        let ok = wait_for(&mut queue, &mut app, |a| a.keymap && a.keyboard_entered);
        checks.check(ok, "keyboard focus", "keymap received and keyboard entered the new window");
    }

    if let Some(exporter) = &exporter {
        let _exported = exporter.export_toplevel(&surface, &qh, ());
        let ok = wait_for(&mut queue, &mut app, |a| a.exported_handle.is_some());
        checks.check(
            ok,
            "xdg-foreign export",
            format!("handle {:?} (passed to portals as wayland:<handle>)", app.exported_handle),
        );
    }

    // Popup, as used for menus, combo boxes and tooltips.
    let positioner = wm_base.create_positioner(&qh, ());
    positioner.set_size(200, 120);
    positioner.set_anchor_rect(20, 20, 1, 1);
    positioner.set_anchor(xdg_positioner::Anchor::BottomRight);
    positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
    positioner.set_constraint_adjustment(
        xdg_positioner::ConstraintAdjustment::FlipX
            | xdg_positioner::ConstraintAdjustment::FlipY
            | xdg_positioner::ConstraintAdjustment::SlideX
            | xdg_positioner::ConstraintAdjustment::SlideY,
    );
    let popup_surface = compositor.create_surface(&qh, ());
    let popup_xdg = wm_base.get_xdg_surface(&popup_surface, &qh, Role::Popup);
    let popup = popup_xdg.get_popup(Some(&xdg_surface), &positioner, &qh, ());
    popup_surface.commit();
    let ok = wait_for(&mut queue, &mut app, |a| a.popup_configure_serial.is_some());
    checks.check(ok, "popup configure", format!("geometry {:?}", app.popup_geometry));
    if let Some(serial) = app.popup_configure_serial.take() {
        popup_xdg.ack_configure(serial);
        let buffer = shm_buffer(&shm, &qh, 200, 120, 0xffee_eeee);
        popup_surface.attach(Some(&buffer), 0, 0);
        popup_surface.damage_buffer(0, 0, 200, 120);
        popup_surface.commit();
        queue.roundtrip(&mut app).ok();
        checks.check(!app.popup_done, "popup mapped", "popup stays open after mapping");
    }
    popup.destroy();
    popup_xdg.destroy();
    popup_surface.destroy();

    // Maximize: must fill the output minus exclusive zones (the panel) and
    // the server-side title bar.
    toplevel.set_maximized();
    let ok = wait_for(&mut queue, &mut app, |a| {
        a.toplevel_configure_serial.is_some()
            && a.toplevel_states.contains(&(xdg_toplevel::State::Maximized as u32))
    });
    let titlebar = if decoration.is_some() { TITLEBAR_HEIGHT } else { 0 };
    let expected =
        app.xdg_output_logical.map(|(w, h)| (w, h - if panel.is_some() { 40 } else { 0 } - titlebar));
    checks.check(
        ok && expected.is_none_or(|e| e == app.toplevel_size),
        "maximize",
        format!("configured {:?}, expected {:?}", app.toplevel_size, expected),
    );
    if let Some(serial) = app.toplevel_configure_serial.take() {
        xdg_surface.ack_configure(serial);
        let (w, h) = app.toplevel_size;
        let buffer = shm_buffer(&shm, &qh, w.max(1), h.max(1), 0xff3a_7bd5);
        surface.attach(Some(&buffer), 0, 0);
        xdg_surface.set_window_geometry(0, 0, w, h);
        if let Some(viewport) = &viewport {
            viewport.set_destination(w, h);
        }
        surface.damage_buffer(0, 0, w, h);
        surface.commit();
    }
    toplevel.unset_maximized();
    let ok = wait_for(&mut queue, &mut app, |a| {
        a.toplevel_configure_serial.is_some()
            && !a.toplevel_states.contains(&(xdg_toplevel::State::Maximized as u32))
    });
    checks.check(
        ok && app.toplevel_size == (logical_w, logical_h),
        "unmaximize",
        format!("restored to {:?}", app.toplevel_size),
    );
    if let Some(serial) = app.toplevel_configure_serial.take() {
        xdg_surface.ack_configure(serial);
        let buffer = shm_buffer(&shm, &qh, buffer_w, buffer_h, 0xff3a_7bd5);
        surface.attach(Some(&buffer), 0, 0);
        xdg_surface.set_window_geometry(0, 0, logical_w, logical_h);
        if let Some(viewport) = &viewport {
            viewport.set_destination(logical_w, logical_h);
        }
        surface.damage_buffer(0, 0, buffer_w, buffer_h);
        surface.commit();
    }

    if shell && let Some(manager) = bind::<ZwlrForeignToplevelManagerV1, _>(&globals, &qh, 3, 3, ()) {
        println!("\nDock (wlr-foreign-toplevel-management)");
        let ok = wait_for(&mut queue, &mut app, |a| {
            a.foreign_toplevels.iter().any(|t| t.done && t.title == TITLE && t.app_id == APP_ID)
        });
        let ours = app.foreign_toplevels.iter().find(|t| t.title == TITLE).cloned();
        checks.check(
            ok,
            "toplevel listed",
            format!(
                "{} toplevel(s); ours: {:?}",
                app.foreign_toplevels.len(),
                ours.as_ref().map(|t| (&t.title, &t.app_id, &t.states))
            ),
        );
        if let Some(handle) = ours.and_then(|t| t.handle) {
            handle.set_minimized();
            let ok = wait_for(&mut queue, &mut app, |a| {
                a.foreign_toplevels.iter().any(|t| {
                    t.title == TITLE
                        && t.states.contains(&(zwlr_foreign_toplevel_handle_v1::State::Minimized as u32))
                })
            });
            checks.check(ok, "minimize from dock", "state reports minimized");
            if let Some(seat) = &seat {
                handle.activate(seat);
                let ok = wait_for(&mut queue, &mut app, |a| {
                    a.foreign_toplevels.iter().any(|t| {
                        t.title == TITLE
                            && t.states.contains(&(zwlr_foreign_toplevel_handle_v1::State::Activated as u32))
                            && !t.states.contains(&(zwlr_foreign_toplevel_handle_v1::State::Minimized as u32))
                    })
                });
                checks.check(ok, "activate from dock", "window restored and activated");
            }
        }
        manager.stop();
    }

    // Clean up: closing must not crash the compositor.
    if let Some(decoration) = decoration {
        decoration.destroy();
    }
    toplevel.destroy();
    xdg_surface.destroy();
    surface.destroy();
    if let Some((surface, layer)) = panel {
        layer.destroy();
        surface.destroy();
    }
    let ok = queue.roundtrip(&mut app).is_ok();
    checks.check(ok && !app.closed, "teardown", "objects destroyed cleanly");

    finish(checks);
}

/// Decode a Wayland `array` argument of native-endian `u32`s (state lists).
fn decode_u32_array(bytes: &[u8]) -> Vec<u32> {
    bytes.as_chunks::<4>().0.iter().map(|c| u32::from_ne_bytes(*c)).collect()
}

fn finish(checks: Checks) -> ! {
    println!("\n{} passed, {} failed, {} warnings", checks.passed, checks.failed, checks.warnings);
    std::process::exit(if checks.failed == 0 { 0 } else { 1 });
}

// -------------------------------------------------------------------------
// Event handling
// -------------------------------------------------------------------------

impl Dispatch<WlRegistry, GlobalListContents> for App {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as wayland_client::Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlShm, ()> for App {
    fn event(
        state: &mut Self,
        _: &WlShm,
        event: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_shm::Event::Format { format: WEnum::Value(format) } = event {
            state.shm_formats.push(format as u32);
        }
    }
}

impl Dispatch<WlOutput, ()> for App {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_output::Event::Mode { width, height, .. } => state.output_mode = Some((width, height)),
            wl_output::Event::Scale { factor } => state.output_scale = Some(factor),
            wl_output::Event::Done => state.output_done = true,
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, ()> for App {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                state.xdg_output_logical = Some((width, height))
            }
            zxdg_output_v1::Event::Name { name } => state.xdg_output_name = Some(name),
            _ => {}
        }
    }
}

impl Dispatch<WlSurface, ()> for App {
    fn event(
        state: &mut Self,
        _: &WlSurface,
        event: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_surface::Event::Enter { .. } => state.entered_outputs += 1,
            wl_surface::Event::PreferredBufferScale { factor } => state.preferred_buffer_scale = Some(factor),
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, ()> for App {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.frames_done += 1;
        }
    }
}

impl Dispatch<XdgWmBase, ()> for App {
    fn event(
        _: &mut Self,
        wm_base: &XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, Role> for App {
    fn event(
        state: &mut Self,
        _: &XdgSurface,
        event: xdg_surface::Event,
        role: &Role,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            match role {
                Role::Toplevel => state.toplevel_configure_serial = Some(serial),
                Role::Popup => state.popup_configure_serial = Some(serial),
            }
        }
    }
}

impl Dispatch<XdgToplevel, ()> for App {
    fn event(
        state: &mut Self,
        _: &XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, states } => {
                state.toplevel_size = (width, height);
                state.toplevel_states = decode_u32_array(&states);
                state.toplevel_configures += 1;
            }
            xdg_toplevel::Event::ConfigureBounds { width, height } => {
                state.toplevel_bounds = Some((width, height))
            }
            xdg_toplevel::Event::WmCapabilities { capabilities } => {
                state.wm_capabilities = Some(decode_u32_array(&capabilities))
            }
            xdg_toplevel::Event::Close => state.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<XdgPopup, ()> for App {
    fn event(
        state: &mut Self,
        _: &XdgPopup,
        event: xdg_popup::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_popup::Event::Configure { x, y, width, height } => {
                state.popup_geometry = Some((x, y, width, height))
            }
            xdg_popup::Event::PopupDone => state.popup_done = true,
            _ => {}
        }
    }
}

impl Dispatch<ZxdgToplevelDecorationV1, ()> for App {
    fn event(
        state: &mut Self,
        _: &ZxdgToplevelDecorationV1,
        event: zxdg_toplevel_decoration_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_toplevel_decoration_v1::Event::Configure { mode } = event {
            state.decoration_mode = Some(mode);
        }
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for App {
    fn event(
        state: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            state.preferred_scale = Some(scale);
        }
    }
}

impl Dispatch<WlSeat, ()> for App {
    fn event(_: &mut Self, _: &WlSeat, _: wl_seat::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<WlKeyboard, ()> for App {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { .. } => state.keymap = true,
            wl_keyboard::Event::Enter { .. } => state.keyboard_entered = true,
            wl_keyboard::Event::Leave { .. } => state.keyboard_entered = false,
            _ => {}
        }
    }
}

impl Dispatch<ZxdgExportedV2, ()> for App {
    fn event(
        state: &mut Self,
        _: &ZxdgExportedV2,
        event: zxdg_exported_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_exported_v2::Event::Handle { handle } = event {
            state.exported_handle = Some(handle);
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for App {
    fn event(
        state: &mut Self,
        _: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                state.layer_configure = Some((serial, width, height))
            }
            zwlr_layer_surface_v1::Event::Closed => state.layer_closed = true,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for App {
    fn event(
        state: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } = event {
            state.foreign_toplevels.push(ForeignToplevel { handle: Some(toplevel), ..Default::default() });
        }
    }

    wayland_client::event_created_child!(App, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for App {
    fn event(
        state: &mut Self,
        handle: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(entry) = state.foreign_toplevels.iter_mut().find(|t| t.handle.as_ref() == Some(handle))
        else {
            return;
        };
        match event {
            zwlr_foreign_toplevel_handle_v1::Event::Title { title } => entry.title = title,
            zwlr_foreign_toplevel_handle_v1::Event::AppId { app_id } => entry.app_id = app_id,
            zwlr_foreign_toplevel_handle_v1::Event::State { state } => {
                entry.states = decode_u32_array(&state)
            }
            zwlr_foreign_toplevel_handle_v1::Event::Done => entry.done = true,
            zwlr_foreign_toplevel_handle_v1::Event::Closed => entry.done = false,
            _ => {}
        }
    }
}

delegate_noop!(App: WlCompositor);
delegate_noop!(App: ignore WlShmPool);
delegate_noop!(App: ignore WlBuffer);
delegate_noop!(App: XdgPositioner);
delegate_noop!(App: ZxdgDecorationManagerV1);
delegate_noop!(App: ExtBackgroundEffectSurfaceV1);
delegate_noop!(App: WlRegion);

impl Dispatch<ExtBackgroundEffectManagerV1, ()> for App {
    fn event(
        app: &mut Self,
        _: &ExtBackgroundEffectManagerV1,
        event: ext_background_effect_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_background_effect_manager_v1::Event::Capabilities { flags } = event {
            app.blur_capabilities = Some(match flags {
                WEnum::Value(v) => v.bits(),
                WEnum::Unknown(v) => v,
            });
        }
    }
}
delegate_noop!(App: WpFractionalScaleManagerV1);
delegate_noop!(App: WpViewporter);
delegate_noop!(App: WpViewport);
delegate_noop!(App: ZxdgExporterV2);
delegate_noop!(App: ZxdgOutputManagerV1);
delegate_noop!(App: ZwlrLayerShellV1);
