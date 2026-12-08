//! Headless backend: virtual outputs rendered into memory.
//!
//! Used for automated tests and CI. It exercises the same protocol, window
//! management and render-element code as the real backends; only buffer
//! import is limited to shared memory. Rendering uses OpenGL ES on an EGL
//! device (a software rasterizer such as llvmpipe is fine), so effects like
//! blur are exercised too; without EGL it falls back to Pixman. Set
//! `CANDLE_HEADLESS_RENDERER=pixman` to force the fallback, and
//! `CANDLE_HEADLESS_DUMP_DIR` to have the latest frame of every output written
//! there as a PNG.

use std::{collections::HashMap, path::PathBuf, time::Duration};

use anyhow::{Context, bail};
use smithay::{
    backend::{
        allocator::{Fourcc, dmabuf::Dmabuf},
        egl::{EGLContext, EGLDevice, EGLDisplay},
        renderer::{
            Bind, ExportMem, ImportDma, ImportMemWl, Offscreen, Texture,
            damage::OutputDamageTracker,
            gles::{GlesRenderer, GlesTexture},
            pixman::PixmanRenderer,
        },
    },
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        pixman::Image,
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
    },
    utils::{Buffer, Physical, Rectangle, Size, Transform},
    wayland::presentation::Refresh,
};
use tracing::{info, warn};

use super::RenderResult;
use crate::{
    Cli,
    render::{CLEAR_COLOR, CandleRenderer, output_elements},
    state::Candle,
};

const REFRESH_MHZ: i32 = 60_000;

// One renderer for the lifetime of the backend; boxing buys nothing.
#[allow(clippy::large_enum_variant)]
enum HeadlessRenderer {
    Gles(GlesRenderer),
    Pixman(PixmanRenderer),
}

enum Target {
    Gles(GlesTexture),
    Pixman(Image<'static, 'static>),
}

impl Target {
    fn size(&self) -> Size<i32, Buffer> {
        match self {
            Self::Gles(t) => t.size(),
            Self::Pixman(i) => (i.width() as i32, i.height() as i32).into(),
        }
    }
}

struct HeadlessOutput {
    output: Output,
    target: Option<Target>,
    damage_tracker: OutputDamageTracker,
    rendered_once: bool,
}

