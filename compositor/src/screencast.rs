//! Screen sharing: the screen or a window as a PipeWire video stream.
//!
//! Apps ask for screen sharing through xdg-desktop-portal's ScreenCast
//! portal (browsers for video calls, OBS, …); the Oriel portal backend asks
//! us, over our D-Bus service, which only it may call. We ask the user what
//! to share ([`crate::shell::share_picker`]) and publish it as a PipeWire
//! video source node; the portal hands the app that node, and PipeWire
//! lets only that app see it.
//!
//! Frames are rendered offscreen and read back into PipeWire's shared
//! memory buffers (`MemFd`), which every PipeWire consumer takes. A frame
//! goes out when something on screen changed, at most at the frame rate the
//! consumer asked for. A shared window is captured by itself, so whatever
//! is in front of it isn't shared.
//!
//! PipeWire (libpipewire, C without GObject) runs inside the compositor's
//! event loop: its loop's descriptor is one more event source.

use std::{
    cell::RefCell,
    os::fd::OwnedFd,
    rc::Rc,
    sync::mpsc::Sender,
    time::{Duration, Instant},
};

use pipewire as pw;
use pw::{
    properties::properties,
    spa::{
        self,
        param::{
            ParamType,
            format::{FormatProperties, MediaSubtype, MediaType},
            video::{VideoFormat, VideoInfoRaw},
        },
        pod::{ChoiceValue, Object, Pod, Property, Value, serialize::PodSerializer},
        utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Rectangle as SpaRect, SpaTypes},
    },
    stream::{StreamFlags, StreamListener, StreamRc, StreamState},
};
use smithay::{
    desktop::Window,
    output::Output,
    reexports::calloop::{
        Interest, Mode, PostAction,
        generic::Generic,
        timer::{TimeoutAction, Timer},
    },
    utils::{IsAlive, Physical, Size},
};
use tracing::{debug, info, warn};

use crate::{
    screenshot::Target,
    state::{Oriel, State},
};

/// How often to look for a new frame to send.
const TICK: Duration = Duration::from_millis(8);
/// The frame rate when the consumer doesn't say.
const DEFAULT_FPS: u32 = 30;
const MAX_FPS: u32 = 60;

/// What is being shared.
#[derive(Clone)]
pub enum Source {
    Output(Output),
    Window(Window),
}

impl Source {
    pub fn is_window(&self) -> bool {
        matches!(self, Source::Window(_))
    }
}

/// A started stream, for the portal.
#[derive(Debug, Clone, Copy)]
pub struct Started {
    /// Ours, to stop it with.
    pub id: u64,
    /// The PipeWire node the app reads.
    pub node_id: u32,
    pub size: (i32, i32),
    /// The portal's source type: 1 for a screen, 2 for a window.
    pub source_type: u32,
}

pub type Reply = Sender<Result<Started, String>>;

/// What PipeWire tells a stream's callbacks, for the event loop to act on.
#[derive(Default)]
struct Shared {
    node_id: Option<u32>,
    streaming: bool,
    error: Option<String>,
    /// The format the consumer agreed to: pixel layout and size.
    format: Option<(VideoFormat, (u32, u32))>,
    /// Frames per second the consumer wants at most.
    fps: u32,
}

struct Cast {
    id: u64,
    source: Source,
    cursor: bool,
    stream: StreamRc,
    _listener: StreamListener<()>,
    shared: Rc<RefCell<Shared>>,
    /// The size offered to the consumer.
    size: Size<i32, Physical>,
    reply: Option<Reply>,
    last_frame: Option<Instant>,
    /// `Oriel::damage_serial` when the last frame went out.
    last_serial: u64,
}

struct PipeWire {
    main_loop: pw::main_loop::MainLoopRc,
    _context: pw::context::ContextRc,
    core: pw::core::CoreRc,
    _listener: pw::core::Listener,
}

/// The streams, and the connection to PipeWire while there are any.
#[derive(Default)]
pub struct ScreenCasts {
    pipewire: Option<PipeWire>,
    casts: Vec<Cast>,
    next_id: u64,
    ticking: bool,
}

impl ScreenCasts {
    pub fn is_empty(&self) -> bool {
        self.casts.is_empty()
    }

    /// The streams running.
    pub fn ids(&self) -> Vec<u64> {
        self.casts.iter().map(|c| c.id).collect()
    }
}

