//! Quick settings: the status icons in the taskbar and the flyout they
//! open (Wi-Fi, Bluetooth, Do Not Disturb, brightness, volume, battery),
//! laid out like the Windows 11 flyout with a macOS Control Center finish.

use iced::{
    Alignment, Element, Length, Padding, Task,
    widget::{Column, Space, button, column, container, row, slider, space, text},
    window::Id,
};
use iced_layershell::reexport::{Anchor, KeyboardInteractivity, Layer, NewLayerShellSettings, OutputOption};

use crate::{
    Message, Shell,
    glyphs::{self, icon},
    status::{self, Connection, Status},
    theme,
};

pub const WIDTH: f32 = 340.0;
const PAD: f32 = 28.0;
const TILE_HEIGHT: f32 = 60.0;
const SLIDER_ROW: f32 = 50.0;
const FOOTER: f32 = 36.0;
const INNER_PAD: f32 = 16.0;
const SPACING: f32 = 12.0;

pub struct QuickSettings {
    pub id: Id,
    pub backdrop: Id,
    /// Slider positions while dragging (applied on release).
    pub volume: Option<f32>,
    pub brightness: Option<f32>,
}

fn wifi_level(strength: u8) -> u8 {
    match strength {
        0..=24 => 1,
        25..=59 => 2,
        _ => 3,
    }
}

fn network_glyph(status: &Status) -> Option<iced::widget::svg::Handle> {
    let network = status.network.as_ref()?;
    Some(match &network.connection {
        Connection::Wifi { strength, .. } => glyphs::wifi(Some(wifi_level(*strength))),
        Connection::Wired { .. } | Connection::Other { .. } => glyphs::ethernet(),
        Connection::None if network.wifi_available && network.wifi_enabled => glyphs::wifi(Some(0)),
        Connection::None => glyphs::wifi(None),
    })
}

fn speaker_glyph(audio: &status::Audio) -> iced::widget::svg::Handle {
    if audio.muted || audio.volume == 0 {
        glyphs::speaker(None)
    } else {
        glyphs::speaker(Some(match audio.volume {
            0..=33 => 1,
            34..=66 => 2,
            _ => 3,
        }))
    }
}

fn panel_height(status: &Status) -> f32 {
    // Wi-Fi, Bluetooth, Do Not Disturb and Dark Mode: two rows of tiles.
    let tile_rows = 2.0;
    // Sound always has a row (saying so when there is no audio); display
    // brightness only with a backlight.
    let sliders = 1.0 + status.backlight.is_some() as usize as f32;
    2.0 * INNER_PAD
        + tile_rows * TILE_HEIGHT
        + (tile_rows - 1.0) * SPACING
        + sliders * (SLIDER_ROW + SPACING)
        + SPACING
        + FOOTER
}

impl Shell {
    /// The status icons and the clock at the right of the taskbar; a
    /// click opens the quick settings.
    pub fn status_button<'a>(&'a self, clock: Element<'a, Message>) -> Element<'a, Message> {
        let s = &self.status;
        let mut icons = row![].spacing(8).align_y(Alignment::Center);
        if let Some(glyph) = network_glyph(s) {
            icons = icons.push(icon(glyph, 17.0, theme::text()));
        }
        if let Some(audio) = &s.audio {
            icons = icons.push(icon(speaker_glyph(audio), 17.0, theme::text()));
        }
        if let Some(battery) = &s.battery {
            icons = icons.push(
                row![
                    icon(glyphs::battery(battery.percent, battery.charging), 20.0, theme::text()),
                    text(format!("{}%", battery.percent)).size(12),
                ]
                .spacing(3)
                .align_y(Alignment::Center),
            );
        }
        if self.do_not_disturb {
            icons = icons.push(icon(glyphs::moon(), 15.0, theme::text()));
        }
        button(row![icons, clock].spacing(12).align_y(Alignment::Center))
            .padding([4, 10])
            .style(theme::ghost(theme::RADIUS_CONTROL, self.quick.is_some()))
            .on_press(Message::ToggleQuick)
            .into()
    }

