//! Screenshots: the Print key (whole output) and Alt+Print (focused window).
//!
//! The output is rendered once more into an offscreen buffer (without the
//! cursor) and read back. Encoding and saving run on a thread; the PNG is
//! saved to `~/Pictures/Screenshots`, put on the clipboard (like Windows'
//! PrtSc) and announced with a notification.

use std::{
    collections::HashMap,
    ffi::CStr,
    fs::File,
    io::Write,
    os::fd::{AsRawFd, OwnedFd},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, anyhow};
use smithay::{
    backend::{
        allocator::{Fourcc, dmabuf::Dmabuf},
        renderer::{
            Bind, ExportMem, Offscreen, Texture,
            damage::OutputDamageTracker,
            element::{AsRenderElements, surface::WaylandSurfaceRenderElement},
        },
    },
    desktop::Window,
    output::Output,
    reexports::calloop::{
        LoopHandle,
        channel::{self, Sender},
    },
    utils::{Physical, Point, Rectangle, Scale, Size, Transform},
    wayland::selection::data_device::set_data_device_selection,
};
use tracing::{info, warn};

use crate::{
    handlers::seat::SelectionData,
    render::{CLEAR_COLOR, CandleRenderer, OutputRenderElement, output_elements},
    shell::decorations,
    state::{Candle, State},
};

pub const MIME: &str = "image/png";

/// Pixels read back from an output, RGBA, top row first.
pub struct Capture {
    pub size: Size<i32, Physical>,
    pub rgba: Vec<u8>,
}

impl Capture {
    /// The part inside `rect`, clamped to the capture.
    fn crop(self, rect: Rectangle<i32, Physical>) -> Option<Self> {
        let rect = rect.intersection(Rectangle::from_size(self.size))?;
        let stride = self.size.w as usize * 4;
        let mut rgba = Vec::with_capacity(rect.size.w as usize * rect.size.h as usize * 4);
        for y in rect.loc.y..rect.loc.y + rect.size.h {
            let start = y as usize * stride + rect.loc.x as usize * 4;
            rgba.extend_from_slice(&self.rgba[start..start + rect.size.w as usize * 4]);
        }
        Some(Self { size: rect.size, rgba })
    }
}

/// What to capture.
pub enum Target<'a> {
    /// An output the way it is on screen, with or without the cursor.
    Output { output: &'a Output, cursor: bool },
    /// A window by itself (without its title bar or anything over it), at
    /// `scale`.
    Window { window: &'a Window, scale: f64 },
}

impl Target<'_> {
    /// The size of the capture, in pixels.
    pub fn size(&self) -> Option<Size<i32, Physical>> {
        match self {
            // Upright, whatever the panel's rotation.
            Target::Output { output, .. } => {
                Some(output.current_transform().transform_size(output.current_mode()?.size))
            }
            Target::Window { window, scale } => {
                let size = window.geometry().size.to_physical_precise_round(*scale);
                (size.w > 0 && size.h > 0).then_some(size)
            }
        }
    }
}

/// What to draw for `target`, and at what scale.
fn target_elements<R>(
    renderer: &mut R,
    candle: &mut Candle,
    target: &Target,
) -> (Vec<OutputRenderElement<R>>, f64)
where
    R: CandleRenderer,
    R::TextureId: Clone + Texture + Send + 'static,
{
    match target {
        Target::Output { output, cursor } => {
            (output_elements(candle, renderer, output, *cursor), output.current_scale().fractional_scale())
        }
        Target::Window { window, scale } => {
            let scale = Scale::from(*scale);
            let origin = (Point::from((0, 0)) - window.geometry().loc).to_physical_precise_round(scale);
            let elements: Vec<WaylandSurfaceRenderElement<R>> =
                AsRenderElements::<R>::render_elements(*window, renderer, origin, scale, 1.0);
            (elements.into_iter().map(OutputRenderElement::Surface).collect(), scale.x)
        }
    }
}

/// Render `target` straight into a GPU buffer of its size (screen sharing),
/// and wait until the GPU is done with it.
pub fn render_to_dmabuf<R>(
    renderer: &mut R,
    candle: &mut Candle,
    target: &Target,
    dmabuf: &mut Dmabuf,
) -> anyhow::Result<()>
where
    R: CandleRenderer + Bind<Dmabuf>,
    R::TextureId: Clone + Texture + Send + 'static,
{
    let size = target.size().context("nothing to capture")?;
    let (elements, scale) = target_elements(renderer, candle, target);
    let mut framebuffer = renderer.bind(dmabuf).map_err(|e| anyhow!("binding: {e}"))?;
    let mut tracker = OutputDamageTracker::new(size, scale, Transform::Normal);
    let result = tracker
        .render_output(renderer, &mut framebuffer, 0, &elements, CLEAR_COLOR)
        .map_err(|e| anyhow!("rendering: {e:?}"))?;
    result.sync.wait().map_err(|_| anyhow!("interrupted waiting for the GPU"))?;
    Ok(())
}