/// Connect to PipeWire and put its loop into ours.
fn connect(state: &mut State) -> Result<(), String> {
    if state.oriel.screencasts.pipewire.is_some() {
        return Ok(());
    }
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None).map_err(|e| format!("PipeWire loop: {e}"))?;
    let context =
        pw::context::ContextRc::new(&main_loop, None).map_err(|e| format!("PipeWire context: {e}"))?;
    let core = context.connect_rc(None).map_err(|e| format!("Is PipeWire running? {e}"))?;
    let listener = core
        .add_listener_local()
        .error(|id, _seq, res, message| warn!(id, res, "PipeWire: {message}"))
        .register();
    let fd: OwnedFd =
        main_loop.loop_().fd().try_clone_to_owned().map_err(|e| format!("PipeWire loop: {e}"))?;
    state
        .oriel
        .loop_handle
        .insert_source(Generic::new(fd, Interest::READ, Mode::Level), |_, _, state| {
            if let Some(pipewire) = &state.oriel.screencasts.pipewire {
                pipewire.main_loop.loop_().iterate(pw::loop_::Timeout::Finite(Duration::ZERO));
            }
            after_pipewire(state);
            Ok(PostAction::Continue)
        })
        .map_err(|e| format!("PipeWire loop: {e}"))?;
    state.oriel.screencasts.pipewire =
        Some(PipeWire { main_loop, _context: context, core, _listener: listener });
    info!("Connected to PipeWire");
    Ok(())
}

/// Share `source`; `reply` hears when the stream is ready, or why not.
pub fn start(state: &mut State, source: Source, cursor: bool, reply: Reply) {
    if let Err(err) = connect(state) {
        warn!("Screen sharing: {err}");
        let _ = reply.send(Err(err));
        return;
    }
    let oriel = &mut state.oriel;
    let Some(size) = target(oriel, &source, cursor).and_then(|t| t.size()) else {
        let _ = reply.send(Err("nothing to share".into()));
        return;
    };
    let pipewire = oriel.screencasts.pipewire.as_ref().expect("connected");
    let stream = match StreamRc::new(
        pipewire.core.clone(),
        "oriel-screencast",
        properties! {
            *pw::keys::MEDIA_CLASS => "Video/Source",
            *pw::keys::NODE_NAME => "oriel-screencast",
            *pw::keys::NODE_DESCRIPTION => "Oriel screen sharing",
        },
    ) {
        Ok(stream) => stream,
        Err(err) => {
            let _ = reply.send(Err(format!("PipeWire stream: {err}")));
            return;
        }
    };
    let shared = Rc::new(RefCell::new(Shared { fps: DEFAULT_FPS, ..Shared::default() }));
    let listener = {
        let on_state = shared.clone();
        let on_param = shared.clone();
        stream
            .add_local_listener()
            .state_changed(move |stream, _, old, new| {
                debug!("Screen sharing stream: {old:?} -> {new:?}");
                let mut shared = on_state.borrow_mut();
                match new {
                    StreamState::Paused => {
                        shared.node_id = Some(stream.node_id());
                        shared.streaming = false;
                    }
                    StreamState::Streaming => shared.streaming = true,
                    StreamState::Error(error) => shared.error = Some(error),
                    StreamState::Unconnected => {
                        shared.streaming = false;
                        shared.error.get_or_insert_with(|| "disconnected".into());
                    }
                    StreamState::Connecting => {}
                }
            })
            .param_changed(move |stream, _, id, param| {
                let Some(param) = param else {
                    return;
                };
                if id != ParamType::Format.as_raw() {
                    return;
                }
                let mut info = VideoInfoRaw::new();
                if info.parse(param).is_err() {
                    return;
                }
                let (width, height) = (info.size().width, info.size().height);
                let max = info.max_framerate();
                let fps = if max.num > 0 && max.denom > 0 { max.num / max.denom } else { DEFAULT_FPS };
                {
                    let mut shared = on_param.borrow_mut();
                    shared.format = Some((info.format(), (width, height)));
                    shared.fps = fps.clamp(1, MAX_FPS);
                }
                // Our buffers: one block of shared memory per frame.
                let buffers = buffers_pod(width, height);
                let mut params = [Pod::from_bytes(&buffers).expect("valid pod")];
                if let Err(err) = stream.update_params(&mut params) {
                    warn!("Screen sharing: setting up buffers: {err}");
                }
            })
            .register()
    };
    let listener = match listener {
        Ok(listener) => listener,
        Err(err) => {
            let _ = reply.send(Err(format!("PipeWire listener: {err}")));
            return;
        }
    };
    let format = format_pod(size);
    let mut params = [Pod::from_bytes(&format).expect("valid pod")];
    if let Err(err) = stream.connect(
        spa::utils::Direction::Output,
        None,
        StreamFlags::DRIVER | StreamFlags::MAP_BUFFERS,
        &mut params,
    ) {
        let _ = reply.send(Err(format!("PipeWire connect: {err}")));
        return;
    }
    let screencasts = &mut oriel.screencasts;
    screencasts.next_id += 1;
    let id = screencasts.next_id;
    info!(id, window = source.is_window(), "Screen sharing starts");
    screencasts.casts.push(Cast {
        id,
        source,
        cursor,
        stream,
        _listener: listener,
        shared,
        size,
        reply: Some(reply),
        last_frame: None,
        last_serial: 0,
    });
    if !screencasts.ticking {
        screencasts.ticking = true;
        let _ = oriel.loop_handle.insert_source(Timer::from_duration(TICK), |_, _, state| {
            if state.oriel.screencasts.is_empty() {
                state.oriel.screencasts.ticking = false;
                return TimeoutAction::Drop;
            }
            frames(state);
            TimeoutAction::ToDuration(TICK)
        });
    }
    oriel.screencasts_changed();
}

