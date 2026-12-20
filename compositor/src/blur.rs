//! Background blur ("vibrancy") behind translucent surfaces.
//!
//! Blur is computed before a frame is drawn, not inside it, so that it works
//! the same with every renderer that can run OpenGL ES (Smithay's multi-GPU
//! renderer gives no access to its GL frame):
//!
//! 1. Everything below the blurred surface, within the blur area plus a
//!    margin for the kernel, is rendered into an offscreen texture. A damage
//!    tracker per blur area tells whether anything there changed; if not, the
//!    previous result is reused and the output sees no damage.
//! 2. The surface itself is rendered into a second texture whose alpha is
//!    the mask: blur shows where the surface is translucent rather than fully
//!    transparent, which gives exact rounded corners for free.
//! 3. Dual Kawase blur (down- then up-sampling, as in KWin and Hyprland), a
//!    saturation boost and a little noise against banding, masked, written
//!    into a result texture.
//! 4. The result is an ordinary texture element placed right below the
//!    surface.
//!
//! Renderers without OpenGL ES (Pixman) draw no blur; surfaces are then just
//! translucent.

use std::{collections::HashMap, ffi::CString};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Color32F, Frame, Renderer, Texture,
            damage::OutputDamageTracker,
            element::{
                Element, Id, Kind, RenderElement,
                utils::{Relocate, RelocateRenderElement},
            },
            gles::{GlesRenderer, GlesTexture, ffi},
            utils::{CommitCounter, DamageSet, OpaqueRegions},
        },
    },
    utils::{Buffer as BufferCoords, Physical, Point, Rectangle, Scale, Size, Transform},
};
use tracing::{debug, warn};

use crate::{
    config::BlurConfig,
    render::{CLEAR_COLOR, CandleRenderer, OutputRenderElement},
};

/// Where the blur shows, in output-local physical pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct BlurMask {
    /// Blur is fully visible where the surface alpha reaches `alpha_high`
    /// and invisible below `alpha_low`. Policy blur uses a threshold so that
    /// client-side shadows stay unblurred; protocol blur uses (0, ~0) so the
    /// region is honoured wherever the surface draws anything.
    pub alpha_low: f32,
    pub alpha_high: f32,
    /// Additionally limit the blur to these rectangles (empty: no limit).
    pub rects: Vec<Rectangle<i32, Physical>>,
}

/// A request to blur behind one surface on one output.
#[derive(Debug, Clone)]
pub struct BlurRequest {
    /// Stable identity of the surface, for caching between frames.
    pub key: u64,
    /// Bounding box of the blur, output-local physical pixels.
    pub area: Rectangle<i32, Physical>,
    pub mask: BlurMask,
    /// How much of it shows: the surface's own opacity, as it fades in or out.
    pub alpha: f32,
}

const MAX_RECTS: usize = 16;

/// Cached state of one blur area.
pub struct BlurCache {
    /// Area rendered offscreen: the blur area grown by the kernel margin.
    capture: Rectangle<i32, Physical>,
    below: GlesTexture,
    below_tracker: OutputDamageTracker,
    below_age: usize,
    mask: GlesTexture,
    mask_tracker: OutputDamageTracker,
    mask_age: usize,
    levels: Vec<GlesTexture>,
    result: GlesTexture,
    params: (BlurConfig, BlurMask),
    /// The opacity it was last drawn at: a change is a change to draw.
    alpha: f32,
    id: Id,
    commit: CommitCounter,
    valid: bool,
    used: bool,
}

/// Per-output blur caches, keyed by surface.
#[derive(Default)]
pub struct BlurCaches(HashMap<u64, BlurCache>);

impl std::fmt::Debug for BlurCaches {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlurCaches").field("areas", &self.0.len()).finish()
    }
}

impl BlurCaches {
    pub fn begin_frame(&mut self) {
        for cache in self.0.values_mut() {
            cache.used = false;
        }
    }

    /// Drop caches of surfaces that no longer need blur on this output.
    pub fn end_frame(&mut self) {
        self.0.retain(|_, cache| cache.used);
    }
}

