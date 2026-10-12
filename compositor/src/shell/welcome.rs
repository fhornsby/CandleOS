//! The welcome screen a session starts on, as on Windows: the user's
//! wallpaper (blurred, like the lock screen), their initial and name, and a
//! spinning circle with "Welcome", until the desktop is drawn behind it
//! (see `animation::Cover`). Then it gives way to the desktop.
//!
//! The wallpaper is decoded on a thread of its own; until it is, the screen
//! is the lock screen's dark backdrop.

use std::{
    collections::HashMap,
    ffi::CStr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Instant,
};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            ImportMem, Renderer, Texture,
            element::{
                Kind,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
            },
        },
    },
    output::Output,
    utils::{Logical, Physical, Point, Rectangle, Scale, Size, Transform},
};
use tiny_skia::{
    Color, FillRule, FilterQuality, LineCap, Paint, PathBuilder, Pixmap, PixmapPaint, Stroke,
    Transform as SkTransform,
};
use tracing::{debug, warn};

use super::decorations::{Label, draw_label};

static DEFAULT_WALLPAPER: &[u8] = include_bytes!("../../../resources/wallpapers/oriel-default.jpg");
const DEFAULT_NAME: &str = "oriel-default.jpg";
const AVATAR: f32 = 112.0;
const SPINNER: f32 = 26.0;
/// One turn of the spinner, in seconds.
const TURN: f32 = 1.1;

pub struct Welcome {
    name: String,
    /// The blurred wallpaper, once decoded.
    background: Arc<Mutex<Option<Pixmap>>>,
    /// The screen without the spinner, by output.
    cache: HashMap<String, (Key, MemoryRenderBuffer)>,
    spinner: Option<(i32, MemoryRenderBuffer)>,
    started: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Key {
    size: (i32, i32),
    scale_milli: i32,
    background: bool,
}

impl Welcome {
    /// For the user running the compositor; starts decoding their wallpaper.
    pub fn new() -> Self {
        let background = Arc::new(Mutex::new(None));
        let slot = background.clone();
        let spawned = std::thread::Builder::new().name("welcome".into()).spawn(move || {
            if let Some(pixmap) = blurred_wallpaper() {
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(pixmap);
            }
        });
        if let Err(err) = spawned {
            warn!("Welcome screen: no wallpaper: {err}");
        }
        Self { name: user_name(), background, cache: HashMap::new(), spinner: None, started: Instant::now() }
    }

    /// The screen (below) and its spinner (above), at `alpha`, for `output`.
    pub fn elements<R>(
        &mut self,
        renderer: &mut R,
        output: &Output,
        size: Size<i32, Logical>,
        scale: Scale<f64>,
        alpha: f32,
    ) -> Vec<MemoryRenderBufferRenderElement<R>>
    where
        R: Renderer + ImportMem,
        R::TextureId: Clone + Texture + Send + 'static,
    {
        let physical = size.to_physical_precise_round(scale);
        let background = self.background.lock().unwrap_or_else(|e| e.into_inner());
        let key = Key {
            size: (physical.w, physical.h),
            scale_milli: (scale.x * 1000.0).round() as i32,
            background: background.is_some(),
        };
        let name = output.name();
        if self.cache.get(&name).is_none_or(|(k, _)| *k != key) {
            let pixmap = draw_screen(&self.name, background.as_ref(), physical, scale.x as f32);
            let buffer = MemoryRenderBuffer::from_slice(
                pixmap.data(),
                Fourcc::Abgr8888,
                key.size,
                1,
                Transform::Normal,
                None,
            );
            self.cache.insert(name.clone(), (key, buffer));
        }
        drop(background);

        // The spinner, turned to where it is now.
        let px = (SPINNER * scale.x as f32).ceil() as i32;
        let angle = (self.started.elapsed().as_secs_f32() / TURN).fract() * 360.0;
        let pixmap = draw_spinner(px, scale.x as f32, angle);
        let spinner = MemoryRenderBuffer::from_slice(
            pixmap.data(),
            Fourcc::Abgr8888,
            (px, px),
            1,
            Transform::Normal,
            None,
        );
        self.spinner = Some((px, spinner));

        let mut elements = Vec::new();
        let (spinner_x, spinner_y) = spinner_origin(size);
        if let Some((px, buffer)) = &self.spinner
            && let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                Point::<f64, Logical>::from((spinner_x as f64, spinner_y as f64)).to_physical(scale),
                buffer,
                Some(alpha),
                Some(Rectangle::from_size(Size::from((*px as f64, *px as f64)))),
                Some(Size::from((SPINNER.round() as i32, SPINNER.round() as i32))),
                Kind::Unspecified,
            )
        {
            elements.push(element);
        }
        if let Some((key, buffer)) = self.cache.get(&name)
            && let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                Point::<f64, Physical>::from((0.0, 0.0)),
                buffer,
                Some(alpha),
                Some(Rectangle::from_size(Size::from((key.size.0 as f64, key.size.1 as f64)))),
                Some(size),
                Kind::Unspecified,
            )
        {
            elements.push(element);
        }
        elements
    }
}

