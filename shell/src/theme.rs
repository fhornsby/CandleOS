//! Visual language of the shell.
//!
//! Layout follows Windows (bottom taskbar, start menu), the look follows
//! macOS: light translucent surfaces, hairline separators, generous corner
//! radii, Inter type and the system blue accent. Colours match the Lindos
//! Avalonia theme so shell and apps feel like one product.

use std::sync::atomic::{AtomicBool, Ordering};

use iced::{
    Background, Border, Color, Font, Shadow, Vector,
    font::Weight,
    widget::{button, container, text_input},
};

pub const FONT: Font = Font::with_name("Inter");
pub const FONT_MEDIUM: Font = Font { weight: Weight::Medium, ..FONT };
pub const FONT_SEMIBOLD: Font = Font { weight: Weight::Semibold, ..FONT };

pub const TASKBAR_HEIGHT: u32 = 52;

const fn rgba(r: u8, g: u8, b: u8, a: f32) -> Color {
    Color { r: r as f32 / 255.0, g: g as f32 / 255.0, b: b as f32 / 255.0, a }
}

pub const TEXT: Color = rgba(0x1d, 0x1d, 0x1f, 1.0);
pub const TEXT_SECONDARY: Color = rgba(0x6e, 0x6e, 0x73, 1.0);
pub const ACCENT: Color = rgba(0x00, 0x7a, 0xff, 1.0);
// Panels are translucent; the compositor blurs and saturates what is behind
// them (see the compositor's `[blur]` config), like macOS vibrancy. Without
// blur (software rendering) they still read well over the wallpaper.
const SURFACE: Color = rgba(0xff, 0xff, 0xff, 0.78);
const SIDEBAR: Color = rgba(0xf2, 0xf2, 0xf5, 0.55);
const TASKBAR: Color = rgba(0xf7, 0xf7, 0xf9, 0.70);

/// Whether panels are see-through (the "translucency" desktop setting).
/// When off, the compositor stops blurring and panels turn solid.
static TRANSLUCENT: AtomicBool = AtomicBool::new(true);

pub fn set_translucent(on: bool) {
    TRANSLUCENT.store(on, Ordering::Relaxed);
}

fn solid_unless_translucent(color: Color) -> Color {
    if TRANSLUCENT.load(Ordering::Relaxed) { color } else { Color { a: 1.0, ..color } }
}

/// Background of floating panels and cards.
pub fn surface() -> Color {
    solid_unless_translucent(SURFACE)
}
pub const SEPARATOR: Color = rgba(0x00, 0x00, 0x00, 0.08);
pub const HOVER: Color = rgba(0x00, 0x00, 0x00, 0.055);
pub const PRESSED: Color = rgba(0x00, 0x00, 0x00, 0.10);
pub const FIELD: Color = rgba(0x76, 0x76, 0x80, 0.12);
pub const RUNNING_DOT: Color = rgba(0x6e, 0x6e, 0x73, 0.9);

pub const RADIUS_PANEL: f32 = 14.0;
pub const RADIUS_CONTROL: f32 = 8.0;
pub const RADIUS_TILE: f32 = 12.0;

/// Floating panel (start menu) with a soft shadow.
pub fn panel(_: &iced::Theme) -> container::Style {
    container::Style {
        text_color: Some(TEXT),
        background: Some(Background::Color(surface())),
        border: Border { color: rgba(0, 0, 0, 0.14), width: 1.0, radius: RADIUS_PANEL.into() },
        shadow: Shadow { color: rgba(0, 0, 0, 0.35), offset: Vector::new(0.0, 10.0), blur_radius: 36.0 },
        snap: true,
    }
}

/// Left rail and app list column of the start menu.
pub fn sidebar(_: &iced::Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(SIDEBAR)),
        border: Border {
            radius: iced::border::Radius {
                top_left: RADIUS_PANEL,
                bottom_left: RADIUS_PANEL,
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    }
}

pub fn taskbar(_: &iced::Theme) -> container::Style {
    container::Style {
        text_color: Some(TEXT),
        background: Some(Background::Color(solid_unless_translucent(TASKBAR))),
        border: Border { color: SEPARATOR, width: 1.0, radius: 0.0.into() },
        ..Default::default()
    }
}

/// Small floating card (power menu).
pub fn popover(_: &iced::Theme) -> container::Style {
    container::Style {
        text_color: Some(TEXT),
        background: Some(Background::Color(rgba(0xff, 0xff, 0xff, 0.96))),
        border: Border { color: rgba(0, 0, 0, 0.10), width: 1.0, radius: RADIUS_TILE.into() },
        shadow: Shadow { color: rgba(0, 0, 0, 0.18), offset: Vector::new(0.0, 6.0), blur_radius: 24.0 },
        snap: true,
    }
}

/// Flat button that only shows a background on hover/press: taskbar icons,
/// list rows, tiles.
pub fn ghost(radius: f32, selected: bool) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    move |_, status| {
        let background = match status {
            button::Status::Pressed => Some(PRESSED),
            button::Status::Hovered => Some(HOVER),
            _ if selected => Some(HOVER),
            _ => None,
        };
        button::Style {
            background: background.map(Background::Color),
            text_color: TEXT,
            border: Border { radius: radius.into(), ..Default::default() },
            shadow: Shadow::default(),
            snap: true,
        }
    }
}