/// Stop the stream `id` (the app or the user ended it).
pub fn stop(state: &mut State, id: u64) {
    let casts = &mut state.oriel.screencasts.casts;
    if let Some(index) = casts.iter().position(|c| c.id == id) {
        let cast = casts.remove(index);
        end(cast);
        state.oriel.screencasts_changed();
    }
}

/// Stop every stream (the "Stop sharing" button, or the portal went away).
pub fn stop_all(state: &mut State) {
    let casts = std::mem::take(&mut state.oriel.screencasts.casts);
    if !casts.is_empty() {
        casts.into_iter().for_each(end);
        state.oriel.screencasts_changed();
    }
}

fn end(cast: Cast) {
    info!(id = cast.id, "Screen sharing stops");
    if let Some(reply) = cast.reply {
        let _ = reply.send(Err("stopped".into()));
    }
    let _ = cast.stream.disconnect();
}

/// After PipeWire ran: answer the portal once a stream is ready, and drop
/// streams that failed.
fn after_pipewire(state: &mut State) {
    let mut changed = false;
    state.oriel.screencasts.casts.retain_mut(|cast| {
        let shared = cast.shared.borrow();
        if let Some(error) = &shared.error {
            warn!(id = cast.id, "Screen sharing stream failed: {error}");
            if let Some(reply) = cast.reply.take() {
                let _ = reply.send(Err(error.clone()));
            }
            let _ = cast.stream.disconnect();
            changed = true;
            return false;
        }
        if let Some(node_id) = shared.node_id
            && let Some(reply) = cast.reply.take()
        {
            let source_type = if cast.source.is_window() { 2 } else { 1 };
            let started = Started { id: cast.id, node_id, size: (cast.size.w, cast.size.h), source_type };
            debug!(?started, "Screen sharing stream ready");
            let _ = reply.send(Ok(started));
        }
        true
    });
    if changed {
        state.oriel.screencasts_changed();
    }
}

/// What to render for a stream.
fn target<'a>(oriel: &Oriel, source: &'a Source, cursor: bool) -> Option<Target<'a>> {
    match source {
        Source::Output(output) => Some(Target::Output { output, cursor }),
        Source::Window(window) => {
            let scale = crate::shell::output_for_window(oriel, window)
                .map_or(1.0, |o| o.current_scale().fractional_scale());
            Some(Target::Window { window, scale })
        }
    }
}

/// Send a frame on each stream whose source changed, as often as its
/// consumer wants them.
fn frames(state: &mut State) {
    let now = Instant::now();
    let serial = state.oriel.damage_serial;
    let mut gone = Vec::new();
    for index in 0..state.oriel.screencasts.casts.len() {
        let cast = &state.oriel.screencasts.casts[index];
        let alive = match &cast.source {
            Source::Window(window) => window.alive(),
            Source::Output(output) => state.oriel.space.outputs().any(|o| o == output),
        };
        if !alive {
            gone.push(cast.id);
            continue;
        }
        let (streaming, format, fps) = {
            let shared = cast.shared.borrow();
            (shared.streaming, shared.format, shared.fps)
        };
        if !streaming {
            continue;
        }
        // The source changed size: offer the new size first.
        let source = cast.source.clone();
        let cursor = cast.cursor;
        let Some(size) = target(&state.oriel, &source, cursor).and_then(|t| t.size()) else {
            continue;
        };
        if size != cast.size {
            let cast = &mut state.oriel.screencasts.casts[index];
            cast.size = size;
            let format = format_pod(size);
            let mut params = [Pod::from_bytes(&format).expect("valid pod")];
            if let Err(err) = cast.stream.update_params(&mut params) {
                warn!("Screen sharing: resizing: {err}");
            }
            continue;
        }
        let Some((format, (width, height))) = format else {
            continue;
        };
        if (width as i32, height as i32) != (size.w, size.h) {
            continue;
        }
        let interval = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
        let due = cast.last_frame.is_none_or(|last| now.duration_since(last) + TICK / 2 >= interval);
        let changed = cast.last_frame.is_none() || cast.last_serial != serial;
        if !due || !changed {
            continue;
        }
        let Some(target) = target(&state.oriel, &source, cursor) else {
            continue;
        };
        let capture = match state.backend.capture(&mut state.oriel, &target) {
            Ok(capture) => capture,
            Err(err) => {
                debug!("Screen sharing: no frame: {err:#}");
                continue;
            }
        };
        let cast = &mut state.oriel.screencasts.casts[index];
        cast.last_frame = Some(now);
        cast.last_serial = serial;
        let bgr = matches!(format, VideoFormat::BGRx | VideoFormat::BGRA);
        send_frame(&cast.stream, &capture.rgba, capture.size, bgr);
    }
    for id in gone {
        stop(state, id);
    }
}