/// The blurred backdrop of one surface: a premultiplied texture whose alpha
/// is the mask.
#[derive(Debug)]
pub struct BlurElement<T> {
    id: Id,
    commit: CommitCounter,
    texture: T,
    geometry: Rectangle<i32, Physical>,
    alpha: f32,
}

impl<T: Texture> Element for BlurElement<T> {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        Rectangle::from_size(self.texture.size()).to_f64()
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.geometry
    }

    fn damage_since(&self, _scale: Scale<f64>, commit: Option<CommitCounter>) -> DamageSet<i32, Physical> {
        if commit == Some(self.commit) {
            DamageSet::default()
        } else {
            DamageSet::from_slice(&[Rectangle::from_size(self.geometry.size)])
        }
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::default()
    }

    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl<R> RenderElement<R> for BlurElement<R::TextureId>
where
    R: Renderer,
    R::TextureId: Texture,
{
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&smithay::utils::user_data::UserDataMap>,
    ) -> Result<(), R::Error> {
        frame.render_texture_from_to(
            &self.texture,
            src,
            dst,
            damage,
            opaque_regions,
            Transform::Normal,
            self.alpha,
        )
    }
}

/// Kernel reach of the configured blur, in physical pixels.
fn margin(config: &BlurConfig) -> i32 {
    (config.offset * 2f32.powi(config.passes as i32 + 1)).ceil() as i32
}

/// Produce the blur element for `request`, or `None` if the renderer has
/// no OpenGL ES or anything fails (the surface is then simply translucent).
///
/// `below` are the elements under the surface (front to back), `surface`
/// the surface's own elements, used for the alpha mask.
#[allow(clippy::too_many_arguments)]
pub fn blur_element<R>(
    renderer: &mut R,
    caches: &mut BlurCaches,
    config: &BlurConfig,
    request: &BlurRequest,
    below: &[OutputRenderElement<R>],
    surface: &[OutputRenderElement<R>],
    output_size: Size<i32, Physical>,
    scale: Scale<f64>,
) -> Option<OutputRenderElement<R>>
where
    R: CandleRenderer,
    R::TextureId: Clone + Texture + Send + 'static,
{
    if !renderer.supports_blur() {
        return None;
    }
    let output_rect = Rectangle::from_size(output_size);
    let area = request.area.intersection(output_rect)?;
    let capture = {
        let m = margin(config);
        let mut grown = area;
        grown.loc -= Point::from((m, m));
        grown.size += Size::from((2 * m, 2 * m));
        grown.intersection(output_rect)?
    };

    let cache = match caches.0.get_mut(&request.key) {
        Some(cache) if cache.capture == capture => cache,
        _ => {
            let cache = match BlurCache::new(renderer, capture, config, scale) {
                Ok(cache) => cache,
                Err(err) => {
                    warn!("Cannot set up blur: {err:#}");
                    return None;
                }
            };
            caches.0.insert(request.key, cache);
            caches.0.get_mut(&request.key).unwrap()
        }
    };
    cache.used = true;

    if let Err(err) = cache.update(renderer, config, request, below, surface) {
        warn!("Blur failed: {err:#}");
        return None;
    }
    let alpha = request.alpha.clamp(0.0, 1.0);
    if alpha != cache.alpha {
        cache.alpha = alpha;
        cache.commit.increment();
    }
    let texture = renderer.import_gles_texture(cache.result.clone())?;
    Some(OutputRenderElement::Blur(BlurElement {
        id: cache.id.clone(),
        commit: cache.commit,
        texture,
        geometry: capture,
        alpha,
    }))
}

impl BlurCache {
    fn new<R: CandleRenderer>(
        renderer: &mut R,
        capture: Rectangle<i32, Physical>,
        config: &BlurConfig,
        scale: Scale<f64>,
    ) -> anyhow::Result<Self> {
        let size = capture.size.to_logical(1).to_buffer(1, Transform::Normal);
        let mut create = |size: Size<i32, BufferCoords>| renderer.create_gles_texture(size);
        let below = create(size)?;
        let mask = create(size)?;
        let result = create(size)?;
        let mut levels = Vec::new();
        let mut level_size = size;
        for _ in 0..config.passes {
            level_size = ((level_size.w / 2).max(1), (level_size.h / 2).max(1)).into();
            levels.push(create(level_size)?);
        }
        let tracker = || OutputDamageTracker::new(capture.size, scale, Transform::Normal);
        Ok(Self {
            capture,
            below,
            below_tracker: tracker(),
            below_age: 0,
            mask,
            mask_tracker: tracker(),
            mask_age: 0,
            levels,
            result,
            params: (config.clone(), BlurMask { alpha_low: -1.0, alpha_high: -1.0, rects: Vec::new() }),
            alpha: 1.0,
            id: Id::new(),
            commit: CommitCounter::default(),
            valid: false,
            used: true,
        })
    }

