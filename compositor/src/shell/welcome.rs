//! The welcome screen, as on Windows 11: the wallpaper (blurred and shaded,
//! exactly as behind the login and lock screens) with a spinning circle and
//! "Welcome", over every screen while a session starts and until its
//! desktop is drawn behind it (see `animation::Cover`); then it gives way to
//! the desktop.
//!
//! The login screen shows it too once someone logged in, until it exits and
//! their session starts on the same screen. In between, while neither runs,
//! the text console shows; the login and session scripts colour it
//! [`HANDOVER`], the welcome screen's overall colour, so that moment isn't
//! black.

use std::{collections::HashMap, path::PathBuf, time::Instant};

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
    Color, FilterQuality, LineCap, Paint, PathBuilder, Pixmap, PixmapPaint, Stroke, Transform as SkTransform,
};
use tracing::{debug, warn};

use super::decorations::{Label, draw_label};

static DEFAULT_WALLPAPER: &[u8] = include_bytes!("../../../resources/wallpapers/candle-default.jpg");
const DEFAULT_NAME: &str = "candle-default.jpg";
/// The default wallpaper's colour on the welcome screen, on average: what
/// shows without a picture (`resources/candle-greeter` and
/// `resources/candle-session` give the text console the same).
pub const HANDOVER: (u8, u8, u8) = (0x42, 0x58, 0x8d);
const SPINNER: f32 = 34.0;
/// One turn of the spinner, in seconds.
const TURN: f32 = 1.1;

pub struct Welcome {
    /// The wallpaper, blurred.
    background: Option<Pixmap>,
    /// The screen without the spinner, by output.
    cache: HashMap<String, (Key, MemoryRenderBuffer)>,
    spinner: Option<(i32, MemoryRenderBuffer)>,
    started: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Key {
    size: (i32, i32),
    scale_milli: i32,
}

impl Welcome {
    /// For the user running the compositor: their wallpaper is decoded
    /// right away (a few tens of milliseconds), so the first frame has it.
    pub fn new() -> Self {
        Self {
            background: blurred_wallpaper(),
            cache: HashMap::new(),
            spinner: None,
            started: Instant::now(),
        }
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
        let key = Key { size: (physical.w, physical.h), scale_milli: (scale.x * 1000.0).round() as i32 };
        let name = output.name();
        if self.cache.get(&name).is_none_or(|(k, _)| *k != key) {
            let pixmap = draw_screen(self.background.as_ref(), physical, scale.x as f32);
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
        let (x, y) = spinner_origin(size);
        if let Some((px, buffer)) = &self.spinner
            && let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                Point::<f64, Logical>::from((x as f64, y as f64)).to_physical(scale),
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

/// The spinner's top-left, in logical pixels: centred, a little above the
/// middle, with "Welcome" under it.
fn spinner_origin(size: Size<i32, Logical>) -> (f32, f32) {
    (size.w as f32 / 2.0 - SPINNER / 2.0, size.h as f32 / 2.0 - SPINNER - 6.0)
}

fn draw_screen(background: Option<&Pixmap>, size: Size<i32, Physical>, scale: f32) -> Pixmap {
    let mut pixmap = Pixmap::new(size.w.max(1) as u32, size.h.max(1) as u32).expect("non-empty screen");
    let (r, g, b) = HANDOVER;
    pixmap.fill(Color::from_rgba8(r, g, b, 0xff));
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
        // The login screen's shade, so white text reads on any picture.
        let mut shade = Paint::default();
        shade.set_color(Color::from_rgba8(0, 0, 0, 46));
        if let Some(rect) = tiny_skia::Rect::from_xywh(0.0, 0.0, size.w as f32, size.h as f32) {
            pixmap.fill_rect(rect, &shade, SkTransform::identity(), None);
        }
    }
    let logical =
        Size::<i32, Logical>::from(((size.w as f32 / scale) as i32, (size.h as f32 / scale) as i32));
    draw_label(
        &mut pixmap,
        scale,
        &Label {
            text: "Welcome",
            size: 22.0,
            weight: cosmic_text::Weight::MEDIUM,
            color: Color::WHITE,
            max_width: 480.0,
            x: logical.w as f32 / 2.0,
            center_y: logical.h as f32 / 2.0 + 22.0,
            centered: true,
        },
    );
    pixmap
}

/// A three-quarter ring, turned by `angle` degrees.
fn draw_spinner(px: i32, scale: f32, angle: f32) -> Pixmap {
    let mut pixmap = Pixmap::new(px.max(1) as u32, px.max(1) as u32).expect("non-empty spinner");
    let r = SPINNER / 2.0 - 2.5;
    let c = SPINNER / 2.0;
    let mut path = PathBuilder::new();
    let steps = 48;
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
        let stroke = Stroke { width: 3.5, line_cap: LineCap::Round, ..Stroke::default() };
        pixmap.stroke_path(&path, &paint, &stroke, SkTransform::from_scale(scale, scale), None);
    }
    pixmap
}

/// The wallpaper the shell shows (`settings.toml`, else `shell.toml`, else
/// the default), small and blurred exactly as the login and lock screens'
/// (`shell/src/wallpaper.rs`, `blurred`).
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
        .map(|dir| PathBuf::from(dir).join("backgrounds/candle").join(DEFAULT_NAME))
        .find(|p| p.exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The console colour in the scripts is `HANDOVER`.
    #[test]
    fn scripts_colour_the_console_like_the_welcome_screen() {
        let (r, g, b) = HANDOVER;
        let escape = format!("\\033]P0{r:02x}{g:02x}{b:02x}");
        for script in ["candle-greeter", "candle-session"] {
            let text =
                std::fs::read_to_string(format!("{}/../resources/{script}", env!("CARGO_MANIFEST_DIR")))
                    .expect("script");
            assert!(text.contains(&escape), "{script} should set {escape}");
        }
    }
}