/// Copy a frame (RGBA, top row first) into the next free buffer and queue
/// it.
fn send_frame(stream: &StreamRc, rgba: &[u8], size: Size<i32, Physical>, bgr: bool) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        // The consumer hasn't given any back yet; skip this frame.
        return;
    };
    let datas = buffer.datas_mut();
    let Some(data) = datas.first_mut() else {
        return;
    };
    let stride = size.w as usize * 4;
    let len = stride * size.h as usize;
    let Some(memory) = data.data() else {
        return;
    };
    if memory.len() < len || rgba.len() < len {
        return;
    }
    if bgr {
        let (out, _) = memory[..len].as_chunks_mut::<4>();
        let (pixels, _) = rgba[..len].as_chunks::<4>();
        for (out, &[r, g, b, a]) in out.iter_mut().zip(pixels) {
            *out = [b, g, r, a];
        }
    } else {
        memory[..len].copy_from_slice(&rgba[..len]);
    }
    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = stride as i32;
    *chunk.size_mut() = len as u32;
    drop(buffer);
    // Tell the graph a frame is ready (we drive it).
    let _ = stream.trigger_process();
}

fn serialize(object: Object) -> Vec<u8> {
    PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(object))
        .expect("serializable pod")
        .0
        .into_inner()
}

/// The formats we offer: 8-bit RGB in either byte order, at `size`, at
/// whatever frame rate the consumer wants up to [`MAX_FPS`].
fn format_pod(size: Size<i32, Physical>) -> Vec<u8> {
    let formats = [VideoFormat::RGBx, VideoFormat::RGBA, VideoFormat::BGRx, VideoFormat::BGRA];
    serialize(Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: vec![
            Property::new(
                FormatProperties::MediaType.as_raw(),
                Value::Id(spa::utils::Id(MediaType::Video.as_raw())),
            ),
            Property::new(
                FormatProperties::MediaSubtype.as_raw(),
                Value::Id(spa::utils::Id(MediaSubtype::Raw.as_raw())),
            ),
            Property::new(
                FormatProperties::VideoFormat.as_raw(),
                Value::Choice(ChoiceValue::Id(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: spa::utils::Id(formats[0].as_raw()),
                        alternatives: formats.iter().map(|f| spa::utils::Id(f.as_raw())).collect(),
                    },
                ))),
            ),
            Property::new(
                FormatProperties::VideoSize.as_raw(),
                Value::Rectangle(SpaRect { width: size.w as u32, height: size.h as u32 }),
            ),
            Property::new(
                FormatProperties::VideoFramerate.as_raw(),
                Value::Fraction(Fraction { num: 0, denom: 1 }),
            ),
            Property::new(
                FormatProperties::VideoMaxFramerate.as_raw(),
                Value::Choice(ChoiceValue::Fraction(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Fraction { num: DEFAULT_FPS, denom: 1 },
                        min: Fraction { num: 1, denom: 1 },
                        max: Fraction { num: MAX_FPS, denom: 1 },
                    },
                ))),
            ),
        ],
    })
}

/// Buffers of shared memory (`MemFd`) holding one frame each.
fn buffers_pod(width: u32, height: u32) -> Vec<u8> {
    use spa::sys;
    let stride = width as i32 * 4;
    serialize(Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![
            Property::new(
                sys::SPA_PARAM_BUFFERS_buffers,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range { default: 4, min: 2, max: 16 },
                ))),
            ),
            Property::new(sys::SPA_PARAM_BUFFERS_blocks, Value::Int(1)),
            Property::new(sys::SPA_PARAM_BUFFERS_size, Value::Int(stride * height as i32)),
            Property::new(sys::SPA_PARAM_BUFFERS_stride, Value::Int(stride)),
            Property::new(sys::SPA_PARAM_BUFFERS_dataType, Value::Int(1 << sys::SPA_DATA_MemFd)),
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pods_parse() {
        let format = format_pod(Size::from((1920, 1080)));
        assert!(Pod::from_bytes(&format).is_some());
        let buffers = buffers_pod(1920, 1080);
        assert!(Pod::from_bytes(&buffers).is_some());
    }
}
