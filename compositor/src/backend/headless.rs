//! Headless backend: virtual outputs rendered with Pixman into memory.
//!
//! Used for automated tests and CI. It exercises the same protocol, window
//! management and render-element code as the real backends; only buffer
//! import is limited to shared memory. Set `LINDOS_HEADLESS_DUMP_DIR` to
//! have the latest frame of every output written there as a PNG.

use std::{collections::HashMap, path::PathBuf, time::Duration};

use anyhow::{Context, bail};
use smithay::{
    backend::{
        allocator::{Fourcc, dmabuf::Dmabuf},
        renderer::{
            Bind, ExportMem, ImportDma, ImportMemWl, Offscreen, damage::OutputDamageTracker,
            pixman::PixmanRenderer,
        },
    },
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        pixman::Image,
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
    },
    utils::{Physical, Rectangle, Size, Transform},
    wayland::presentation::Refresh,
};
use tracing::{info, warn};

use super::RenderResult;
use crate::{
    Cli,
    render::{CLEAR_COLOR, output_elements},
    state::Lindos,
};

const REFRESH_MHZ: i32 = 60_000;

struct HeadlessOutput {
    output: Output,
    buffer: Option<Image<'static, 'static>>,
    damage_tracker: OutputDamageTracker,
    rendered_once: bool,
}

pub struct Headless {
    renderer: PixmanRenderer,
    outputs: HashMap<String, HeadlessOutput>,
    dump_dir: Option<PathBuf>,
}

fn parse_size(s: &str) -> anyhow::Result<Size<i32, Physical>> {
    let (w, h) = s.split_once('x').context("size must look like 1920x1080")?;
    let (w, h): (i32, i32) = (w.trim().parse()?, h.trim().parse()?);
    if w <= 0 || h <= 0 || w > 16384 || h > 16384 {
        bail!("invalid output size {s}");
    }
    Ok((w, h).into())
}