    pub fn toggle_quick(&mut self) -> Task<Message> {
        if self.quick.is_some() {
            return self.close_quick();
        }
        let close_menu = self.close_menu();
        let id = Id::unique();
        let backdrop = Id::unique();
        self.quick = Some(QuickSettings { id, backdrop, volume: None, brightness: None });
        let size = ((WIDTH + 2.0 * PAD) as u32, (panel_height(&self.status) + 2.0 * PAD).ceil() as u32);
        let margin = (crate::start_menu::GAP - PAD) as i32;
        close_menu
            .chain(Task::done(Message::NewLayerShell {
                settings: crate::start_menu::backdrop_surface(),
                id: backdrop,
            }))
            .chain(Task::done(Message::NewLayerShell {
                settings: NewLayerShellSettings {
                    size: Some(size),
                    layer: Layer::Top,
                    anchor: Anchor::Bottom | Anchor::Right,
                    exclusive_zone: None,
                    margin: Some((0, margin, margin, 0)),
                    keyboard_interactivity: KeyboardInteractivity::Exclusive,
                    output_option: OutputOption::LastOutput,
                    events_transparent: false,
                    namespace: Some("candle-start-menu".into()),
                },
                id,
            }))
    }

    pub fn close_quick(&mut self) -> Task<Message> {
        match self.quick.take() {
            Some(q) => iced::window::close::<Message>(q.id).chain(iced::window::close(q.backdrop)),
            None => Task::none(),
        }
    }

    /// Keep the flyout's height in step with what it shows.
    pub fn resize_quick(&self) -> Task<Message> {
        match &self.quick {
            Some(q) => Task::done(Message::SizeChange {
                id: q.id,
                size: ((WIDTH + 2.0 * PAD) as u32, (panel_height(&self.status) + 2.0 * PAD).ceil() as u32),
            }),
            None => Task::none(),
        }
    }

    pub fn quick_view<'a>(&'a self, quick: &'a QuickSettings) -> Element<'a, Message> {
        let s = &self.status;

        let mut tiles: Vec<Element<'a, Message>> = Vec::new();
        // Wi-Fi and Bluetooth are always shown, greyed out with the reason
        // when they can't be switched.
        tiles.push(match s.network.as_ref() {
            Some(network) if network.wifi_available => {
                let detail = match (&network.connection, network.wifi_enabled) {
                    (_, false) => "Off".to_owned(),
                    (Connection::Wifi { name, .. }, true) => name.clone(),
                    (Connection::Wired { name } | Connection::Other { name }, true) => name.clone(),
                    (Connection::None, true) => "Not connected".to_owned(),
                };
                let glyph = match &network.connection {
                    Connection::Wifi { strength, .. } if network.wifi_enabled => {
                        glyphs::wifi(Some(wifi_level(*strength)))
                    }
                    _ if network.wifi_enabled => glyphs::wifi(Some(0)),
                    _ => glyphs::wifi(None),
                };
                tile(glyph, "Wi-Fi", detail, network.wifi_enabled, Some(Message::ToggleWifi))
            }
            Some(_) => tile(glyphs::wifi(None), "Wi-Fi", "No Wi-Fi adapter".to_owned(), false, None),
            None => tile(glyphs::wifi(None), "Wi-Fi", "Unavailable".to_owned(), false, None),
        });
        tiles.push(match &s.bluetooth {
            Some(bt) => {
                let detail = if bt.powered { "On" } else { "Off" }.to_owned();
                tile(glyphs::bluetooth(), "Bluetooth", detail, bt.powered, Some(Message::ToggleBluetooth))
            }
            None => tile(glyphs::bluetooth(), "Bluetooth", "Unavailable".to_owned(), false, None),
        });
        let dnd_detail = if self.do_not_disturb { "On" } else { "Off" }.to_owned();
        tiles.push(tile(
            glyphs::moon(),
            "Do Not Disturb",
            dnd_detail,
            self.do_not_disturb,
            Some(Message::ToggleDnd),
        ));
        tiles.push(match self.dark_mode {
            Some(dark) => tile(
                glyphs::appearance(),
                "Dark Mode",
                if dark { "On" } else { "Off" }.to_owned(),
                dark,
                Some(Message::ToggleDarkMode),
            ),
            None => tile(glyphs::appearance(), "Dark Mode", "Unavailable".to_owned(), false, None),
        });

        let mut grid = Column::new().spacing(SPACING);
        let mut tiles = tiles.into_iter();
        while let Some(first) = tiles.next() {
            // An odd last tile spans the row.
            grid = grid.push(match tiles.next() {
                Some(second) => row![first, second].spacing(SPACING),
                None => row![first],
            });
        }

        let mut content = column![grid].spacing(SPACING);
        if let Some(backlight) = &s.backlight {
            let value = quick.brightness.unwrap_or_else(|| backlight.percent());
            content = content.push(slider_row(
                "Display",
                icon(glyphs::sun(), 18.0, theme::text()),
                value,
                Message::BrightnessChanged,
                Message::BrightnessReleased,
                None,
            ));
        }
        content = content.push(match &s.audio {
            Some(audio) => slider_row(
                "Sound",
                icon(speaker_glyph(audio), 18.0, theme::text()),
                quick.volume.unwrap_or(audio.volume as f32),
                Message::VolumeChanged,
                Message::VolumeReleased,
                Some(Message::ToggleMute),
            ),
            None => column![
                text("Sound").size(12).font(theme::FONT_SEMIBOLD),
                row![
                    container(icon(glyphs::speaker(None), 18.0, theme::text_secondary())).padding(4),
                    text("No sound output").size(12).color(theme::text_secondary()),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            ]
            .spacing(6)
            .height(SLIDER_ROW)
            .into(),
        });

        let battery: Element<'a, Message> = match &s.battery {
            Some(b) => {
                let state = if b.full {
                    "Fully charged"
                } else if b.charging {
                    "Charging"
                } else {
                    "On battery"
                };
                row![
                    icon(glyphs::battery(b.percent, b.charging), 22.0, theme::text()),
                    text(format!("{}%  ·  {state}", b.percent)).size(12).color(theme::text_secondary()),
                ]
                .spacing(8)
                .align_y(Alignment::Center)
                .into()
            }
            None => Space::new().into(),
        };
        let settings = button(icon(glyphs::settings(), 18.0, theme::text()))
            .padding(8)
            .style(theme::ghost(theme::RADIUS_CONTROL, false))
            .on_press(Message::OpenSettings);
        content = content
            .push(row![battery, space::horizontal(), settings].align_y(Alignment::Center).height(FOOTER));

        let panel =
            container(content).padding(INNER_PAD).width(WIDTH).height(panel_height(s)).style(theme::panel);
        container(panel).padding(PAD).into()
    }
}