    fn update<R>(
        &mut self,
        renderer: &mut R,
        config: &BlurConfig,
        request: &BlurRequest,
        below: &[OutputRenderElement<R>],
        surface: &[OutputRenderElement<R>],
    ) -> anyhow::Result<()>
    where
        R: CandleRenderer,
        R::TextureId: Clone + Texture + Send + 'static,
    {
        let offset = Point::from((-self.capture.loc.x, -self.capture.loc.y));
        fn relocate<E: Element>(
            elements: &[E],
            offset: Point<i32, Physical>,
        ) -> Vec<RelocateRenderElement<&E>> {
            elements
                .iter()
                .map(|e| RelocateRenderElement::from_element(e, offset, Relocate::Relative))
                .collect()
        }

        let below_damaged = renderer.render_offscreen(
            &mut self.below,
            &mut self.below_tracker,
            self.below_age,
            &relocate(below, offset),
            CLEAR_COLOR,
        )?;
        self.below_age = 1;
        let mask_damaged = renderer.render_offscreen(
            &mut self.mask,
            &mut self.mask_tracker,
            self.mask_age,
            &relocate(surface, offset),
            Color32F::TRANSPARENT,
        )?;
        self.mask_age = 1;

        let params = (config.clone(), request.mask.clone());
        if self.valid && !below_damaged && !mask_damaged && self.params == params {
            return Ok(());
        }
        self.params = params;

        let gles = renderer.gles().ok_or_else(|| anyhow::anyhow!("no OpenGL ES renderer"))?;
        let capture = self.capture;
        // More rectangles than the shader takes (a region following rounded
        // corners row by row has dozens): the box round them all instead, so
        // none is left unblurred. The alpha mask still keeps blur off what
        // the surface leaves clear, its rounded corners and shadow.
        let all = [request.area];
        let rects = if request.mask.rects.len() > MAX_RECTS { &all[..] } else { &request.mask.rects[..] };
        let rects: Vec<[f32; 4]> = rects
            .iter()
            .map(|r| {
                [
                    (r.loc.x - capture.loc.x) as f32 / capture.size.w as f32,
                    (r.loc.y - capture.loc.y) as f32 / capture.size.h as f32,
                    (r.loc.x + r.size.w - capture.loc.x) as f32 / capture.size.w as f32,
                    (r.loc.y + r.size.h - capture.loc.y) as f32 / capture.size.h as f32,
                ]
            })
            .collect();
        let finish = FinishParams {
            alpha_low: request.mask.alpha_low,
            alpha_high: request.mask.alpha_high.max(request.mask.alpha_low + 1e-4),
            saturation: config.saturation,
            brightness: config.brightness,
            noise: config.noise,
            rects,
        };
        run_passes(gles, &self.below, &self.levels, &self.mask, &self.result, config.offset, &finish)?;
        self.valid = true;
        self.commit.increment();
        debug!(area = ?request.area, "Blur updated");
        Ok(())
    }
}

/// Create an RGBA texture suitable as blur input or output.
pub fn create_texture(
    renderer: &mut GlesRenderer,
    size: Size<i32, BufferCoords>,
) -> anyhow::Result<GlesTexture> {
    use smithay::backend::renderer::Offscreen;
    Ok(Offscreen::<GlesTexture>::create_buffer(renderer, Fourcc::Abgr8888, size)?)
}

struct FinishParams {
    alpha_low: f32,
    alpha_high: f32,
    saturation: f32,
    brightness: f32,
    noise: f32,
    rects: Vec<[f32; 4]>,
}