pub struct Headless {
    renderer: HeadlessRenderer,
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

/// An OpenGL ES renderer on the first EGL device that works, preferring
/// hardware over software rasterizers.
fn gles_renderer() -> anyhow::Result<GlesRenderer> {
    let mut devices: Vec<EGLDevice> = EGLDevice::enumerate().context("enumerating EGL devices")?.collect();
    devices.sort_by_key(EGLDevice::is_software);
    let mut last_err = anyhow::anyhow!("no EGL device");
    for device in devices {
        // SAFETY: the display and context are owned by the renderer, which
        // outlives every use of them.
        let attempt = unsafe { EGLDisplay::new(device) }
            .context("creating EGL display")
            .and_then(|display| EGLContext::new(&display).context("creating EGL context"))
            .and_then(|context| unsafe { GlesRenderer::new(context) }.context("creating GLES renderer"));
        match attempt {
            Ok(renderer) => return Ok(renderer),
            Err(err) => last_err = err,
        }
    }
    Err(last_err)
}

impl Headless {
    pub fn new(cli: &Cli) -> anyhow::Result<Self> {
        let size = parse_size(&cli.headless_size)?;
        let forced = std::env::var("CANDLE_HEADLESS_RENDERER").unwrap_or_default();
        let renderer = match forced.as_str() {
            "pixman" => HeadlessRenderer::Pixman(PixmanRenderer::new().context("creating Pixman renderer")?),
            "gles" => HeadlessRenderer::Gles(gles_renderer()?),
            _ => match gles_renderer() {
                Ok(renderer) => HeadlessRenderer::Gles(renderer),
                Err(err) => {
                    info!("OpenGL ES unavailable ({err:#}); rendering with Pixman, without effects");
                    HeadlessRenderer::Pixman(PixmanRenderer::new().context("creating Pixman renderer")?)
                }
            },
        };
        info!(
            renderer = if matches!(renderer, HeadlessRenderer::Gles(_)) { "gles" } else { "pixman" },
            "Headless renderer"
        );
        let mut outputs = HashMap::new();
        for idx in 1..=cli.headless_outputs.max(1) {
            let name = format!("HEADLESS-{idx}");
            let output = Output::new(
                name.clone(),
                PhysicalProperties {
                    // 96 DPI, so automatic scale guessing yields 1.0.
                    size: ((size.w as f64 * 25.4 / 96.0) as i32, (size.h as f64 * 25.4 / 96.0) as i32).into(),
                    subpixel: Subpixel::Unknown,
                    make: "Candle".into(),
                    model: "Headless".into(),
                    serial_number: idx.to_string(),
                },
            );
            let mode = Mode { size, refresh: REFRESH_MHZ };
            // A few smaller modes too, so mode changes can be tried.
            for (w, h) in [(1600, 900), (1280, 720)] {
                if (w, h) < (size.w, size.h) {
                    output.add_mode(Mode { size: (w, h).into(), refresh: REFRESH_MHZ });
                }
            }
            output.set_preferred(mode);
            output.change_current_state(Some(mode), Some(Transform::Normal), Some(Scale::Integer(1)), None);
            let damage_tracker = OutputDamageTracker::from_output(&output);
            outputs
                .insert(name, HeadlessOutput { output, target: None, damage_tracker, rendered_once: false });
        }
        let dump_dir = std::env::var_os("CANDLE_HEADLESS_DUMP_DIR").map(PathBuf::from);
        if let Some(dir) = &dump_dir {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        Ok(Self { renderer, outputs, dump_dir })
    }

    pub fn reconnect_output(&mut self, candle: &mut Candle, name: &str) {
        let Some(target) = self.outputs.get_mut(name) else {
            return;
        };
        let output = target.output.clone();
        if candle.output_state.contains_key(&output) {
            candle.remove_output(&output);
        }
        let config = candle.config.output(name).cloned();
        if config.as_ref().is_some_and(|c| !c.enable) {
            return;
        }
        let mode = config
            .as_ref()
            .and_then(|c| c.mode)
            .and_then(|wanted| {
                output
                    .modes()
                    .into_iter()
                    .find(|m| m.size == (wanted.width as i32, wanted.height as i32).into())
            })
            .or(output.preferred_mode());
        let transform = config.as_ref().map(|c| c.transform.into());
        let scale = config.as_ref().and_then(|c| c.scale).map(Scale::Fractional);
        output.change_current_state(mode, transform, scale, None);
        target.damage_tracker = OutputDamageTracker::from_output(&output);
        candle.add_output(output, Duration::from_micros(1_000_000_000 / REFRESH_MHZ as u64));
    }

    pub fn output_infos(&self, candle: &Candle) -> Vec<crate::displays::OutputInfo> {
        use crate::displays::{ModeInfo, OutputInfo};
        self.outputs
            .values()
            .map(|target| {
                let output = &target.output;
                if candle.output_state.contains_key(output) {
                    return OutputInfo::from_output(output, candle);
                }
                let props = output.physical_properties();
                let preferred = output.preferred_mode();
                OutputInfo {
                    name: output.name(),
                    make: props.make,
                    model: props.model,
                    serial: props.serial_number,
                    width_mm: props.size.w,
                    height_mm: props.size.h,
                    enabled: false,
                    modes: output
                        .modes()
                        .into_iter()
                        .map(|m| ModeInfo::new(m, Some(m) == preferred))
                        .collect(),
                    current_mode: None,
                    scale: 1.0,
                    transform: "normal",
                    x: 0,
                    y: 0,
                }
            })
            .collect()
    }

    pub fn init(&mut self, candle: &mut Candle) -> anyhow::Result<()> {
        let formats: Vec<_> = match &self.renderer {
            HeadlessRenderer::Gles(r) => r.shm_formats().collect(),
            HeadlessRenderer::Pixman(r) => r.shm_formats().collect(),
        };
        candle.shm_state.update_formats(formats);
        let mut names: Vec<_> = self.outputs.keys().cloned().collect();
        names.sort();
        for name in names {
            let output = self.outputs[&name].output.clone();
            if let Some(config) = candle.config.output(&name) {
                let scale = config.scale.map(Scale::Fractional);
                output.change_current_state(None, Some(config.transform.into()), scale, None);
            }
            candle.add_output(output, Duration::from_micros(1_000_000_000 / REFRESH_MHZ as u64));
        }
        info!(outputs = self.outputs.len(), "Headless backend ready");
        Ok(())
    }

    pub fn render(&mut self, candle: &mut Candle, output: &Output) -> RenderResult {
        let interval = Duration::from_micros(1_000_000_000 / REFRESH_MHZ as u64);
        let Some(target) = self.outputs.get_mut(&output.name()) else {
            return RenderResult::Skipped;
        };
        let Some(mode) = output.current_mode() else {
            return RenderResult::Skipped;
        };

        let buffer_size = mode.size.to_logical(1).to_buffer(1, Transform::Normal);
        if target.target.as_ref().is_none_or(|t| t.size() != buffer_size) {
            let created = match &mut self.renderer {
                HeadlessRenderer::Gles(r) => r
                    .create_buffer(Fourcc::Abgr8888, buffer_size)
                    .map(Target::Gles)
                    .map_err(|e| e.to_string()),
                HeadlessRenderer::Pixman(r) => r
                    .create_buffer(Fourcc::Xrgb8888, buffer_size)
                    .map(Target::Pixman)
                    .map_err(|e| e.to_string()),
            };
            match created {
                Ok(buffer) => {
                    target.target = Some(buffer);
                    target.rendered_once = false;
                }
                Err(err) => {
                    warn!("Failed to allocate headless buffer: {err}");
                    return RenderResult::Skipped;
                }
            }
        }

        let dump_path = self.dump_dir.as_ref().map(|dir| dir.join(format!("{}.png", output.name())));
        let result = match (&mut self.renderer, target.target.as_mut().unwrap()) {
            (HeadlessRenderer::Gles(renderer), Target::Gles(buffer)) => render_to(
                renderer,
                buffer,
                &mut target.damage_tracker,
                &mut target.rendered_once,
                candle,
                output,
                buffer_size,
                dump_path.as_deref(),
            ),
            (HeadlessRenderer::Pixman(renderer), Target::Pixman(buffer)) => render_to(
                renderer,
                buffer,
                &mut target.damage_tracker,
                &mut target.rendered_once,
                candle,
                output,
                buffer_size,
                dump_path.as_deref(),
            ),
            _ => unreachable!("target type always matches the renderer"),
        };
        let Some(states) = result else {
            return RenderResult::NoDamage;
        };

        let mut feedback = candle.take_presentation_feedback(output, &states);
        feedback.presented(
            candle.clock.now(),
            Refresh::fixed(interval),
            0,
            wp_presentation_feedback::Kind::empty(),
        );

        let output = output.clone();
        let _ = candle.loop_handle.insert_source(Timer::from_duration(interval), move |_, _, state| {
            let now = state.candle.clock.now().into();
            state.candle.on_vblank(&output, now);
            TimeoutAction::Drop
        });
        RenderResult::Submitted
    }

    pub fn capture(
        &mut self,
        candle: &mut Candle,
        target: &crate::screenshot::Target,
    ) -> anyhow::Result<crate::screenshot::Capture> {
        match &mut self.renderer {
            HeadlessRenderer::Gles(r) => crate::screenshot::capture::<_, GlesTexture>(r, candle, target),
            HeadlessRenderer::Pixman(r) => {
                crate::screenshot::capture::<_, Image<'static, 'static>>(r, candle, target)
            }
        }
    }

    pub fn import_dmabuf(&mut self, dmabuf: &Dmabuf) -> bool {
        match &mut self.renderer {
            HeadlessRenderer::Gles(r) => r.import_dmabuf(dmabuf, None).is_ok(),
            HeadlessRenderer::Pixman(r) => r.import_dmabuf(dmabuf, None).is_ok(),
        }
    }
}

/// Render one frame of `output` into `buffer`. Returns the element states
/// when something was drawn, `None` when nothing changed.
#[allow(clippy::too_many_arguments)]
fn render_to<R, T>(
    renderer: &mut R,
    buffer: &mut T,
    damage_tracker: &mut OutputDamageTracker,
    rendered_once: &mut bool,
    candle: &mut Candle,
    output: &Output,
    buffer_size: Size<i32, Buffer>,
    dump_path: Option<&std::path::Path>,
) -> Option<smithay::backend::renderer::element::RenderElementStates>
where
    R: CandleRenderer + Bind<T> + ExportMem,
    R::TextureId: Clone + Texture + Send + 'static,
{
    let elements = output_elements(candle, renderer, output, true);
    let mut framebuffer = match renderer.bind(buffer) {
        Ok(fb) => fb,
        Err(err) => {
            warn!("Failed to bind headless buffer: {err}");
            return None;
        }
    };
    // The buffer keeps its contents between frames.
    let age = if *rendered_once { 1 } else { 0 };
    let result = match damage_tracker.render_output(renderer, &mut framebuffer, age, &elements, CLEAR_COLOR) {
        Ok(result) => result,
        Err(err) => {
            warn!("Headless render failed: {err:?}");
            return None;
        }
    };
    *rendered_once = true;
    let damaged = result.damage.is_some();
    let states = result.states;
    candle.update_primary_scanout_output(output, &states);
    if !damaged {
        return None;
    }
    if let Some(path) = dump_path
        && let Err(err) = dump_png(renderer, &framebuffer, buffer_size, path)
    {
        warn!("Failed to write {}: {err:#}", path.display());
    }
    Some(states)
}

fn dump_png<R: ExportMem>(
    renderer: &mut R,
    framebuffer: &R::Framebuffer<'_>,
    size: Size<i32, Buffer>,
    path: &std::path::Path,
) -> anyhow::Result<()> {
    let mapping = renderer
        .copy_framebuffer(framebuffer, Rectangle::from_size(size), Fourcc::Abgr8888)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let pixels = renderer.map_texture(&mapping).map_err(|e| anyhow::anyhow!("{e}"))?;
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
