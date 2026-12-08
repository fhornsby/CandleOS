//! Small helpers shared across the compositor.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    os::unix::{fs::PermissionsExt, process::CommandExt},
    process::{Command, Stdio},
};

use smithay::{
    output::Output,
    reexports::wayland_server::{Client, protocol::wl_surface::WlSurface},
    utils::{Logical, Point, Rectangle, Size},
    wayland::{
        compositor::{SurfaceData, send_surface_state},
        fractional_scale::with_fractional_scale,
    },
};
use tracing::{debug, warn};

use crate::state::ClientState;

/// Environment shared with every child process the compositor spawns.
#[derive(Debug, Clone, Default)]
pub struct SpawnEnv {
    pub vars: BTreeMap<String, OsString>,
}

/// Terminals the `terminal` key binding tries, in order: the system's
/// choice first (xdg-terminal-exec reads `xdg-terminals.list`;
/// x-terminal-emulator is Debian's alternative), then ones we know.
pub const TERMINALS: &[&str] =
    &["xdg-terminal-exec", "x-terminal-emulator", "candle-terminal", "alacritty", "foot", "xterm"];

/// The first of [`TERMINALS`] found on the children's `PATH`.
pub fn find_terminal(env: &SpawnEnv) -> Option<&'static str> {
    let path = env.vars.get("PATH").cloned().or_else(|| std::env::var_os("PATH"))?;
    TERMINALS.iter().copied().find(|name| {
        std::env::split_paths(&path).any(|dir| {
            let candidate = dir.join(name);
            candidate.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
    })
}

/// Whether a process is still running (a pid we may not signal counts).
pub fn process_exists(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) }
}

/// A process's arguments, each followed by a NUL, as Linux's
/// `/proc/<pid>/cmdline` has them.
#[cfg(not(target_os = "freebsd"))]
pub fn process_cmdline(pid: i32) -> Option<Vec<u8>> {
    std::fs::read(format!("/proc/{pid}/cmdline")).ok()
}

/// A process's arguments, each followed by a NUL. FreeBSD has no `/proc`
/// unless procfs is mounted; the `kern.proc.args` sysctl has the same.
#[cfg(target_os = "freebsd")]
pub fn process_cmdline(pid: i32) -> Option<Vec<u8>> {
    let mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ARGS, pid];
    let mut len: libc::size_t = 0;
    // SAFETY: the first call only reads the size; the second writes at most
    // `len` bytes into a buffer of that size.
    unsafe {
        if libc::sysctl(mib.as_ptr(), 4, std::ptr::null_mut(), &mut len, std::ptr::null(), 0) != 0 {
            return None;
        }
        let mut args = vec![0u8; len];
        if libc::sysctl(mib.as_ptr(), 4, args.as_mut_ptr().cast(), &mut len, std::ptr::null(), 0) != 0 {
            return None;
        }
        args.truncate(len);
        Some(args)
    }
}

/// Spawn a command detached from the compositor.
///
/// The child gets its own session so it survives a compositor restart only if
/// it wants to, and so terminal job control signals aimed at the compositor
/// never reach it. A short-lived reaper thread collects the exit status to
/// avoid zombies.
pub fn spawn(command: &[String], env: &SpawnEnv) {
    let Some((program, args)) = command.split_first() else {
        warn!("Refusing to spawn an empty command");
        return;
    };

    let mut cmd = Command::new(program);
    cmd.args(args)
        .envs(env.vars.iter())
        .stdin(Stdio::null())
        // Undo anything a parent process manager might have set on us.
        .env_remove("RUST_BACKTRACE")
        .env_remove("RUST_LIB_BACKTRACE");

    // SAFETY: `setsid` and resetting the signal mask are async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::pthread_sigmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
            Ok(())
        });
    }

    match cmd.spawn() {
        Ok(mut child) => {
            debug!(?command, pid = child.id(), "Spawned process");
            let name = program.clone();
            let _ = std::thread::Builder::new().name(format!("reaper {name}")).spawn(move || {
                let _ = child.wait();
            });
        }
        Err(err) => warn!(?command, "Failed to spawn: {err}"),
    }
}

/// Whether the client may use privileged protocols (layer-shell, session
/// lock, input injection, foreign toplevel management, ...).
///
/// Sandboxed clients connect through a `wp_security_context_v1` socket and
/// are denied. Xwayland is trusted: it is spawned by us.
pub fn is_privileged_client(client: &Client) -> bool {
    client.get_data::<ClientState>().is_none_or(|data| data.security_context.is_none())
}

