//! Nested backend: runs Candle in a window of another Wayland or X11
//! session. Intended for development of the compositor and the shell.

use std::time::Duration;

use anyhow::{Context, anyhow};
use smithay::{
    backend::{
        allocator::dmabuf::Dmabuf,
        egl::EGLDevice,
        renderer::{
            ImportDma, ImportEgl, ImportMemWl,
            damage::{Error as DamageError, OutputDamageTracker},
            gles::GlesRenderer,
        },
        winit::{self, WinitEvent, WinitGraphicsBackend},
    },
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::{
            LoopHandle,
            timer::{TimeoutAction, Timer},
        },
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        winit::{
            dpi::{LogicalSize, PhysicalPosition},
            monitor::Fullscreen,
            window::WindowAttributes,
        },
    },
    utils::Transform,
    wayland::{dmabuf::DmabufFeedbackBuilder, presentation::Refresh},
};
use tracing::{error, info, warn};

use super::RenderResult;
use crate::{
    render::{CLEAR_COLOR, output_elements},
    state::{Candle, State},
};

const REFRESH_MHZ: i32 = 60_000;

pub struct Winit {
    backend: WinitGraphicsBackend<GlesRenderer>,
    output: Output,
    damage_tracker: OutputDamageTracker,
}

impl Winit {
    pub fn new(loop_handle: &LoopHandle<'static, State>) -> anyhow::Result<Self> {
        let attributes = WindowAttributes::default()
            .with_title("Candle (nested)")
            .with_surface_size(LogicalSize::new(1440.0, 900.0))
            .with_visible(true);
        let (backend, winit_loop) = winit::init_from_attributes::<GlesRenderer>(attributes)
            .map_err(|err| anyhow!("{err}"))
            .context("failed to initialize the winit backend")?;
        if std::env::var_os("CANDLE_WINIT_FULLSCREEN").is_some() {
            cover_screen(&backend);
        }

        let size = backend.window_size();
        let mode = Mode { size, refresh: REFRESH_MHZ };
        let output = Output::new(
            "winit-1".to_owned(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "Candle".into(),
                model: "Nested".into(),
                serial_number: "0".into(),
            },
        );
        // The EGL framebuffer is upside down relative to Wayland's origin.
        output.change_current_state(Some(mode), Some(Transform::Flipped180), None, None);
        output.set_preferred(mode);
        let damage_tracker = OutputDamageTracker::from_output(&output);

        loop_handle
            .insert_source(winit_loop, |event, _, state| match event {
                WinitEvent::Resized { size, .. } => {
                    let State { backend, candle } = state;
                    let super::Backend::Winit(winit) = backend else {
                        return;
                    };
                    let mode = Mode { size, refresh: REFRESH_MHZ };
                    winit.output.change_current_state(Some(mode), None, None, None);
                    winit.output.set_preferred(mode);
                    candle.on_outputs_changed();
                }
                WinitEvent::Input(event) => crate::input::process_input_event(state, event),
                WinitEvent::Focus(false) => crate::input::release_all_keys(state),
                WinitEvent::Focus(true) => {}
                WinitEvent::Redraw => state.candle.queue_redraw_all(),
                WinitEvent::CloseRequested => state.candle.loop_signal.stop(),
            })
            .map_err(|err| anyhow!("failed to register the winit event source: {err}"))?;

        Ok(Self { backend, output, damage_tracker })
    }