fn tile<'a>(
    glyph: iced::widget::svg::Handle,
    title: &'a str,
    detail: String,
    on: bool,
    message: Option<Message>,
) -> Element<'a, Message> {
    let enabled = message.is_some();
    let foreground = if enabled { theme::text() } else { theme::text_secondary() };
    let badge = container(icon(glyph, 16.0, if on { iced::Color::WHITE } else { foreground }))
        .center(Length::Fixed(32.0))
        .style(theme::tile_badge(on));
    let content = row![
        badge,
        column![
            text(title).size(13).font(theme::FONT_SEMIBOLD).color(foreground),
            text(detail).size(11).color(theme::text_secondary()),
        ]
        .spacing(1),
    ]
    .spacing(10)
    .align_y(Alignment::Center);
    // Centred in the tile's height, not at its top.
    button(container(content).height(Length::Fill).align_y(Alignment::Center))
        .padding(Padding { left: 12.0, right: 8.0, top: 0.0, bottom: 0.0 })
        .width(Length::Fill)
        .height(TILE_HEIGHT)
        .style(theme::quick_tile)
        .on_press_maybe(message)
        .into()
}

fn slider_row<'a>(
    label: &'a str,
    glyph: Element<'a, Message>,
    value: f32,
    on_change: fn(f32) -> Message,
    on_release: Message,
    on_glyph: Option<Message>,
) -> Element<'a, Message> {
    let glyph: Element<'a, Message> = match on_glyph {
        Some(message) => button(glyph).padding(4).style(theme::ghost(6.0, false)).on_press(message).into(),
        None => container(glyph).padding(4).into(),
    };
    column![
        text(label).size(12).font(theme::FONT_SEMIBOLD),
        row![
            glyph,
            slider(0.0..=100.0, value.clamp(0.0, 100.0), on_change)
                .on_release(on_release)
                .style(theme::slider)
        ]
        .spacing(8)
        .align_y(Alignment::Center),
    ]
    .spacing(6)
    .height(SLIDER_ROW)
    .into()
}