impl Headless {
    pub fn new(cli: &Cli) -> anyhow::Result<Self> {
        let size = parse_size(&cli.headless_size)?;
        let renderer = PixmanRenderer::new().context("failed to create the Pixman renderer")?;
        let mut outputs = HashMap::new();
        for idx in 1..=cli.headless_outputs.max(1) {
            let name = format!("HEADLESS-{idx}");
            let output = Output::new(
                name.clone(),
                PhysicalProperties {
                    // 96 DPI, so automatic scale guessing yields 1.0.
                    size: ((size.w as f64 * 25.4 / 96.0) as i32, (size.h as f64 * 25.4 / 96.0) as i32).into(),
                    subpixel: Subpixel::Unknown,
                    make: "Lindos".into(),
                    model: "Headless".into(),
                    serial_number: idx.to_string(),
                },
            );
            let mode = Mode { size, refresh: REFRESH_MHZ };
            output.set_preferred(mode);
            output.change_current_state(Some(mode), Some(Transform::Normal), Some(Scale::Integer(1)), None);
            let damage_tracker = OutputDamageTracker::from_output(&output);
            outputs
                .insert(name, HeadlessOutput { output, buffer: None, damage_tracker, rendered_once: false });
        }
        let dump_dir = std::env::var_os("LINDOS_HEADLESS_DUMP_DIR").map(PathBuf::from);
        if let Some(dir) = &dump_dir {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        Ok(Self { renderer, outputs, dump_dir })
    }

    pub fn init(&mut self, lindos: &mut Lindos) -> anyhow::Result<()> {
        lindos.shm_state.update_formats(self.renderer.shm_formats());
        let mut names: Vec<_> = self.outputs.keys().cloned().collect();
        names.sort();
        for name in names {
            let output = self.outputs[&name].output.clone();
            if let Some(config) = lindos.config.output(&name) {
                let scale = config.scale.map(Scale::Fractional);
                output.change_current_state(None, Some(config.transform.into()), scale, None);
            }
            lindos.add_output(output, Duration::from_micros(1_000_000_000 / REFRESH_MHZ as u64));
        }
        info!(outputs = self.outputs.len(), "Headless backend ready");
        Ok(())
    }

    pub fn render(&mut self, lindos: &mut Lindos, output: &Output) -> RenderResult {
        let interval = Duration::from_micros(1_000_000_000 / REFRESH_MHZ as u64);
        let Some(target) = self.outputs.get_mut(&output.name()) else {
            return RenderResult::Skipped;
        };
        let Some(mode) = output.current_mode() else {
            return RenderResult::Skipped;
        };

        let buffer_size = mode.size.to_logical(1).to_buffer(1, Transform::Normal);
        let stale = target
            .buffer
            .as_ref()
            .is_none_or(|b| b.width() as i32 != buffer_size.w || b.height() as i32 != buffer_size.h);
        if stale {
            match self.renderer.create_buffer(Fourcc::Xrgb8888, buffer_size) {
                Ok(buffer) => {
                    target.buffer = Some(buffer);
                    target.rendered_once = false;
                }
                Err(err) => {
                    warn!("Failed to allocate headless buffer: {err}");
                    return RenderResult::Skipped;
                }
            }
        }
        let buffer = target.buffer.as_mut().unwrap();
        let mut framebuffer = match self.renderer.bind(buffer) {
            Ok(fb) => fb,
            Err(err) => {
                warn!("Failed to bind headless buffer: {err}");
                return RenderResult::Skipped;
            }
        };

        let elements = output_elements(lindos, &mut self.renderer, output, true);
        // The buffer keeps its contents between frames.
        let age = if target.rendered_once { 1 } else { 0 };
        let result = match target.damage_tracker.render_output(
            &mut self.renderer,
            &mut framebuffer,
            age,
            &elements,
            CLEAR_COLOR,
        ) {
            Ok(result) => result,
            Err(err) => {
                warn!("Headless render failed: {err:?}");
                return RenderResult::Skipped;
            }
        };
        target.rendered_once = true;
        let damaged = result.damage.is_some();
        let states = result.states;
        lindos.update_primary_scanout_output(output, &states);
        if !damaged {
            return RenderResult::NoDamage;
        }

        if let Some(dir) = &self.dump_dir {
            let path = dir.join(format!("{}.png", output.name()));
            if let Err(err) = dump_png(&mut self.renderer, &framebuffer, buffer_size, &path) {
                warn!("Failed to write {}: {err:#}", path.display());
            }
        }
        drop(framebuffer);

        let mut feedback = lindos.take_presentation_feedback(output, &states);
        feedback.presented(
            lindos.clock.now(),
            Refresh::fixed(interval),
            0,
            wp_presentation_feedback::Kind::empty(),
        );

        let output = output.clone();
        let _ = lindos.loop_handle.insert_source(Timer::from_duration(interval), move |_, _, state| {
            let now = state.lindos.clock.now().into();
            state.lindos.on_vblank(&output, now);
            TimeoutAction::Drop
        });
        RenderResult::Submitted
    }

    pub fn import_dmabuf(&mut self, dmabuf: &Dmabuf) -> bool {
        self.renderer.import_dmabuf(dmabuf, None).is_ok()
    }
}

fn dump_png(
    renderer: &mut PixmanRenderer,
    framebuffer: &<PixmanRenderer as smithay::backend::renderer::RendererSuper>::Framebuffer<'_>,
    size: Size<i32, smithay::utils::Buffer>,
    path: &std::path::Path,
) -> anyhow::Result<()> {
    let mapping = renderer.copy_framebuffer(framebuffer, Rectangle::from_size(size), Fourcc::Abgr8888)?;
    let pixels = renderer.map_texture(&mapping)?;
    let tmp = path.with_extension("png.tmp");
    {
        let file = std::fs::File::create(&tmp)?;
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), size.w as u32, size.h as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        // Xrgb sources leave alpha undefined; force opaque.
        let mut data = pixels.to_vec();
        for px in data.chunks_mut(4) {
            px[3] = 255;
        }
        writer.write_image_data(&data)?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_size;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("1920x1080").unwrap(), (1920, 1080).into());
        assert!(parse_size("0x10").is_err());
        assert!(parse_size("abc").is_err());
    }
}