/// Where things go, in logical pixels: centred, the avatar above the name,
/// the spinner and "Welcome" below. The login screen's welcome
/// (`shell/src/lock.rs`) lays out the same.
fn avatar_centre(size: Size<i32, Logical>) -> (f32, f32) {
    (size.w as f32 / 2.0, size.h as f32 / 2.0 - 70.0)
}

/// The spinner's top-left, left of the centred "Welcome".
fn spinner_origin(size: Size<i32, Logical>) -> (f32, f32) {
    let (cx, cy) = avatar_centre(size);
    (cx - 54.0, cy + AVATAR / 2.0 + 74.0 - SPINNER / 2.0)
}

fn draw_screen(name: &str, background: Option<&Pixmap>, size: Size<i32, Physical>, scale: f32) -> Pixmap {
    let mut pixmap = Pixmap::new(size.w.max(1) as u32, size.h.max(1) as u32).expect("non-empty screen");
    // The lock screen's backdrop, behind the wallpaper.
    pixmap.fill(Color::from_rgba8(0x1c, 0x1f, 0x24, 0xff));
    if let Some(background) = background {
        // Cover the screen, cropping what sticks out.
        let fit = (size.w as f32 / background.width() as f32).max(size.h as f32 / background.height() as f32);
        let dx = (size.w as f32 - background.width() as f32 * fit) / 2.0;
        let dy = (size.h as f32 - background.height() as f32 * fit) / 2.0;
        pixmap.draw_pixmap(
            0,
            0,
            background.as_ref(),
            &PixmapPaint { quality: FilterQuality::Bilinear, ..PixmapPaint::default() },
            SkTransform::from_row(fit, 0.0, 0.0, fit, dx, dy),
            None,
        );
    }
    // The lock screen's shade, so white text reads on any picture.
    let mut shade = Paint::default();
    shade.set_color(Color::from_rgba8(0, 0, 0, 46));
    if let Some(rect) = tiny_skia::Rect::from_xywh(0.0, 0.0, size.w as f32, size.h as f32) {
        pixmap.fill_rect(rect, &shade, SkTransform::identity(), None);
    }

    let logical =
        Size::<i32, Logical>::from(((size.w as f32 / scale) as i32, (size.h as f32 / scale) as i32));
    let (cx, cy) = avatar_centre(logical);
    let s = SkTransform::from_scale(scale, scale);
    let mut paint = Paint { anti_alias: true, ..Paint::default() };
    paint.set_color(Color::from_rgba8(0xff, 0xff, 0xff, 71));
    if let Some(circle) = PathBuilder::from_circle(cx, cy, AVATAR / 2.0) {
        pixmap.fill_path(&circle, &paint, FillRule::Winding, s, None);
    }
    let initial = name.chars().find(|c| c.is_alphanumeric()).unwrap_or('?').to_uppercase().to_string();
    let white = Color::WHITE;
    let soft = Color::from_rgba8(0xff, 0xff, 0xff, 0xd9);
    for (text, size, weight, color, x, y, centered) in [
        (initial.as_str(), AVATAR * 0.42, cosmic_text::Weight::SEMIBOLD, white, cx, cy, true),
        (name, 24.0, cosmic_text::Weight::SEMIBOLD, white, cx, cy + AVATAR / 2.0 + 30.0, true),
        (
            "Welcome",
            17.0,
            cosmic_text::Weight::NORMAL,
            soft,
            cx - 54.0 + SPINNER + 12.0,
            cy + AVATAR / 2.0 + 74.0,
            false,
        ),
    ] {
        draw_label(
            &mut pixmap,
            scale,
            &Label { text, size, weight, color, max_width: 480.0, x, center_y: y, centered },
        );
    }
    pixmap
}