const VERTEX: &str = r#"#version 100
attribute vec2 position;
varying vec2 v_uv;
void main() {
    v_uv = position;
    gl_Position = vec4(position * 2.0 - 1.0, 0.0, 1.0);
}
"#;

const DOWN: &str = r#"#version 100
precision highp float;
varying vec2 v_uv;
uniform sampler2D tex;
uniform vec2 halfpixel;
uniform float offset;
void main() {
    vec2 d = halfpixel * offset;
    vec4 sum = texture2D(tex, v_uv) * 4.0;
    sum += texture2D(tex, v_uv - d);
    sum += texture2D(tex, v_uv + d);
    sum += texture2D(tex, v_uv + vec2(d.x, -d.y));
    sum += texture2D(tex, v_uv - vec2(d.x, -d.y));
    gl_FragColor = sum / 8.0;
}
"#;

const UP_KERNEL: &str = r#"
vec4 upsample(sampler2D t, vec2 uv, vec2 halfpixel, float offset) {
    vec2 d = halfpixel * offset;
    vec4 sum = texture2D(t, uv + vec2(-d.x * 2.0, 0.0));
    sum += texture2D(t, uv + vec2(-d.x, d.y)) * 2.0;
    sum += texture2D(t, uv + vec2(0.0, d.y * 2.0));
    sum += texture2D(t, uv + vec2(d.x, d.y)) * 2.0;
    sum += texture2D(t, uv + vec2(d.x * 2.0, 0.0));
    sum += texture2D(t, uv + vec2(d.x, -d.y)) * 2.0;
    sum += texture2D(t, uv + vec2(0.0, -d.y * 2.0));
    sum += texture2D(t, uv + vec2(-d.x, -d.y)) * 2.0;
    return sum / 12.0;
}
"#;

fn up_shader() -> String {
    format!(
        r#"#version 100
precision highp float;
varying vec2 v_uv;
uniform sampler2D tex;
uniform vec2 halfpixel;
uniform float offset;
{UP_KERNEL}
void main() {{
    gl_FragColor = upsample(tex, v_uv, halfpixel, offset);
}}
"#
    )
}

