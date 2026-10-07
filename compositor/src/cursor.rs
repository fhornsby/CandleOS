//! Cursor theme handling.
//!
//! Clients either attach their own cursor surface (`wl_pointer.set_cursor`,
//! which Avalonia does) or ask for a named shape through
//! `wp_cursor_shape_v1`. Named shapes are loaded from the XCursor theme at
//! the integer scale of the output they are drawn on, with every
//! alternative name tried before falling back to a built-in arrow.

use std::{cell::RefCell, collections::HashMap, io::Read, rc::Rc, sync::Mutex, time::Duration};

use smithay::{
    backend::{allocator::Fourcc, renderer::element::memory::MemoryRenderBuffer},
    input::pointer::{CursorIcon, CursorImageAttributes, CursorImageStatus},
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{IsAlive, Logical, Point, Transform},
    wayland::compositor::with_states,
};
use tracing::{debug, warn};
use xcursor::{CursorTheme, parser::Image};

/// A loaded (possibly animated) cursor at one scale.
pub struct XCursor {
    frames: Vec<Image>,
    total_delay: u32,
}

impl XCursor {
    fn new(frames: Vec<Image>) -> Self {
        let total_delay = frames.iter().map(|f| f.delay).sum();
        Self { frames, total_delay }
    }

    pub fn is_animated(&self) -> bool {
        self.frames.len() > 1 && self.total_delay > 0
    }

    /// The frame to show at `time`, with its index.
    pub fn frame(&self, time: Duration) -> (usize, &Image) {
        if !self.is_animated() {
            return (0, &self.frames[0]);
        }
        let mut millis = (time.as_millis() % self.total_delay as u128) as u32;
        for (idx, frame) in self.frames.iter().enumerate() {
            if millis < frame.delay {
                return (idx, frame);
            }
            millis -= frame.delay;
        }
        (0, &self.frames[0])
    }
}

/// What to draw for the pointer.
pub enum RenderCursor {
    Hidden,
    Surface { surface: WlSurface, hotspot: Point<i32, Logical> },
    Named { icon: CursorIcon, scale: i32, cursor: Rc<XCursor> },
}

pub struct CursorManager {
    theme: CursorTheme,
    size: u32,
    status: CursorImageStatus,
    cursors: RefCell<HashMap<(CursorIcon, i32), Rc<XCursor>>>,
    buffers: RefCell<HashMap<(CursorIcon, i32, usize), MemoryRenderBuffer>>,
}

impl CursorManager {
    pub fn new(theme: &str, size: u32) -> Self {
        debug!(theme, size, "Loading cursor theme");
        Self {
            theme: CursorTheme::load(theme),
            size,
            status: CursorImageStatus::default_named(),
            cursors: RefCell::new(HashMap::new()),
            buffers: RefCell::new(HashMap::new()),
        }
    }

    pub fn status(&self) -> &CursorImageStatus {
        &self.status
    }

    pub fn set_status(&mut self, status: CursorImageStatus) {
        self.status = status;
    }

    /// The client cursor surface, if a client currently provides one.
    pub fn surface(&self) -> Option<WlSurface> {
        match &self.status {
            CursorImageStatus::Surface(surface) => Some(surface.clone()),
            _ => None,
        }
    }

    /// Reset to the default cursor when the client cursor surface died.
    pub fn cleanup(&mut self) {
        if let CursorImageStatus::Surface(surface) = &self.status
            && !surface.alive()
        {
            self.status = CursorImageStatus::default_named();
        }
    }

    pub fn is_animated(&self) -> bool {
        match &self.status {
            CursorImageStatus::Named(icon) => self.get(*icon, 1).is_animated(),
            _ => false,
        }
    }

    pub fn render_cursor(&self, scale: i32) -> RenderCursor {
        match &self.status {
            CursorImageStatus::Hidden => RenderCursor::Hidden,
            CursorImageStatus::Surface(surface) => {
                let hotspot = with_states(surface, |states| {
                    states
                        .data_map
                        .get::<Mutex<CursorImageAttributes>>()
                        .map(|attrs| attrs.lock().unwrap().hotspot)
                        .unwrap_or_default()
                });
                RenderCursor::Surface { surface: surface.clone(), hotspot }
            }
            CursorImageStatus::Named(icon) => {
                RenderCursor::Named { icon: *icon, scale, cursor: self.get(*icon, scale) }
            }
        }
    }

    /// A render buffer for one frame of a named cursor, cached so textures
    /// are uploaded once per renderer.
    pub fn buffer(
        &self,
        icon: CursorIcon,
        scale: i32,
        frame_idx: usize,
        image: &Image,
    ) -> MemoryRenderBuffer {
        self.buffers
            .borrow_mut()
            .entry((icon, scale, frame_idx))
            .or_insert_with(|| {
                MemoryRenderBuffer::from_slice(
                    &image.pixels_rgba,
                    Fourcc::Argb8888,
                    (image.width as i32, image.height as i32),
                    scale,
                    Transform::Normal,
                    None,
                )
            })
            .clone()
    }

    /// The default arrow, for Xwayland's root window cursor.
    pub fn default_image(&self, scale: i32) -> Option<Image> {
        let cursor = self.get(CursorIcon::Default, scale);
        cursor.frames.first().cloned()
    }

