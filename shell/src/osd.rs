//! On-screen indicator for the media keys: a small card above the taskbar
//! showing the new volume or brightness, gone after a moment (like the
//! Windows 11 flyout and the macOS HUD).

use std::time::Duration;

use iced::{
    Alignment, Element, Length, Task,
    widget::{container, row, text},
    window::Id,
};
use iced_layershell::reexport::{Anchor, KeyboardInteractivity, Layer, NewLayerShellSettings, OutputOption};

use crate::{
    Message, Shell,
    glyphs::{self, icon},
    ipc::Command,
    status, theme,
};

const WIDTH: f32 = 280.0;
const HEIGHT: f32 = 52.0;
/// Room for the shadow around the card.
const PAD: f32 = 16.0;
const SHOWN_FOR: Duration = Duration::from_millis(1500);
/// Volume and brightness change by this many percent per key press.
const STEP: f32 = 5.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Volume { level: f32, muted: bool },
    Microphone { muted: bool },
    Brightness(f32),
}

pub struct Osd {
    pub id: Id,
    kind: Kind,
    /// Invalidates the hide timer of earlier presses.
    generation: u64,
}

impl Shell {
    /// Act on a media key and show what changed.
    pub fn media_key(&mut self, command: Command) -> Task<Message> {
        match command {
            Command::VolumeUp | Command::VolumeDown => {
                let Some(audio) = &mut self.status.audio else {
                    return Task::none();
                };
                let delta = if command == Command::VolumeUp { STEP } else { -STEP };
                // From a multiple of the step, so presses land on round numbers.
                let current = (audio.volume as f32 / STEP).round() * STEP;
                let level = (current + delta).clamp(0.0, 100.0);
                audio.volume = level as u8;
                if command == Command::VolumeUp {
                    audio.muted = false;
                }
                let kind = Kind::Volume { level, muted: audio.muted };
                Task::future(status::set_volume(level as u8)).discard().chain(self.show_osd(kind))
            }
            Command::VolumeMute => {
                let Some(audio) = &mut self.status.audio else {
                    return Task::none();
                };
                audio.muted = !audio.muted;
                let kind = Kind::Volume { level: audio.volume as f32, muted: audio.muted };
                Task::future(status::toggle_mute()).discard().chain(self.show_osd(kind))
            }
            Command::MicMute => Task::perform(status::toggle_mic(), |muted| match muted {
                Some(muted) => Message::ShowOsd(Kind::Microphone { muted }),
                None => Message::Ignore,
            }),
            Command::BrightnessUp | Command::BrightnessDown => {
                let Some(backlight) = &mut self.status.backlight else {
                    return Task::none();
                };
                let delta = if command == Command::BrightnessUp { STEP } else { -STEP };
                let current = (backlight.percent() / STEP).round() * STEP;
                // Never all the way to black: the screen would look off.
                let level = (current + delta).clamp(STEP.min(100.0), 100.0);
                let raw = ((level / 100.0) * backlight.max as f32).round().max(1.0) as u32;
                backlight.value = raw;
                let device = backlight.name.clone();
                Task::future(status::set_brightness(device, raw))
                    .discard()
                    .chain(self.show_osd(Kind::Brightness(level)))
            }
            Command::PlayPause => Task::future(crate::media::control("PlayPause")).discard(),
            Command::Next => Task::future(crate::media::control("Next")).discard(),
            Command::Previous => Task::future(crate::media::control("Previous")).discard(),
            Command::Stop => Task::future(crate::media::control("Stop")).discard(),
            Command::ToggleStartMenu | Command::ScreenReader => Task::none(),
        }
    }

    pub fn show_osd(&mut self, kind: Kind) -> Task<Message> {
        let open = match &mut self.osd {
            Some(osd) => {
                osd.kind = kind;
                osd.generation += 1;
                Task::none()
            }
            None => {
                let id = Id::unique();
                self.osd = Some(Osd { id, kind, generation: 0 });
                let bottom = theme::TASKBAR_HEIGHT as i32 + 24 - PAD as i32;
                Task::done(Message::NewLayerShell {
                    settings: NewLayerShellSettings {
                        size: Some(((WIDTH + 2.0 * PAD) as u32, (HEIGHT + 2.0 * PAD) as u32)),
                        layer: Layer::Overlay,
                        anchor: Anchor::Bottom,
                        exclusive_zone: None,
                        margin: Some((0, 0, bottom, 0)),
                        keyboard_interactivity: KeyboardInteractivity::None,
                        output_option: OutputOption::LastOutput,
                        events_transparent: true,
                        namespace: Some("candle-popup".into()),
                    },
                    id,
                })
            }
        };
        let generation = self.osd.as_ref().map_or(0, |osd| osd.generation);
        open.chain(Task::perform(tokio::time::sleep(SHOWN_FOR), move |()| Message::HideOsd(generation)))
    }

    pub fn hide_osd(&mut self, generation: u64) -> Task<Message> {
        match self.osd.take() {
            Some(osd) if osd.generation == generation => iced::window::close(osd.id),
            other => {
                self.osd = other;
                Task::none()
            }
        }
    }

    pub fn osd_view(&self, osd: &Osd) -> Element<'_, Message> {
        let (glyph, label, level) = match osd.kind {
            Kind::Volume { level, muted } => {
                let waves = match level as u8 {
                    _ if muted => None,
                    0 => None,
                    1..=33 => Some(1),
                    34..=66 => Some(2),
                    _ => Some(3),
                };
                (
                    glyphs::speaker(waves),
                    if muted { "Muted".to_owned() } else { format!("{level:.0}%") },
                    Some(level),
                )
            }
            Kind::Microphone { muted } => (
                glyphs::microphone(muted),
                if muted { "Microphone off" } else { "Microphone on" }.to_owned(),
                None,
            ),
            Kind::Brightness(level) => (glyphs::sun(), format!("{level:.0}%"), Some(level)),
        };
        let muted = matches!(osd.kind, Kind::Volume { muted: true, .. });
        let mut content = row![icon(glyph, 20.0, theme::text())].spacing(12).align_y(Alignment::Center);
        if let Some(level) = level {
            content = content.push(bar(if muted { 0.0 } else { level }));
            content = content.push(text(label).size(13).font(theme::FONT_MEDIUM).width(Length::Fixed(44.0)));
        } else {
            content = content.push(text(label).size(13).font(theme::FONT_MEDIUM));
        }
        let card = container(content)
            .padding([0, 18])
            .width(Length::Fixed(WIDTH))
            .height(Length::Fixed(HEIGHT))
            .align_y(Alignment::Center)
            .style(crate::taskbar::bubble(HEIGHT / 2.0));
        container(card).center(Length::Fill).into()
    }
}

/// A level bar: accent fill on a faint track.
fn bar<'a>(percent: f32) -> Element<'a, Message> {
    let filled = ((percent / 100.0).clamp(0.0, 1.0) * 1000.0).round() as u16;
    let mut track = row![];
    if filled > 0 {
        track = track.push(
            container(iced::widget::Space::new())
                .width(Length::FillPortion(filled))
                .height(Length::Fixed(4.0))
                .style(theme::indicator(theme::accent())),
        );
    }
    if filled < 1000 {
        track = track.push(iced::widget::Space::new().width(Length::FillPortion(1000 - filled)));
    }
    container(track)
        .width(Length::Fill)
        .height(Length::Fixed(4.0))
        .style(theme::indicator(theme::track()))
        .into()
}
