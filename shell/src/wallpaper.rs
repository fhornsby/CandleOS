//! Wallpaper: one background-layer surface per output, drawn by the shell
//! itself (no swaybg, so no gdk-pixbuf/GObject in the session).

use std::path::PathBuf;

use iced::{
    Color, ContentFit, Element, Length, Subscription,
    widget::{container, image},
};
use iced_layershell::reexport::{Anchor, KeyboardInteractivity, Layer, NewLayerShellSettings, OutputOption};
use tracing::{info, warn};
use wayland_client::Connection;

static DEFAULT: &[u8] = include_bytes!("../../resources/wallpapers/lindos-default.jpg");
const DEFAULT_NAME: &str = "lindos-default.jpg";
const BACKDROP: Color = Color::from_rgb8(0x1c, 0x1f, 0x24);

pub struct Wallpaper {
    image: image::Handle,
    fit: ContentFit,
}

impl Wallpaper {
    /// `mode`: fill (crop to cover), fit (letterbox), stretch, center.
    pub fn load(configured: Option<&PathBuf>, mode: &str) -> Self {
        let image = match resolve(configured) {
            Some(path) => {
                info!(image = %path.display(), "Wallpaper");
                image::Handle::from_path(path)
            }
            None => image::Handle::from_bytes(DEFAULT),
        };
        let fit = match mode {
            "fit" => ContentFit::Contain,
            "stretch" => ContentFit::Fill,
            "center" => ContentFit::None,
            "fill" => ContentFit::Cover,
            other => {
                warn!(mode = other, "Unknown wallpaper mode; using fill");
                ContentFit::Cover
            }
        };
        Self { image, fit }
    }

    pub fn view<'a, M: 'a>(&self) -> Element<'a, M> {
        container(
            image(self.image.clone())
                .content_fit(self.fit)
                .filter_method(image::FilterMethod::Linear)
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .center(Length::Fill)
        .style(|_| container::Style { background: Some(BACKDROP.into()), ..Default::default() })
        .into()
    }
}

/// Layer surface settings for the wallpaper of `output`.
pub fn surface(output: &str) -> NewLayerShellSettings {
    NewLayerShellSettings {
        size: None,
        layer: Layer::Background,
        anchor: Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right,
        // Cover the whole output, under panels too.
        exclusive_zone: Some(-1),
        margin: None,
        keyboard_interactivity: KeyboardInteractivity::None,
        output_option: OutputOption::OutputName(output.to_owned()),
        events_transparent: false,
        namespace: Some("lindos-wallpaper".into()),
    }
}

/// Names of outputs as they appear (also again after being re-plugged).
pub fn outputs(connection: &Connection) -> Subscription<String> {
    iced_wayland_subscriber::listen(connection.clone()).filter_map(|event| match event {
        iced_wayland_subscriber::WaylandEvent::OutputInsert(info) => Some(info.name),
        iced_wayland_subscriber::WaylandEvent::Stop(err) => {
            warn!("Output tracking stopped: {err}");
            None
        }
    })
}

/// The configured image, else the installed Lindos wallpaper; `None` means
/// the copy built into the binary.
fn resolve(configured: Option<&PathBuf>) -> Option<PathBuf> {
    if let Some(path) = configured {
        if path.exists() {
            return Some(path.clone());
        }
        warn!(path = %path.display(), "Configured wallpaper does not exist; using the default");
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    data_dirs
        .split(':')
        .map(|dir| PathBuf::from(dir).join("backgrounds/lindos").join(DEFAULT_NAME))
        .find(|p| p.exists())
}

/// A soft, blurred copy of the wallpaper for the lock screen (small; the
/// GPU scales it up smoothly).
pub fn blurred(configured: Option<&PathBuf>) -> Option<image::Handle> {
    let decoded = match resolve(configured) {
        Some(path) => ::image::open(&path),
        None => ::image::load_from_memory(DEFAULT),
    };
    let decoded = match decoded {
        Ok(decoded) => decoded,
        Err(err) => {
            warn!("Cannot decode the wallpaper: {err}");
            return None;
        }
    };
    let small = decoded.resize(480, 480, ::image::imageops::FilterType::Triangle).to_rgba8();
    let blurred = ::image::imageops::fast_blur(&small, 10.0);
    let (width, height) = blurred.dimensions();
    Some(image::Handle::from_rgba(width, height, blurred.into_raw()))
}