    pub fn init(&mut self, candle: &mut Candle) -> anyhow::Result<()> {
        let renderer = self.backend.renderer();
        candle.shm_state.update_formats(renderer.shm_formats());

        // linux-dmabuf v4+ (with feedback) needs the render node. Mesa's EGL
        // (used by Avalonia's default WSI swapchain) requires it.
        let render_node = EGLDevice::device_for_display(renderer.egl_context().display())
            .ok()
            .and_then(|device| device.try_get_render_node().ok().flatten());
        let formats = renderer.dmabuf_formats();
        let global = match render_node {
            Some(node) => {
                let feedback = DmabufFeedbackBuilder::new(node.dev_id(), formats)
                    .build()
                    .context("failed to build dmabuf feedback")?;
                candle
                    .dmabuf_state
                    .create_global_with_default_feedback::<State>(&candle.display_handle, &feedback)
            }
            None => {
                warn!("No render node for the host EGL display; exposing linux-dmabuf v3 only");
                candle.dmabuf_state.create_global::<State>(&candle.display_handle, formats)
            }
        };
        candle.dmabuf_global = Some(global);

        if let Err(err) = renderer.bind_wl_display(&candle.display_handle) {
            info!("EGL wl_display binding unavailable: {err}");
        }

        // We draw our own cursor, so hide the host's.
        self.backend.window().set_cursor_visible(false);

        candle.add_output(self.output.clone(), Duration::from_micros(1_000_000_000 / REFRESH_MHZ as u64));
        Ok(())
    }

    pub fn capture(
        &mut self,
        candle: &mut Candle,
        target: &crate::screenshot::Target,
    ) -> anyhow::Result<crate::screenshot::Capture> {
        crate::screenshot::capture::<_, smithay::backend::renderer::gles::GlesTexture>(
            self.backend.renderer(),
            candle,
            target,
        )
    }

    pub fn render(&mut self, candle: &mut Candle, output: &Output) -> RenderResult {
        let interval = Duration::from_micros(1_000_000_000 / REFRESH_MHZ as u64);

        let age = self.backend.buffer_age().unwrap_or(0);
        let damage_tracker = &mut self.damage_tracker;
        let result =
            self.backend.bind().map_err(|e| anyhow!("{e}")).and_then(|(renderer, mut framebuffer)| {
                let elements = output_elements(candle, renderer, output, true);
                damage_tracker
                    .render_output(renderer, &mut framebuffer, age, &elements, CLEAR_COLOR)
                    .map(|res| (res.damage.cloned(), res.states))
                    .map_err(|err| match err {
                        DamageError::Rendering(err) => anyhow!("rendering failed: {err}"),
                        DamageError::OutputNoMode(_) => anyhow!("output has no mode"),
                    })
            });

        let (damage, states) = match result {
            Ok(result) => result,
            Err(err) => {
                error!("Failed to render: {err:#}");
                return RenderResult::Skipped;
            }
        };
        candle.update_primary_scanout_output(output, &states);

        let Some(damage) = damage else {
            return RenderResult::NoDamage;
        };
        if let Err(err) = self.backend.submit(Some(&damage)) {
            warn!("Failed to submit frame: {err}");
            return RenderResult::Skipped;
        }

        let mut feedback = candle.take_presentation_feedback(output, &states);
        feedback.presented(
            candle.clock.now(),
            Refresh::fixed(interval),
            0,
            wp_presentation_feedback::Kind::Vsync,
        );

        // The host compositor paces us through eglSwapBuffers; emulate the
        // vblank one refresh interval later.
        let output = output.clone();
        let _ = candle.loop_handle.insert_source(Timer::from_duration(interval), move |_, _, state| {
            let now = state.candle.clock.now().into();
            state.candle.on_vblank(&output, now);
            TimeoutAction::Drop
        });
        RenderResult::Submitted
    }

    pub fn import_dmabuf(&mut self, dmabuf: &Dmabuf) -> bool {
        self.backend.renderer().import_dmabuf(dmabuf, None).is_ok()
    }
}

/// Cover the whole screen: for running as the desktop under a bare X server
/// (`CANDLE_WINIT_FULLSCREEN=1 startx candle-session`), as in virtual machines
/// whose GPU has no KMS driver (FreeBSD's drm-kmod covers Intel, AMD and
/// Radeon). Without a window manager the fullscreen hint alone does nothing,
/// so the window also moves to the corner and takes the screen's size.
fn cover_screen(backend: &WinitGraphicsBackend<GlesRenderer>) {
    let window = backend.window();
    if let Some(mode) = window.current_monitor().and_then(|monitor| monitor.current_video_mode()) {
        window.set_outer_position(PhysicalPosition::new(0, 0).into());
        let _ = window.request_surface_size(mode.size().into());
    }
    window.set_fullscreen(Some(Fullscreen::Borderless(None)));
}