/// Logical size of an output's current mode, after scale and transform.
pub fn output_logical_size(output: &Output) -> Size<i32, Logical> {
    let Some(mode) = output.current_mode() else {
        return Size::default();
    };
    output
        .current_transform()
        .transform_size(mode.size)
        .to_f64()
        .to_logical(output.current_scale().fractional_scale())
        .to_i32_round()
}

/// Center a rectangle of `size` inside `area`, clamped so it starts inside it.
pub fn center_in(area: Rectangle<i32, Logical>, size: Size<i32, Logical>) -> Point<i32, Logical> {
    let x = area.loc.x + ((area.size.w - size.w) / 2).max(0);
    let y = area.loc.y + ((area.size.h - size.h) / 2).max(0);
    Point::from((x, y))
}

/// Push the output's preferred scale and transform to a surface:
/// `wp_fractional_scale_v1.preferred_scale` and, for `wl_compositor` v6
/// clients, `wl_surface.preferred_buffer_scale`/`preferred_buffer_transform`.
pub fn send_scale_transform_to(surface: &WlSurface, states: &SurfaceData, output: &Output) {
    let scale = output.current_scale();
    let transform = output.current_transform();
    send_surface_state(surface, states, scale.integer_scale(), transform);
    with_fractional_scale(states, |fractional| {
        fractional.set_preferred_scale(scale.fractional_scale());
    });
}

/// Pick a sensible default scale from the physical size of a panel, following
/// the same buckets as other desktops: ~96 DPI is 1.0, and HiDPI laptop panels
/// end up at 1.5–2.0. Scales are rounded to multiples of 1/120 so they are
/// exactly representable in `wp_fractional_scale_v1`.
pub fn guess_scale(
    mode_size: Size<i32, smithay::utils::Physical>,
    physical_mm: Size<i32, smithay::utils::Raw>,
) -> f64 {
    if physical_mm.w <= 0 || physical_mm.h <= 0 {
        return 1.0;
    }
    // Projectors and TVs report bogus sizes (often the aspect ratio in cm).
    if physical_mm.w < 100 || physical_mm.h < 60 {
        return 1.0;
    }
    let dpi = mode_size.w as f64 / (physical_mm.w as f64 / 25.4);
    let scale = if dpi < 140.0 {
        1.0
    } else if dpi < 180.0 {
        1.25
    } else if dpi < 220.0 {
        1.5
    } else if dpi < 270.0 {
        1.75
    } else {
        2.0
    };
    round_scale(scale)
}

pub fn round_scale(scale: f64) -> f64 {
    (scale * 120.0).round() / 120.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_lookup() {
        let dir = std::env::temp_dir().join(format!("candle-terminals-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let add = |name: &str, mode: u32| {
            let path = dir.join(name);
            std::fs::write(&path, "").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let mut env = SpawnEnv::default();
        env.vars.insert("PATH".into(), dir.clone().into());
        assert_eq!(find_terminal(&env), None);
        add("xterm", 0o755);
        add("alacritty", 0o644); // not executable
        assert_eq!(find_terminal(&env), Some("xterm"));
        add("foot", 0o755);
        assert_eq!(find_terminal(&env), Some("foot"));
        add("alacritty", 0o755);
        assert_eq!(find_terminal(&env), Some("alacritty"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scale_guessing() {
        // 24" 1080p desktop monitor.
        assert_eq!(guess_scale((1920, 1080).into(), (527, 296).into()), 1.0);
        // 13" 2560x1600 laptop panel (~227 DPI).
        assert_eq!(guess_scale((2560, 1600).into(), (286, 179).into()), 1.75);
        // Bogus EDID.
        assert_eq!(guess_scale((3840, 2160).into(), (16, 9).into()), 1.0);
        assert_eq!(guess_scale((3840, 2160).into(), (0, 0).into()), 1.0);
    }

    #[test]
    fn processes() {
        let me = std::process::id();
        assert!(process_exists(me));
        assert!(!process_exists(i32::MAX as u32));
        let cmdline = process_cmdline(me as i32).expect("own command line");
        let program = cmdline.split(|b| *b == 0).next().unwrap();
        let exe = std::env::current_exe().unwrap();
        let name = exe.file_name().unwrap().as_encoded_bytes();
        assert!(program.ends_with(name), "{:?}", String::from_utf8_lossy(program));
        assert_eq!(cmdline.last(), Some(&0));
    }

    #[test]
    fn centering() {
        let area = Rectangle::new((100, 50).into(), (1000, 800).into());
        assert_eq!(center_in(area, (200, 100).into()), Point::from((500, 400)));
        // Larger than the area: pinned to the top-left corner.
        assert_eq!(center_in(area, (2000, 2000).into()), Point::from((100, 50)));
    }
}