/// Render `target` and read it back.
pub fn capture<R, T>(renderer: &mut R, candle: &mut Candle, target: &Target) -> anyhow::Result<Capture>
where
    R: CandleRenderer + Offscreen<T> + Bind<T> + ExportMem,
    R::TextureId: Clone + Texture + Send + 'static,
{
    let size = target.size().context("nothing to capture")?;
    let buffer_size = size.to_logical(1).to_buffer(1, Transform::Normal);
    let (elements, scale) = target_elements(renderer, candle, target);
    let mut buffer =
        renderer.create_buffer(Fourcc::Abgr8888, buffer_size).map_err(|e| anyhow!("allocating: {e}"))?;
    let mut framebuffer = renderer.bind(&mut buffer).map_err(|e| anyhow!("binding: {e}"))?;
    let mut tracker = OutputDamageTracker::new(size, scale, Transform::Normal);
    tracker
        .render_output(renderer, &mut framebuffer, 0, &elements, CLEAR_COLOR)
        .map_err(|e| anyhow!("rendering: {e:?}"))?;
    let mapping = renderer
        .copy_framebuffer(&framebuffer, Rectangle::from_size(buffer_size), Fourcc::Abgr8888)
        .map_err(|e| anyhow!("reading back: {e}"))?;
    let pixels = renderer.map_texture(&mapping).map_err(|e| anyhow!("mapping: {e}"))?;
    let mut rgba = pixels.to_vec();
    // Some renderers leave alpha undefined on opaque targets.
    for px in rgba.chunks_mut(4) {
        px[3] = 255;
    }
    Ok(Capture { size, rgba })
}

/// Channel through which the saving thread hands the PNG back for the
/// clipboard.
pub fn clipboard_channel(loop_handle: &LoopHandle<'static, State>) -> anyhow::Result<Sender<Arc<Vec<u8>>>> {
    let (tx, rx) = channel::channel::<Arc<Vec<u8>>>();
    loop_handle
        .insert_source(rx, |event, _, state| {
            if let channel::Event::Msg(png) = event {
                let candle = &mut state.candle;
                set_data_device_selection(
                    &candle.display_handle,
                    &candle.seat,
                    vec![MIME.to_owned()],
                    SelectionData::Png(png),
                );
                // Smithay does not report compositor selections; tell
                // Xwayland ourselves so X11 apps can paste too.
                candle.xwayland.new_selection(
                    smithay::wayland::selection::SelectionTarget::Clipboard,
                    Some(vec![MIME.to_owned()]),
                );
            }
        })
        .map_err(|e| anyhow!("registering the screenshot channel: {e}"))?;
    Ok(tx)
}

/// Write a compositor-owned selection to a client.
pub fn send(png: Arc<Vec<u8>>, fd: OwnedFd) {
    std::thread::spawn(move || {
        // Xwayland hands us a non-blocking pipe; this thread may block.
        // SAFETY: fcntl on a descriptor we own.
        unsafe {
            let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK);
            }
        }
        if let Err(err) = File::from(fd).write_all(&png) {
            // The reader went away; nothing to do.
            warn!("Failed to send the clipboard image: {err}");
        }
    });
}

/// Take a screenshot of the output under the pointer, or of the focused
/// window when `window` is set.
pub fn take(state: &mut State, window: bool) {
    let candle = &mut state.candle;
    let target = if window {
        let Some(window) = candle.focused_window.clone() else {
            return;
        };
        let Some(output) = candle.space.outputs_for_element(&window).into_iter().next() else {
            return;
        };
        Some((window, output))
    } else {
        None
    };
    let output = match &target {
        Some((_, output)) => output.clone(),
        None => {
            let pointer = candle.pointer.current_location();
            match candle.space.output_under(pointer).next().or_else(|| candle.space.outputs().next()) {
                Some(output) => output.clone(),
                None => return,
            }
        }
    };
    let capture =
        match state.backend.capture(&mut state.candle, &Target::Output { output: &output, cursor: false }) {
            Ok(capture) => capture,
            Err(err) => {
                warn!("Screenshot failed: {err:#}");
                return;
            }
        };
    let candle = &mut state.candle;
    let capture = match &target {
        Some((window, _)) => {
            let Some(rect) = window_rect(candle, window, &output) else {
                return;
            };
            match capture.crop(rect) {
                Some(capture) => capture,
                None => return,
            }
        }
        None => capture,
    };
    let clipboard = candle.screenshot_clipboard.clone();
    std::thread::spawn(move || {
        if let Err(err) = save(capture, clipboard) {
            warn!("Failed to save the screenshot: {err:#}");
        }
    });
}