    fn get(&self, icon: CursorIcon, scale: i32) -> Rc<XCursor> {
        let scale = scale.max(1);
        if let Some(cursor) = self.cursors.borrow().get(&(icon, scale)) {
            return cursor.clone();
        }
        let size = self.size * scale as u32;
        let cursor = std::iter::once(icon.name())
            .chain(icon.alt_names().iter().copied())
            .find_map(|name| load_xcursor(&self.theme, name, size))
            .or_else(|| {
                if icon != CursorIcon::Default {
                    debug!(?icon, "Cursor missing from theme, using the default cursor");
                }
                load_xcursor(&self.theme, "default", size)
                    .or_else(|| load_xcursor(&self.theme, "left_ptr", size))
            })
            .unwrap_or_else(|| {
                warn!("No usable cursor theme found, using the built-in arrow");
                XCursor::new(vec![fallback_arrow(size)])
            });
        let cursor = Rc::new(cursor);
        self.cursors.borrow_mut().insert((icon, scale), cursor.clone());
        cursor
    }
}

/// Load the images of `name` closest to `size` from the theme.
fn load_xcursor(theme: &CursorTheme, name: &str, size: u32) -> Option<XCursor> {
    let path = theme.load_icon(name)?;
    let mut data = Vec::new();
    std::fs::File::open(path).ok()?.read_to_end(&mut data).ok()?;
    let images = xcursor::parser::parse_xcursor(&data)?;
    let nearest = images.iter().min_by_key(|img| (size as i64 - img.size as i64).abs())?.size;
    let frames: Vec<Image> =
        images.into_iter().filter(|img| img.size == nearest).map(|img| scale_image(img, size)).collect();
    (!frames.is_empty()).then(|| XCursor::new(frames))
}

/// Themes rarely ship every size; resample with nearest neighbour when the
/// closest available size is far from the one we need, so that cursors are
/// not tiny on HiDPI outputs.
fn scale_image(image: Image, size: u32) -> Image {
    if image.size == 0 || image.size == size {
        return image;
    }
    let ratio = size as f64 / image.size as f64;
    if (0.8..=1.25).contains(&ratio) {
        return image;
    }
    let width = ((image.width as f64 * ratio).round() as u32).max(1);
    let height = ((image.height as f64 * ratio).round() as u32).max(1);
    let mut pixels = vec![0u8; (width * height * 4) as usize];
    for y in 0..height {
        let sy = ((y as f64 / ratio) as u32).min(image.height - 1);
        for x in 0..width {
            let sx = ((x as f64 / ratio) as u32).min(image.width - 1);
            let src = ((sy * image.width + sx) * 4) as usize;
            let dst = ((y * width + x) * 4) as usize;
            pixels[dst..dst + 4].copy_from_slice(&image.pixels_rgba[src..src + 4]);
        }
    }
    Image {
        size,
        width,
        height,
        xhot: (image.xhot as f64 * ratio).round() as u32,
        yhot: (image.yhot as f64 * ratio).round() as u32,
        delay: image.delay,
        pixels_rgba: pixels,
        pixels_argb: Vec::new(),
    }
}

/// A plain arrow, used only when no cursor theme is installed at all.
fn fallback_arrow(size: u32) -> Image {
    let size = size.max(16);
    let mut pixels = vec![0u8; (size * size * 4) as usize];
    let height = size as f64 * 0.95;
    let width = size as f64 * 0.65;
    let border = (size as f64 / 16.0).max(1.0);
    let inside = |x: f64, y: f64, shrink: f64| {
        // Triangle with corners (0,0), (0,height) and (width, height*0.75).
        let (x, y) = (x - shrink, y - shrink * 2.0);
        if x < 0.0 || y < 0.0 || y > height - shrink * 3.0 {
            return false;
        }
        let edge = y * (width - shrink * 2.0) / (height * 0.75);
        x <= edge && x <= (height - shrink * 3.0 - y) * 2.0
    };
    for y in 0..size {
        for x in 0..size {
            let (fx, fy) = (x as f64 + 0.5, y as f64 + 0.5);
            let idx = ((y * size + x) * 4) as usize;
            // Byte order B, G, R, A (Argb8888 little-endian), premultiplied.
            if inside(fx, fy, border) {
                pixels[idx..idx + 4].copy_from_slice(&[255, 255, 255, 255]);
            } else if inside(fx, fy, 0.0) {
                pixels[idx..idx + 4].copy_from_slice(&[0, 0, 0, 255]);
            }
        }
    }
    Image {
        size,
        width: size,
        height: size,
        xhot: 1,
        yhot: 1,
        delay: 0,
        pixels_rgba: pixels,
        pixels_argb: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_arrow_has_content() {
        let image = fallback_arrow(24);
        assert_eq!(image.pixels_rgba.len(), 24 * 24 * 4);
        let opaque = image.pixels_rgba.chunks(4).filter(|p| p[3] == 255).count();
        assert!(opaque > 24 * 4, "arrow should cover a reasonable area");
        // Hotspot pixel area is part of the arrow.
        assert_eq!(image.pixels_rgba[(2 * 24 + 1) * 4 + 3], 255);
    }

    #[test]
    fn animation_frames() {
        let mk = |delay| Image {
            size: 24,
            width: 1,
            height: 1,
            xhot: 0,
            yhot: 0,
            delay,
            pixels_rgba: vec![0; 4],
            pixels_argb: vec![],
        };
        let cursor = XCursor::new(vec![mk(100), mk(50)]);
        assert!(cursor.is_animated());
        assert_eq!(cursor.frame(Duration::from_millis(20)).0, 0);
        assert_eq!(cursor.frame(Duration::from_millis(120)).0, 1);
        assert_eq!(cursor.frame(Duration::from_millis(160)).0, 0);
    }

    #[test]
    fn missing_theme_falls_back() {
        let manager = CursorManager::new("this-theme-does-not-exist-lindos", 24);
        let image = manager.default_image(2).unwrap();
        assert!(image.width >= 24);
    }
}