fn finish_shader() -> String {
    format!(
        r#"#version 100
precision highp float;
varying vec2 v_uv;
uniform sampler2D tex;
uniform sampler2D mask;
uniform vec2 halfpixel;
uniform float offset;
uniform float alpha_low;
uniform float alpha_high;
uniform float saturation;
uniform float brightness;
uniform float noise;
uniform int rect_count;
uniform vec4 rects[{MAX_RECTS}];
{UP_KERNEL}
float hash(vec2 p) {{
    vec3 p3 = fract(vec3(p.xyx) * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return fract((p3.x + p3.y) * p3.z);
}}
void main() {{
    float m = smoothstep(alpha_low, alpha_high, texture2D(mask, v_uv).a);
    if (rect_count > 0) {{
        float inside = 0.0;
        for (int i = 0; i < {MAX_RECTS}; i++) {{
            if (i >= rect_count) break;
            vec4 r = rects[i];
            if (v_uv.x >= r.x && v_uv.y >= r.y && v_uv.x < r.z && v_uv.y < r.w) inside = 1.0;
        }}
        m *= inside;
    }}
    if (m <= 0.0) {{
        gl_FragColor = vec4(0.0);
        return;
    }}
    vec3 c = upsample(tex, v_uv, halfpixel, offset).rgb;
    float luma = dot(c, vec3(0.2126, 0.7152, 0.0722));
    c = mix(vec3(luma), c, saturation) * brightness;
    c += (hash(gl_FragCoord.xy) - 0.5) * noise;
    c = clamp(c, 0.0, 1.0);
    gl_FragColor = vec4(c * m, m);
}}
"#
    )
}

/// Compiled blur programs, one set per GL context.
struct Programs {
    down: Program,
    up: Program,
    finish: Program,
}

struct Program {
    id: ffi::types::GLuint,
    position: ffi::types::GLint,
    tex: ffi::types::GLint,
    mask: ffi::types::GLint,
    halfpixel: ffi::types::GLint,
    offset: ffi::types::GLint,
    alpha_low: ffi::types::GLint,
    alpha_high: ffi::types::GLint,
    saturation: ffi::types::GLint,
    brightness: ffi::types::GLint,
    noise: ffi::types::GLint,
    rect_count: ffi::types::GLint,
    rects: ffi::types::GLint,
}

unsafe fn compile(
    gl: &ffi::Gles2,
    kind: ffi::types::GLenum,
    src: &str,
) -> anyhow::Result<ffi::types::GLuint> {
    unsafe {
        let shader = gl.CreateShader(kind);
        let src = CString::new(src)?;
        gl.ShaderSource(shader, 1, &src.as_ptr(), std::ptr::null());
        gl.CompileShader(shader);
        let mut ok = 0;
        gl.GetShaderiv(shader, ffi::COMPILE_STATUS, &mut ok);
        if ok == 0 {
            let mut log = vec![0u8; 4096];
            let mut len = 0;
            gl.GetShaderInfoLog(shader, log.len() as i32, &mut len, log.as_mut_ptr() as *mut _);
            gl.DeleteShader(shader);
            anyhow::bail!("shader: {}", String::from_utf8_lossy(&log[..len.max(0) as usize]));
        }
        Ok(shader)
    }
}

unsafe fn link(gl: &ffi::Gles2, fragment: &str) -> anyhow::Result<Program> {
    unsafe {
        let vs = compile(gl, ffi::VERTEX_SHADER, VERTEX)?;
        let fs = compile(gl, ffi::FRAGMENT_SHADER, fragment)?;
        let id = gl.CreateProgram();
        gl.AttachShader(id, vs);
        gl.AttachShader(id, fs);
        gl.LinkProgram(id);
        gl.DetachShader(id, vs);
        gl.DetachShader(id, fs);
        gl.DeleteShader(vs);
        gl.DeleteShader(fs);
        let mut ok = 0;
        gl.GetProgramiv(id, ffi::LINK_STATUS, &mut ok);
        if ok == 0 {
            gl.DeleteProgram(id);
            anyhow::bail!("failed to link blur program");
        }
        let uniform = |name: &str| {
            let name = CString::new(name).unwrap();
            gl.GetUniformLocation(id, name.as_ptr())
        };
        let position = {
            let name = CString::new("position").unwrap();
            gl.GetAttribLocation(id, name.as_ptr())
        };
        Ok(Program {
            id,
            position,
            tex: uniform("tex"),
            mask: uniform("mask"),
            halfpixel: uniform("halfpixel"),
            offset: uniform("offset"),
            alpha_low: uniform("alpha_low"),
            alpha_high: uniform("alpha_high"),
            saturation: uniform("saturation"),
            brightness: uniform("brightness"),
            noise: uniform("noise"),
            rect_count: uniform("rect_count"),
            rects: uniform("rects[0]"),
        })
    }
}

fn run_passes(
    renderer: &mut GlesRenderer,
    below: &GlesTexture,
    levels: &[GlesTexture],
    mask: &GlesTexture,
    result: &GlesTexture,
    offset: f32,
    finish: &FinishParams,
) -> anyhow::Result<()> {
    if renderer.egl_context().user_data().get::<Result<Programs, String>>().is_none() {
        let programs = renderer
            .with_context(|gl| unsafe {
                Ok::<_, anyhow::Error>(Programs {
                    down: link(gl, DOWN)?,
                    up: link(gl, &up_shader())?,
                    finish: link(gl, &finish_shader())?,
                })
            })?
            .map_err(|e| format!("{e:#}"));
        if let Err(err) = &programs {
            warn!("Blur shaders failed to compile: {err}");
        }
        renderer.egl_context().user_data().insert_if_missing(|| programs);
    }
    let programs = match renderer.egl_context().user_data().get::<Result<Programs, String>>().unwrap() {
        Ok(programs) => programs as *const Programs,
        Err(err) => anyhow::bail!("blur unavailable: {err}"),
    };

    renderer.with_context(|gl| unsafe {
        // SAFETY: the programs live in the context's user data for as long
        // as the context, which outlives this call.
        let programs = &*programs;
        const QUAD: [f32; 12] = [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 0.0, 1.0, 1.0];

        let mut fbo = 0;
        gl.GenFramebuffers(1, &mut fbo);
        gl.BindFramebuffer(ffi::FRAMEBUFFER, fbo);
        gl.Disable(ffi::BLEND);
        gl.Disable(ffi::SCISSOR_TEST);
        gl.BindBuffer(ffi::ARRAY_BUFFER, 0);

        let draw = |program: &Program, src: &GlesTexture, dst: &GlesTexture, halfpixel: [f32; 2]| {
            let size = dst.size();
            gl.FramebufferTexture2D(
                ffi::FRAMEBUFFER,
                ffi::COLOR_ATTACHMENT0,
                ffi::TEXTURE_2D,
                dst.tex_id(),
                0,
            );
            gl.Viewport(0, 0, size.w, size.h);
            gl.UseProgram(program.id);
            gl.ActiveTexture(ffi::TEXTURE0);
            gl.BindTexture(ffi::TEXTURE_2D, src.tex_id());
            for (pname, value) in [
                (ffi::TEXTURE_MIN_FILTER, ffi::LINEAR),
                (ffi::TEXTURE_MAG_FILTER, ffi::LINEAR),
                (ffi::TEXTURE_WRAP_S, ffi::CLAMP_TO_EDGE),
                (ffi::TEXTURE_WRAP_T, ffi::CLAMP_TO_EDGE),
            ] {
                gl.TexParameteri(ffi::TEXTURE_2D, pname, value as i32);
            }
            gl.Uniform1i(program.tex, 0);
            gl.Uniform2f(program.halfpixel, halfpixel[0], halfpixel[1]);
            gl.Uniform1f(program.offset, offset);
            gl.EnableVertexAttribArray(program.position as u32);
            gl.VertexAttribPointer(
                program.position as u32,
                2,
                ffi::FLOAT,
                ffi::FALSE,
                0,
                QUAD.as_ptr() as *const _,
            );
            gl.DrawArrays(ffi::TRIANGLES, 0, 6);
            gl.DisableVertexAttribArray(program.position as u32);
        };
        let halfpixel = |t: &GlesTexture| {
            let s = t.size();
            [0.5 / s.w as f32, 0.5 / s.h as f32]
        };

        // Down: below -> levels[0] -> ... -> levels[n-1].
        let mut src = below;
        for level in levels {
            draw(&programs.down, src, level, halfpixel(src));
            src = level;
        }
        // Up: levels[n-1] -> ... -> levels[0].
        for i in (0..levels.len().saturating_sub(1)).rev() {
            draw(&programs.up, &levels[i + 1], &levels[i], halfpixel(&levels[i + 1]));
        }

        // Finish: last upsample to full size, vibrancy and mask.
        let p = &programs.finish;
        gl.UseProgram(p.id);
        gl.ActiveTexture(ffi::TEXTURE1);
        gl.BindTexture(ffi::TEXTURE_2D, mask.tex_id());
        gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::NEAREST as i32);
        gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::NEAREST as i32);
        gl.Uniform1i(p.mask, 1);
        gl.Uniform1f(p.alpha_low, finish.alpha_low);
        gl.Uniform1f(p.alpha_high, finish.alpha_high);
        gl.Uniform1f(p.saturation, finish.saturation);
        gl.Uniform1f(p.brightness, finish.brightness);
        gl.Uniform1f(p.noise, finish.noise);
        gl.Uniform1i(p.rect_count, finish.rects.len() as i32);
        if !finish.rects.is_empty() {
            gl.Uniform4fv(p.rects, finish.rects.len() as i32, finish.rects.as_ptr() as *const f32);
        }
        let first = levels.first().unwrap_or(below);
        draw(p, first, result, halfpixel(first));

        gl.ActiveTexture(ffi::TEXTURE1);
        gl.BindTexture(ffi::TEXTURE_2D, 0);
        gl.ActiveTexture(ffi::TEXTURE0);
        gl.BindTexture(ffi::TEXTURE_2D, 0);
        gl.UseProgram(0);
        gl.BindFramebuffer(ffi::FRAMEBUFFER, 0);
        gl.DeleteFramebuffers(1, &fbo);
        gl.Enable(ffi::BLEND);
        gl.BlendFunc(ffi::ONE, ffi::ONE_MINUS_SRC_ALPHA);
    })?;
    Ok(())
}