/// Highlighted row (keyboard selection in search results).
pub fn selected_row(_: &iced::Theme, status: button::Status) -> button::Style {
    button::Style {
        background: Some(Background::Color(match status {
            button::Status::Pressed => rgba(0x00, 0x60, 0xd6, 1.0),
            _ => ACCENT,
        })),
        text_color: Color::WHITE,
        border: Border { radius: RADIUS_CONTROL.into(), ..Default::default() },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Quick settings tile.
pub fn quick_tile(_: &iced::Theme, status: button::Status) -> button::Style {
    button::Style {
        background: Some(Background::Color(match status {
            button::Status::Hovered => rgba(0x76, 0x76, 0x80, 0.18),
            button::Status::Pressed => rgba(0x76, 0x76, 0x80, 0.26),
            _ => rgba(0x76, 0x76, 0x80, 0.10),
        })),
        text_color: TEXT,
        border: Border { radius: RADIUS_TILE.into(), ..Default::default() },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Round icon badge of a quick settings tile: accent when on.
pub fn tile_badge(on: bool) -> impl Fn(&iced::Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(if on { ACCENT } else { rgba(0x76, 0x76, 0x80, 0.18) })),
        border: Border { radius: 100.0.into(), ..Default::default() },
        ..Default::default()
    }
}

/// macOS-style slider: thin track, accent fill, white knob.
pub fn slider(_: &iced::Theme, status: iced::widget::slider::Status) -> iced::widget::slider::Style {
    use iced::widget::slider::{Handle, HandleShape, Rail, Style};
    let knob_border = match status {
        iced::widget::slider::Status::Dragged => rgba(0, 0, 0, 0.25),
        _ => rgba(0, 0, 0, 0.15),
    };
    Style {
        rail: Rail {
            backgrounds: (Background::Color(ACCENT), Background::Color(rgba(0x76, 0x76, 0x80, 0.25))),
            width: 4.0,
            border: Border { radius: 2.0.into(), ..Default::default() },
        },
        handle: Handle {
            shape: HandleShape::Circle { radius: 9.0 },
            background: Background::Color(Color::WHITE),
            border_width: 1.0,
            border_color: knob_border,
        },
    }
}

/// Secondary button on a panel (notification actions).
pub fn action_button(_: &iced::Theme, status: button::Status) -> button::Style {
    button::Style {
        background: Some(Background::Color(match status {
            button::Status::Hovered => rgba(0x76, 0x76, 0x80, 0.20),
            button::Status::Pressed => rgba(0x76, 0x76, 0x80, 0.28),
            _ => FIELD,
        })),
        text_color: TEXT,
        border: Border { radius: RADIUS_CONTROL.into(), ..Default::default() },
        shadow: Shadow::default(),
        snap: true,
    }
}

/// Search pill in the taskbar: looks like a field, acts like a button.
pub fn search_pill(_: &iced::Theme, status: button::Status) -> button::Style {
    button::Style {
        background: Some(Background::Color(match status {
            button::Status::Hovered | button::Status::Pressed => rgba(0x76, 0x76, 0x80, 0.18),
            _ => FIELD,
        })),
        text_color: TEXT_SECONDARY,
        border: Border { radius: 18.0.into(), ..Default::default() },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub fn search_field(_: &iced::Theme, status: text_input::Status) -> text_input::Style {
    let focused = matches!(status, text_input::Status::Focused { .. });
    text_input::Style {
        background: Background::Color(if focused { Color::WHITE } else { FIELD }),
        border: Border {
            color: if focused { rgba(0x00, 0x7a, 0xff, 0.55) } else { Color::TRANSPARENT },
            width: if focused { 2.0 } else { 0.0 },
            radius: 10.0.into(),
        },
        icon: TEXT_SECONDARY,
        placeholder: TEXT_SECONDARY,
        value: TEXT,
        selection: rgba(0x00, 0x7a, 0xff, 0.25),
    }
}

/// Indicator under a taskbar icon: a dot for running apps, a wider accent
/// pill for the focused one.
pub fn indicator(color: Color) -> impl Fn(&iced::Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(color)),
        border: Border { radius: 2.0.into(), ..Default::default() },
        ..Default::default()
    }
}

/// Background of the generated fallback icon (letter on a coloured squircle).
pub fn letter_icon(seed: &str) -> impl Fn(&iced::Theme) -> container::Style + use<> {
    const PALETTE: [Color; 8] = [
        rgba(0x0a, 0x84, 0xff, 1.0),
        rgba(0x30, 0xb0, 0xc7, 1.0),
        rgba(0x34, 0xc7, 0x59, 1.0),
        rgba(0xff, 0x9f, 0x0a, 1.0),
        rgba(0xff, 0x45, 0x3a, 1.0),
        rgba(0xbf, 0x5a, 0xf2, 1.0),
        rgba(0x5e, 0x5c, 0xe6, 1.0),
        rgba(0x8e, 0x8e, 0x93, 1.0),
    ];
    let hash = seed.bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
    let color = PALETTE[(hash % PALETTE.len() as u32) as usize];
    move |_| container::Style {
        text_color: Some(Color::WHITE),
        background: Some(Background::Gradient(
            iced::gradient::Linear::new(std::f32::consts::PI)
                .add_stop(0.0, Color { a: 0.85, ..color })
                .add_stop(1.0, color)
                .into(),
        )),
        border: Border { radius: 9.0.into(), ..Default::default() },
        ..Default::default()
    }
}

pub fn avatar(_: &iced::Theme) -> container::Style {
    container::Style {
        text_color: Some(Color::WHITE),
        background: Some(Background::Color(rgba(0x8e, 0x8e, 0x93, 1.0))),
        border: Border { radius: 100.0.into(), ..Default::default() },
        ..Default::default()
    }
}