/// The window with its title bar, in the output's physical pixels.
fn window_rect(candle: &Candle, window: &Window, output: &Output) -> Option<Rectangle<i32, Physical>> {
    let output_geo = candle.space.output_geometry(output)?;
    let mut frame = decorations::frame_geometry(candle, window)?;
    frame.loc -= output_geo.loc;
    Some(frame.to_physical_precise_round(output.current_scale().fractional_scale()))
}

fn save(capture: Capture, clipboard: Sender<Arc<Vec<u8>>>) -> anyhow::Result<()> {
    let png = Arc::new(encode(&capture)?);
    let _ = clipboard.send(png.clone());
    let path = write(&png)?;
    notify(&path);
    Ok(())
}

/// A screenshot of the screen under the pointer for an app, through the
/// portal: saved like the Print key's, but not copied or announced (the app
/// shows it). The path goes to `reply`.
pub fn take_for_portal(state: &mut State, reply: std::sync::mpsc::Sender<Result<PathBuf, String>>) {
    let candle = &mut state.candle;
    let pointer = candle.pointer.current_location();
    let Some(output) =
        candle.space.output_under(pointer).next().or_else(|| candle.space.outputs().next()).cloned()
    else {
        let _ = reply.send(Err("no screen".into()));
        return;
    };
    let capture =
        match state.backend.capture(&mut state.candle, &Target::Output { output: &output, cursor: false }) {
            Ok(capture) => capture,
            Err(err) => {
                let _ = reply.send(Err(format!("{err:#}")));
                return;
            }
        };
    std::thread::spawn(move || {
        let saved = encode(&capture).and_then(|png| write(&png)).map_err(|err| format!("{err:#}"));
        let _ = reply.send(saved);
    });
}

fn encode(capture: &Capture) -> anyhow::Result<Vec<u8>> {
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, capture.size.w as u32, capture.size.h as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    encoder.write_header()?.write_image_data(&capture.rgba)?;
    Ok(png)
}

/// Save to `~/Pictures/Screenshots`.
fn write(png: &[u8]) -> anyhow::Result<PathBuf> {
    let dir = pictures_dir().join("Screenshots");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(format!("Screenshot {}.png", timestamp()));
    std::fs::write(&path, png).with_context(|| format!("writing {}", path.display()))?;
    info!(path = %path.display(), "Saved screenshot");
    Ok(path)
}

/// `XDG_PICTURES_DIR` from `user-dirs.dirs`, else `~/Pictures`.
fn pictures_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"));
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    std::fs::read_to_string(config.join("user-dirs.dirs"))
        .ok()
        .and_then(|dirs| user_dir(&dirs, "XDG_PICTURES_DIR", &home))
        .unwrap_or_else(|| home.join("Pictures"))
}

fn user_dir(dirs: &str, key: &str, home: &Path) -> Option<PathBuf> {
    let value = dirs.lines().find_map(|l| l.trim().strip_prefix(key)?.trim_start().strip_prefix('='))?;
    let value = value.trim().trim_matches('"');
    let path = match value.strip_prefix("$HOME") {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None => PathBuf::from(value),
    };
    // A dir set to $HOME itself means "disabled".
    (path.is_absolute() && path != home).then_some(path)
}

/// Local time as `YYYY-MM-DD HH-MM-SS`.
fn timestamp() -> String {
    // SAFETY: localtime_r only writes the struct we pass; `time` is valid.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            return now.to_string();
        }
        let mut buf = [0u8; 32];
        let n = libc::strftime(buf.as_mut_ptr().cast(), buf.len(), c"%Y-%m-%d %H-%M-%S".as_ptr(), &tm);
        CStr::from_bytes_until_nul(&buf[..=n]).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    }
}

/// Announce the screenshot through the notification daemon (the shell).
fn notify(path: &Path) {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            warn!("Screenshot notification: {err}");
            return;
        }
    };
    let path = path.to_string_lossy().into_owned();
    let result: zbus::Result<()> = runtime.block_on(async {
        let connection = zbus::Connection::session().await?;
        let mut hints: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::new();
        hints.insert("image-path", path.as_str().into());
        hints.insert("transient", true.into());
        let body = "Copied to the clipboard and saved to Pictures/Screenshots.";
        connection
            .call_method(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"),
                "Notify",
                &("Screenshot", 0u32, "", "Screenshot taken", body, Vec::<&str>::new(), hints, 4000i32),
            )
            .await?;
        Ok(())
    });
    if let Err(err) = result {
        warn!("Screenshot notification: {err}");
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::user_dir;

    #[test]
    fn user_dirs() {
        let home = Path::new("/home/a");
        let dirs = "# comment\nXDG_PICTURES_DIR=\"$HOME/Bilder\"\nXDG_MUSIC_DIR=\"$HOME/\"\n";
        assert_eq!(user_dir(dirs, "XDG_PICTURES_DIR", home), Some(home.join("Bilder")));
        assert_eq!(user_dir(dirs, "XDG_MUSIC_DIR", home), None);
        assert_eq!(user_dir(dirs, "XDG_VIDEOS_DIR", home), None);
    }
}