/// A three-quarter ring, turned by `angle` degrees.
fn draw_spinner(px: i32, scale: f32, angle: f32) -> Pixmap {
    let mut pixmap = Pixmap::new(px.max(1) as u32, px.max(1) as u32).expect("non-empty spinner");
    let r = SPINNER / 2.0 - 2.0;
    let c = SPINNER / 2.0;
    let mut path = PathBuilder::new();
    let steps = 40;
    for i in 0..=steps {
        let a = (angle + 270.0 * i as f32 / steps as f32).to_radians();
        let (x, y) = (c + r * a.cos(), c + r * a.sin());
        if i == 0 {
            path.move_to(x, y);
        } else {
            path.line_to(x, y);
        }
    }
    if let Some(path) = path.finish() {
        let mut paint = Paint { anti_alias: true, ..Paint::default() };
        paint.set_color(Color::WHITE);
        let stroke = Stroke { width: 3.0, line_cap: LineCap::Round, ..Stroke::default() };
        pixmap.stroke_path(&path, &paint, &stroke, SkTransform::from_scale(scale, scale), None);
    }
    pixmap
}

/// The wallpaper the shell shows (`settings.toml`, else `shell.toml`, else
/// the default), small and blurred like the lock screen's.
fn blurred_wallpaper() -> Option<Pixmap> {
    let started = Instant::now();
    let decoded = match configured_wallpaper() {
        Some(path) => {
            image::open(&path).inspect_err(|err| warn!(path = %path.display(), "Welcome screen: {err}")).ok()
        }
        None => None,
    }
    .or_else(|| {
        default_wallpaper()
            .and_then(|path| image::open(path).ok())
            .or_else(|| image::load_from_memory(DEFAULT_WALLPAPER).ok())
    })?;
    let small = decoded.resize(480, 480, image::imageops::FilterType::Triangle).to_rgba8();
    let blurred = image::imageops::fast_blur(&small, 10.0);
    let (width, height) = blurred.dimensions();
    let mut pixmap = Pixmap::new(width, height)?;
    // Opaque, so already premultiplied.
    pixmap.data_mut().copy_from_slice(blurred.as_raw());
    debug!(elapsed = ?started.elapsed(), "Welcome screen wallpaper ready");
    Some(pixmap)
}

fn configured_wallpaper() -> Option<PathBuf> {
    let dir = crate::config::Config::default_path()?.parent()?.to_owned();
    ["settings.toml", "shell.toml"].iter().find_map(|file| {
        let text = std::fs::read_to_string(dir.join(file)).ok()?;
        let table: toml::Table = text.parse().ok()?;
        let path = PathBuf::from(table.get("wallpaper")?.as_str()?);
        path.exists().then_some(path)
    })
}

fn default_wallpaper() -> Option<PathBuf> {
    let dirs = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    dirs.split(':')
        .map(|dir| PathBuf::from(dir).join("backgrounds/oriel").join(DEFAULT_NAME))
        .find(|p| p.exists())
}

/// The user's full name, else their login.
fn user_name() -> String {
    // SAFETY: getpwuid returns a pointer into static storage or null; the
    // strings are copied out before any other passwd call.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() {
            let gecos = (*pw).pw_gecos;
            if !gecos.is_null() {
                let gecos = CStr::from_ptr(gecos).to_string_lossy();
                if let Some(full) = gecos.split(',').next().filter(|s| !s.trim().is_empty()) {
                    return full.trim().to_owned();
                }
            }
            if !(*pw).pw_name.is_null() {
                return CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned();
            }
        }
    }
    std::env::var("USER").unwrap_or_else(|_| "User".into())
}
