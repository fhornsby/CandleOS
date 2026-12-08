//! Backends own the display hardware (or its stand-in) and the renderer.

mod edid;
pub mod headless;
pub mod udev;
pub mod winit;

use smithay::{
    backend::allocator::dmabuf::Dmabuf,
    input::keyboard::LedState,
    output::Output,
    reexports::{calloop::LoopHandle, wayland_server::protocol::wl_surface::WlSurface},
};

use crate::{
    BackendKind, Cli,
    state::{Candle, State},
};

/// Outcome of rendering one output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderResult {
    /// A frame was queued; a vblank event will follow.
    Submitted,
    /// Nothing changed on screen; no frame was queued.
    NoDamage,
    /// Rendering was not possible right now (session inactive, ...).
    Skipped,
}

// Exactly one backend exists for the lifetime of the process.
#[allow(clippy::large_enum_variant)]
pub enum Backend {
    Udev(udev::Udev),
    Winit(winit::Winit),
    Headless(headless::Headless),
}

impl Backend {
    pub fn new(
        kind: BackendKind,
        cli: &Cli,
        loop_handle: &LoopHandle<'static, State>,
    ) -> anyhow::Result<Self> {
        Ok(match kind {
            BackendKind::Udev => Self::Udev(udev::Udev::new(loop_handle)?),
            BackendKind::Winit => Self::Winit(winit::Winit::new(loop_handle)?),
            BackendKind::Headless => Self::Headless(headless::Headless::new(cli)?),
        })
    }

    /// Create outputs and backend-dependent globals (dmabuf, syncobj, ...).
    pub fn init(&mut self, candle: &mut Candle) -> anyhow::Result<()> {
        match self {
            Self::Udev(b) => b.init(candle),
            Self::Winit(b) => b.init(candle),
            Self::Headless(b) => b.init(candle),
        }
    }

    /// Turn an output off and on again so its configuration (mode, on or
    /// off) applies anew.
    pub fn reconnect_output(&mut self, candle: &mut Candle, name: &str) {
        match self {
            Self::Udev(b) => b.reconnect_output(candle, name),
            Self::Headless(b) => b.reconnect_output(candle, name),
            Self::Winit(_) => {
                let output = candle.space.outputs().find(|o| o.name() == name).cloned();
                if let Some(output) = output {
                    candle.reconfigure_output(&output);
                }
            }
        }
    }

    /// Every connected display, on or off, for the settings app.
    pub fn output_infos(&self, candle: &Candle) -> Vec<crate::displays::OutputInfo> {
        match self {
            Self::Udev(b) => b.output_infos(candle),
            Self::Headless(b) => b.output_infos(candle),
            Self::Winit(_) => {
                candle.space.outputs().map(|o| crate::displays::OutputInfo::from_output(o, candle)).collect()
            }
        }
    }

    /// Tint every display for Night Shift (only real screens have gamma).
    pub fn set_color_temperature(&mut self, kelvin: u32) {
        if let Self::Udev(b) = self {
            b.set_color_temperature(kelvin);
        }
    }

    /// Switch every output off (DPMS) or back on. Only real screens can;
    /// elsewhere rendering just stops while they are "off".
    pub fn set_screens_on(&mut self, on: bool) {
        if let Self::Udev(b) = self {
            b.set_screens_on(on);
        }
    }

    /// Apply changed input settings (libinput devices exist only on udev).
    pub fn configure_input_devices(&mut self, config: &crate::config::Config) {
        if let Self::Udev(b) = self {
            b.configure_input_devices(config);
        }
    }

    pub fn seat_name(&self) -> String {
        match self {
            Self::Udev(b) => b.seat_name(),
            Self::Winit(_) | Self::Headless(_) => "seat0".to_owned(),
        }
    }

    pub fn render(&mut self, candle: &mut Candle, output: &Output) -> RenderResult {
        // Nothing to show while the screens are off; the first input
        // turns them on and redraws.
        if candle.screens_off {
            return RenderResult::Skipped;
        }
        match self {
            Self::Udev(b) => b.render(candle, output),
            Self::Winit(b) => b.render(candle, output),
            Self::Headless(b) => b.render(candle, output),
        }
    }

    /// Import client buffers as soon as they are committed, so the upload
    /// does not delay the next frame.
    pub fn early_import(&mut self, surface: &WlSurface) {
        if let Self::Udev(b) = self {
            b.early_import(surface);
        }
    }

    /// Render an output or a window offscreen and read it back.
    pub fn capture(
        &mut self,
        candle: &mut Candle,
        target: &crate::screenshot::Target,
    ) -> anyhow::Result<crate::screenshot::Capture> {
        match self {
            Self::Udev(b) => b.capture(candle, target),
            Self::Winit(b) => b.capture(candle, target),
            Self::Headless(b) => b.capture(candle, target),
        }
    }

    /// Where screen sharing can get GPU buffers: only when the screens are
    /// drawn on a real GPU we allocate on.
    pub fn screencast_gpu(&mut self) -> Option<crate::screencast::GpuBuffers> {
        match self {
            Self::Udev(b) => b.screencast_gpu(),
            Self::Winit(_) | Self::Headless(_) => None,
        }
    }

    /// Render an output or a window into a GPU buffer (screen sharing).
    pub fn render_to_dmabuf(
        &mut self,
        candle: &mut Candle,
        target: &crate::screenshot::Target,
        dmabuf: &mut Dmabuf,
    ) -> anyhow::Result<()> {
        match self {
            Self::Udev(b) => b.render_to_dmabuf(candle, target, dmabuf),
            Self::Winit(_) | Self::Headless(_) => anyhow::bail!("no GPU buffers here"),
        }
    }

    pub fn import_dmabuf(&mut self, dmabuf: &Dmabuf) -> bool {
        match self {
            Self::Udev(b) => b.import_dmabuf(dmabuf),
            Self::Winit(b) => b.import_dmabuf(dmabuf),
            Self::Headless(b) => b.import_dmabuf(dmabuf),
        }
    }

    pub fn update_led_state(&mut self, led_state: LedState) {
        if let Self::Udev(b) = self {
            b.update_led_state(led_state);
        }
    }

    pub fn change_vt(&mut self, vt: i32) {
        if let Self::Udev(b) = self {
            b.change_vt(vt);
        }
    }

    /// Nested in another compositor: absolute pointer positions are
    /// relative to our single window.
    pub fn is_windowed(&self) -> bool {
        matches!(self, Self::Winit(_))
    }
}
