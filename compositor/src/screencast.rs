//! Screen sharing: the screen or a window as a PipeWire video stream.
//!
//! Apps ask for screen sharing through xdg-desktop-portal's ScreenCast
//! portal (browsers for video calls, OBS, …); the Candle portal backend asks
//! us, over our D-Bus service, which only it may call. We ask the user what
//! to share ([`crate::shell::share_picker`]) and publish it as a PipeWire
//! video source node; the portal hands the app that node, and PipeWire
//! lets only that app see it.
//!
//! Frames go to the app in one of two kinds of buffer, whichever it takes:
//!
//! * GPU buffers (DMA-BUF): each frame is rendered straight into a buffer
//!   the app reads on its own GPU, with nothing copied through the CPU.
//!   Offered when the screens are drawn on a GPU we can allocate on (not in
//!   software, as in virtual machines without 3D acceleration).
//! * Shared memory (`MemFd`): each frame is rendered offscreen and read
//!   back. Every PipeWire app takes these, so they are always offered too,
//!   and used whenever the GPU route fails. `CANDLE_SCREENCAST_SHM=1` forces
//!   them.
//!
//! A frame goes out when something on screen changed, at most at the frame
//! rate the app asked for. A shared window is captured by itself, so
//! whatever is in front of it isn't shared.
//!
//! PipeWire (libpipewire, C without GObject) runs inside the compositor's
//! event loop: its loop's descriptor is one more event source. Its
//! callbacks only note what happened ([`Shared`]); the event loop acts.

use std::{
    cell::RefCell,
    collections::HashMap,
    os::fd::{AsRawFd, OwnedFd},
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
            video::{VideoFlags, VideoFormat, VideoInfoRaw},
        },
        pod::{
            ChoiceValue, Object, Pod, Property, PropertyFlags, Value, deserialize::PodDeserializer,
            serialize::PodSerializer,
        },
        sys as spa_sys,
        utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle as SpaRect, SpaTypes},
    },
    stream::{StreamFlags, StreamListener, StreamRc, StreamState},
};
use smithay::{
    backend::{
        allocator::{
            Buffer, Fourcc, Modifier,
            dmabuf::{AsDmabuf, Dmabuf},
            format::FormatSet,
            gbm::{GbmAllocator, GbmBufferFlags},
        },
        drm::DrmDeviceFd,
    },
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
    state::{Candle, State},
};

/// How often to look for a new frame to send.
const TICK: Duration = Duration::from_millis(8);
/// The frame rate when the consumer doesn't say.
const DEFAULT_FPS: u32 = 30;
const MAX_FPS: u32 = 60;

/// Pixel layouts by their two names: DRM's (GPU buffers) and PipeWire's
/// (both name the bytes in memory order the other way round).
const LAYOUTS: [(Fourcc, VideoFormat); 4] = [
    (Fourcc::Xrgb8888, VideoFormat::BGRx),
    (Fourcc::Xbgr8888, VideoFormat::RGBx),
    (Fourcc::Argb8888, VideoFormat::BGRA),
    (Fourcc::Abgr8888, VideoFormat::RGBA),
];
/// Offered in GPU buffers: the opaque layouts (screens have no alpha).
const GPU_LAYOUTS: [Fourcc; 2] = [Fourcc::Xrgb8888, Fourcc::Xbgr8888];

fn fourcc_of(format: VideoFormat) -> Option<Fourcc> {
    LAYOUTS.iter().find(|(_, f)| *f == format).map(|(fourcc, _)| *fourcc)
}

fn video_format_of(fourcc: Fourcc) -> VideoFormat {
    LAYOUTS.iter().find(|(f, _)| *f == fourcc).map_or(VideoFormat::BGRx, |(_, format)| *format)
}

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

/// Where GPU buffers come from: the GPU that draws the screens, and the
/// layouts and modifiers it can render to.
#[derive(Clone)]
pub struct GpuBuffers {
    pub allocator: GbmAllocator<DrmDeviceFd>,
    pub formats: FormatSet,
}

impl GpuBuffers {
    fn modifiers(&self, fourcc: Fourcc) -> Vec<Modifier> {
        self.formats.iter().filter(|f| f.code == fourcc).map(|f| f.modifier).collect()
    }

    fn allocate(&self, size: (u32, u32), fourcc: Fourcc, modifiers: &[Modifier]) -> anyhow::Result<Dmabuf> {
        let mut allocator = self.allocator.clone();
        let buffer = allocator.create_buffer_with_flags(
            size.0,
            size.1,
            fourcc,
            modifiers,
            GbmBufferFlags::RENDERING,
        )?;
        Ok(buffer.export()?)
    }
}

/// The format the app agreed to.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Negotiated {
    format: VideoFormat,
    fourcc: Fourcc,
    size: (u32, u32),
    /// GPU buffers with this modifier, or shared memory.
    modifier: Option<Modifier>,
}

/// One of our buffers, as handed to PipeWire.
enum Memory {
    Gpu(Dmabuf),
    Shared { _fd: OwnedFd, ptr: *mut u8, len: usize },
}

impl Drop for Memory {
    fn drop(&mut self) {
        if let Memory::Shared { ptr, len, .. } = *self {
            // SAFETY: mapped by us in `add_buffer`, unmapped once.
            unsafe {
                libc::munmap(ptr.cast(), len);
            }
        }
    }
}

/// What PipeWire tells a stream's callbacks, for the event loop to act on.
#[derive(Default)]
struct Shared {
    node_id: Option<u32>,
    streaming: bool,
    error: Option<String>,
    negotiated: Option<Negotiated>,
    /// Frames per second the consumer wants at most.
    fps: u32,
    /// Where GPU buffers come from, until they fail.
    gpu: Option<GpuBuffers>,
    /// A modifier we picked when the app left the choice to us, and how
    /// many planes its buffers have.
    fixated: Option<(Fourcc, Modifier, usize)>,
    /// GPU buffers failed: offer shared memory alone.
    renegotiate: bool,
    /// Our buffers, by PipeWire's pointer to them.
    buffers: HashMap<usize, Memory>,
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
    /// `Candle::damage_serial` when the last frame went out.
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
    if state.candle.screencasts.pipewire.is_some() {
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
        .candle
        .loop_handle
        .insert_source(Generic::new(fd, Interest::READ, Mode::Level), |_, _, state| {
            if let Some(pipewire) = &state.candle.screencasts.pipewire {
                pipewire.main_loop.loop_().iterate(pw::loop_::Timeout::Finite(Duration::ZERO));
            }
            after_pipewire(state);
            Ok(PostAction::Continue)
        })
        .map_err(|e| format!("PipeWire loop: {e}"))?;
    state.candle.screencasts.pipewire =
        Some(PipeWire { main_loop, _context: context, core, _listener: listener });
    info!("Connected to PipeWire");
    Ok(())
}

/// The format `param` (a negotiated video format) offers: its modifiers
/// when the choice is left to us.
fn offered_modifiers(param: &Pod) -> Vec<Modifier> {
    let Ok(object) = param.as_object() else {
        return Vec::new();
    };
    let Some(prop) = object.find_prop(Id(FormatProperties::VideoModifier.as_raw())) else {
        return Vec::new();
    };
    match PodDeserializer::deserialize_any_from(prop.value().as_bytes()) {
        Ok((_, Value::Long(modifier))) => vec![Modifier::from(modifier as u64)],
        Ok((_, Value::Choice(ChoiceValue::Long(Choice(_, choice))))) => match choice {
            ChoiceEnum::None(modifier) => vec![Modifier::from(modifier as u64)],
            ChoiceEnum::Enum { default, alternatives } => {
                std::iter::once(default).chain(alternatives).map(|m| Modifier::from(m as u64)).collect()
            }
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Offer `params` (serialized pods) to the stream.
fn update_params(stream: &pw::stream::Stream, params: &[Vec<u8>]) {
    let mut pods: Vec<&Pod> = params.iter().filter_map(|p| Pod::from_bytes(p)).collect();
    if let Err(err) = stream.update_params(&mut pods) {
        warn!("Screen sharing: offering formats: {err}");
    }
}

/// The app agreed to a format (or left us to pick a modifier).
fn format_changed(stream: &pw::stream::Stream, shared: &RefCell<Shared>, param: &Pod) {
    let mut info = VideoInfoRaw::new();
    if info.parse(param).is_err() {
        return;
    }
    let size = (info.size().width, info.size().height);
    let max = info.max_framerate();
    let fps = if max.num > 0 && max.denom > 0 { max.num / max.denom } else { DEFAULT_FPS };
    let mut shared = shared.borrow_mut();
    shared.fps = fps.clamp(1, MAX_FPS);
    let Some(fourcc) = fourcc_of(info.format()) else {
        return;
    };
    let physical = Size::from((size.0 as i32, size.1 as i32));

    if !info.flags().contains(VideoFlags::MODIFIER) {
        // Shared memory.
        shared.negotiated = Some(Negotiated { format: info.format(), fourcc, size, modifier: None });
        update_params(stream, &[shm_buffers_pod(size.0, size.1)]);
        return;
    }
    let Some(gpu) = shared.gpu.clone() else {
        // A GPU format after GPU buffers failed: offer shared memory alone.
        update_params(stream, &format_pods(physical, None, None));
        return;
    };
    if info.flags().contains(VideoFlags::MODIFIER_FIXATION_REQUIRED) {
        // The app takes several modifiers: pick one by allocating with them.
        let candidates = offered_modifiers(param);
        match gpu.allocate(size, fourcc, &candidates) {
            Ok(buffer) => {
                let modifier = buffer.format().modifier;
                debug!(?fourcc, ?modifier, "Screen sharing: GPU buffers");
                shared.fixated = Some((fourcc, modifier, buffer.num_planes()));
                update_params(stream, &format_pods(physical, Some(&gpu), Some((fourcc, modifier))));
            }
            Err(err) => {
                warn!("Screen sharing: no GPU buffers ({err:#}); using shared memory");
                shared.gpu = None;
                update_params(stream, &format_pods(physical, None, None));
            }
        }
        return;
    }
    let modifier = Modifier::from(info.modifier());
    let planes = match shared.fixated {
        Some((f, m, planes)) if f == fourcc && m == modifier => Some(planes),
        _ => gpu.allocate(size, fourcc, &[modifier]).ok().map(|b| b.num_planes()),
    };
    let Some(planes) = planes else {
        warn!("Screen sharing: cannot allocate GPU buffers; using shared memory");
        shared.gpu = None;
        update_params(stream, &format_pods(physical, None, None));
        return;
    };
    shared.negotiated = Some(Negotiated { format: info.format(), fourcc, size, modifier: Some(modifier) });
    update_params(stream, &[gpu_buffers_pod(planes)]);
}

/// PipeWire wants a buffer: allocate GPU or shared memory for it.
///
/// # Safety
///
/// `buffer` is a live `pw_buffer` PipeWire just added to the stream.
unsafe fn add_buffer(shared: &RefCell<Shared>, buffer: *mut pw::sys::pw_buffer) {
    let mut shared = shared.borrow_mut();
    let Some(negotiated) = shared.negotiated else {
        return;
    };
    // SAFETY: PipeWire hands us a valid buffer with `n_datas` datas, each
    // with a chunk, for us to fill (we allocate: ALLOC_BUFFERS).
    let datas = unsafe {
        let spa_buffer = (*buffer).buffer;
        std::slice::from_raw_parts_mut((*spa_buffer).datas, (*spa_buffer).n_datas as usize)
    };
    let (width, height) = negotiated.size;
    match negotiated.modifier {
        Some(modifier) => {
            let allocated =
                shared.gpu.as_ref().map(|gpu| gpu.allocate(negotiated.size, negotiated.fourcc, &[modifier]));
            let dmabuf = match allocated {
                Some(Ok(dmabuf)) if dmabuf.num_planes() <= datas.len() => dmabuf,
                other => {
                    if let Some(Err(err)) = other {
                        warn!("Screen sharing: GPU buffer: {err:#}; using shared memory");
                    }
                    shared.gpu = None;
                    shared.renegotiate = true;
                    return;
                }
            };
            for (((data, fd), offset), stride) in
                datas.iter_mut().zip(dmabuf.handles()).zip(dmabuf.offsets()).zip(dmabuf.strides())
            {
                data.type_ = spa_sys::SPA_DATA_DmaBuf;
                data.flags = spa_sys::SPA_DATA_FLAG_READABLE;
                data.fd = fd.as_raw_fd() as i64;
                data.mapoffset = 0;
                data.maxsize = stride * height;
                data.data = std::ptr::null_mut();
                // SAFETY: every data has a chunk.
                unsafe {
                    (*data.chunk).offset = offset;
                    (*data.chunk).stride = stride as i32;
                    (*data.chunk).size = stride * height;
                }
            }
            shared.buffers.insert(buffer as usize, Memory::Gpu(dmabuf));
        }
        None => {
            let Some(data) = datas.first_mut() else {
                return;
            };
            let stride = width as usize * 4;
            let len = stride * height as usize;
            let Some(memory) = shared_memory(len) else {
                shared.error = Some("cannot allocate shared memory".into());
                return;
            };
            data.type_ = spa_sys::SPA_DATA_MemFd;
            data.flags = spa_sys::SPA_DATA_FLAG_READWRITE;
            data.fd = memory.0.as_raw_fd() as i64;
            data.mapoffset = 0;
            data.maxsize = len as u32;
            data.data = memory.1.cast();
            // SAFETY: every data has a chunk.
            unsafe {
                (*data.chunk).offset = 0;
                (*data.chunk).stride = stride as i32;
                (*data.chunk).size = len as u32;
            }
            shared.buffers.insert(buffer as usize, Memory::Shared { _fd: memory.0, ptr: memory.1, len });
        }
    }
}

/// `len` bytes of shared memory, mapped.
fn shared_memory(len: usize) -> Option<(OwnedFd, *mut u8)> {
    use std::os::fd::FromRawFd;
    // SAFETY: plain system calls; the descriptor is owned from here on.
    unsafe {
        let fd =
            libc::memfd_create(c"candle-screencast".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING);
        if fd < 0 {
            return None;
        }
        let fd = OwnedFd::from_raw_fd(fd);
        if libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) < 0 {
            return None;
        }
        let ptr = libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        );
        if ptr == libc::MAP_FAILED {
            return None;
        }
        // The size can't change under the app.
        libc::fcntl(
            fd.as_raw_fd(),
            libc::F_ADD_SEALS,
            libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL,
        );
        Some((fd, ptr.cast()))
    }
}

/// Where GPU buffers come from, unless shared memory is forced.
fn gpu_buffers(state: &mut State) -> Option<GpuBuffers> {
    if std::env::var_os("CANDLE_SCREENCAST_SHM").is_some_and(|v| v != "0") {
        return None;
    }
    state.backend.screencast_gpu()
}

/// Share `source`; `reply` hears when the stream is ready, or why not.
pub fn start(state: &mut State, source: Source, cursor: bool, reply: Reply) {
    if let Err(err) = connect(state) {
        warn!("Screen sharing: {err}");
        let _ = reply.send(Err(err));
        return;
    }
    let gpu = gpu_buffers(state);
    let candle = &mut state.candle;
    let Some(size) = target(candle, &source, cursor).and_then(|t| t.size()) else {
        let _ = reply.send(Err("nothing to share".into()));
        return;
    };
    let pipewire = candle.screencasts.pipewire.as_ref().expect("connected");
    let stream = match StreamRc::new(
        pipewire.core.clone(),
        "candle-screencast",
        properties! {
            *pw::keys::MEDIA_CLASS => "Video/Source",
            *pw::keys::NODE_NAME => "candle-screencast",
            *pw::keys::NODE_DESCRIPTION => "Candle screen sharing",
        },
    ) {
        Ok(stream) => stream,
        Err(err) => {
            let _ = reply.send(Err(format!("PipeWire stream: {err}")));
            return;
        }
    };
    let params = format_pods(size, gpu.as_ref(), None);
    let shared = Rc::new(RefCell::new(Shared { fps: DEFAULT_FPS, gpu, ..Shared::default() }));
    let listener = {
        let on_state = shared.clone();
        let on_param = shared.clone();
        let on_add = shared.clone();
        let on_remove = shared.clone();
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
                if let Some(param) = param
                    && id == ParamType::Format.as_raw()
                {
                    format_changed(stream, &on_param, param);
                }
            })
            // SAFETY: PipeWire calls these with live buffers of this stream.
            .add_buffer(move |_, _, buffer| unsafe { add_buffer(&on_add, buffer) })
            .remove_buffer(move |_, _, buffer| {
                on_remove.borrow_mut().buffers.remove(&(buffer as usize));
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
    let mut pods: Vec<&Pod> = params.iter().filter_map(|p| Pod::from_bytes(p)).collect();
    let flags = StreamFlags::DRIVER | StreamFlags::ALLOC_BUFFERS;
    if let Err(err) = stream.connect(spa::utils::Direction::Output, None, flags, &mut pods) {
        let _ = reply.send(Err(format!("PipeWire connect: {err}")));
        return;
    }
    let screencasts = &mut candle.screencasts;
    screencasts.next_id += 1;
    let id = screencasts.next_id;
    info!(id, window = source.is_window(), gpu = shared.borrow().gpu.is_some(), "Screen sharing starts");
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
        let _ = candle.loop_handle.insert_source(Timer::from_duration(TICK), |_, _, state| {
            if state.candle.screencasts.is_empty() {
                state.candle.screencasts.ticking = false;
                return TimeoutAction::Drop;
            }
            frames(state);
            TimeoutAction::ToDuration(TICK)
        });
    }
    candle.screencasts_changed();
}

/// Stop the stream `id` (the app or the user ended it).
pub fn stop(state: &mut State, id: u64) {
    let casts = &mut state.candle.screencasts.casts;
    if let Some(index) = casts.iter().position(|c| c.id == id) {
        let cast = casts.remove(index);
        end(cast);
        state.candle.screencasts_changed();
    }
}

/// Stop every stream (the "Stop sharing" button, or the portal went away).
pub fn stop_all(state: &mut State) {
    let casts = std::mem::take(&mut state.candle.screencasts.casts);
    if !casts.is_empty() {
        casts.into_iter().for_each(end);
        state.candle.screencasts_changed();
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
    state.candle.screencasts.casts.retain_mut(|cast| {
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
        state.candle.screencasts_changed();
    }
}

/// What to render for a stream.
fn target<'a>(candle: &Candle, source: &'a Source, cursor: bool) -> Option<Target<'a>> {
    match source {
        Source::Output(output) => Some(Target::Output { output, cursor }),
        Source::Window(window) => {
            let scale = crate::shell::output_for_window(candle, window)
                .map_or(1.0, |o| o.current_scale().fractional_scale());
            Some(Target::Window { window, scale })
        }
    }
}

/// Send a frame on each stream whose source changed, as often as its
/// consumer wants them.
fn frames(state: &mut State) {
    let now = Instant::now();
    let serial = state.candle.damage_serial;
    let mut gone = Vec::new();
    for index in 0..state.candle.screencasts.casts.len() {
        let cast = &state.candle.screencasts.casts[index];
        let alive = match &cast.source {
            Source::Window(window) => window.alive(),
            Source::Output(output) => state.candle.space.outputs().any(|o| o == output),
        };
        if !alive {
            gone.push(cast.id);
            continue;
        }
        let shared = cast.shared.clone();
        let stream = cast.stream.clone();
        let source = cast.source.clone();
        let cursor = cast.cursor;
        let (last_frame, last_serial, offered) = (cast.last_frame, cast.last_serial, cast.size);
        let Some(size) = target(&state.candle, &source, cursor).and_then(|t| t.size()) else {
            continue;
        };
        // GPU buffers failed, or the source changed size: offer anew.
        let renegotiate = std::mem::take(&mut shared.borrow_mut().renegotiate);
        if renegotiate || size != offered {
            state.candle.screencasts.casts[index].size = size;
            let gpu = shared.borrow().gpu.clone();
            update_params(&stream, &format_pods(size, gpu.as_ref(), None));
            continue;
        }
        let (streaming, negotiated, fps) = {
            let shared = shared.borrow();
            (shared.streaming, shared.negotiated, shared.fps)
        };
        let Some(negotiated) = negotiated.filter(|_| streaming) else {
            continue;
        };
        if (negotiated.size.0 as i32, negotiated.size.1 as i32) != (size.w, size.h) {
            continue;
        }
        let interval = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
        let due = last_frame.is_none_or(|last| now.duration_since(last) + TICK / 2 >= interval);
        let changed = last_frame.is_none() || last_serial != serial;
        if !due || !changed {
            continue;
        }
        let Some(target) = target(&state.candle, &source, cursor) else {
            continue;
        };
        // SAFETY: a buffer of this stream, given back below.
        let buffer = unsafe { stream.dequeue_raw_buffer() };
        if buffer.is_null() {
            // The consumer hasn't given any back yet; skip this frame.
            continue;
        }
        let memory = {
            let shared = shared.borrow();
            match shared.buffers.get(&(buffer as usize)) {
                Some(Memory::Gpu(dmabuf)) => Some(Ok(dmabuf.clone())),
                Some(Memory::Shared { ptr, len, .. }) => Some(Err((*ptr, *len))),
                None => None,
            }
        };
        let filled = match memory {
            Some(Ok(mut dmabuf)) => {
                match state.backend.render_to_dmabuf(&mut state.candle, &target, &mut dmabuf) {
                    Ok(()) => true,
                    Err(err) => {
                        warn!(
                            "Screen sharing: rendering into a GPU buffer failed ({err:#}); using shared memory"
                        );
                        let mut shared = shared.borrow_mut();
                        shared.gpu = None;
                        shared.renegotiate = true;
                        false
                    }
                }
            }
            Some(Err((ptr, len))) => match state.backend.capture(&mut state.candle, &target) {
                Ok(capture) => {
                    // SAFETY: our mapping of `len` bytes, alive while the
                    // buffer is (it's dequeued, so PipeWire won't drop it).
                    let memory = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
                    copy_frame(
                        memory,
                        &capture.rgba,
                        matches!(negotiated.format, VideoFormat::BGRx | VideoFormat::BGRA),
                    )
                }
                Err(err) => {
                    debug!("Screen sharing: no frame: {err:#}");
                    false
                }
            },
            None => false,
        };
        // SAFETY: the buffer we dequeued, with its datas and chunks.
        unsafe {
            let spa_buffer = (*buffer).buffer;
            let datas = std::slice::from_raw_parts_mut((*spa_buffer).datas, (*spa_buffer).n_datas as usize);
            for data in datas.iter_mut() {
                let chunk = &mut *data.chunk;
                if filled {
                    chunk.flags = spa_sys::SPA_CHUNK_FLAG_NONE as i32;
                    chunk.size = data.maxsize;
                } else {
                    chunk.flags = spa_sys::SPA_CHUNK_FLAG_CORRUPTED as i32;
                    chunk.size = 0;
                }
            }
            stream.queue_raw_buffer(buffer);
        }
        if filled {
            let cast = &mut state.candle.screencasts.casts[index];
            cast.last_frame = Some(now);
            cast.last_serial = serial;
            // Tell the graph a frame is ready (we drive it).
            let _ = stream.trigger_process();
        }
    }
    for id in gone {
        stop(state, id);
    }
}

/// Copy a frame (RGBA, top row first) into shared memory, swapping red and
/// blue for the BGR layouts.
fn copy_frame(memory: &mut [u8], rgba: &[u8], bgr: bool) -> bool {
    let len = rgba.len();
    if memory.len() < len {
        return false;
    }
    if bgr {
        let (out, _) = memory[..len].as_chunks_mut::<4>();
        let (pixels, _) = rgba.as_chunks::<4>();
        for (out, &[r, g, b, a]) in out.iter_mut().zip(pixels) {
            *out = [b, g, r, a];
        }
    } else {
        memory[..len].copy_from_slice(rgba);
    }
    true
}

fn serialize(object: Object) -> Vec<u8> {
    PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(object))
        .expect("serializable pod")
        .0
        .into_inner()
}

/// The properties every format we offer has: raw video at `size`, at
/// whatever frame rate the consumer wants up to [`MAX_FPS`].
fn video_properties(size: Size<i32, Physical>, format: Value) -> Vec<Property> {
    vec![
        Property::new(FormatProperties::MediaType.as_raw(), Value::Id(Id(MediaType::Video.as_raw()))),
        Property::new(FormatProperties::MediaSubtype.as_raw(), Value::Id(Id(MediaSubtype::Raw.as_raw()))),
        Property::new(FormatProperties::VideoFormat.as_raw(), format),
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
    ]
}

fn enum_format(properties: Vec<Property>) -> Vec<u8> {
    serialize(Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties,
    })
}

/// The formats to offer at `size`, best first: GPU buffers (with `fixed`
/// alone once we picked one, else every modifier the GPU renders to), then
/// shared memory in any 8-bit RGB layout.
fn format_pods(
    size: Size<i32, Physical>,
    gpu: Option<&GpuBuffers>,
    fixed: Option<(Fourcc, Modifier)>,
) -> Vec<Vec<u8>> {
    let mut pods = Vec::new();
    if let Some(gpu) = gpu {
        let offers: Vec<(Fourcc, Vec<Modifier>, bool)> = match fixed {
            Some((fourcc, modifier)) => vec![(fourcc, vec![modifier], false)],
            None => GPU_LAYOUTS.iter().map(|&fourcc| (fourcc, gpu.modifiers(fourcc), true)).collect(),
        };
        for (fourcc, modifiers, choice_left) in offers {
            let Some(&first) = modifiers.first() else {
                continue;
            };
            let mut properties = video_properties(size, Value::Id(Id(video_format_of(fourcc).as_raw())));
            let value = if choice_left {
                Value::Choice(ChoiceValue::Long(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: u64::from(first) as i64,
                        alternatives: modifiers.iter().map(|&m| u64::from(m) as i64).collect(),
                    },
                )))
            } else {
                Value::Long(u64::from(first) as i64)
            };
            let flags = if choice_left {
                PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE
            } else {
                PropertyFlags::MANDATORY
            };
            properties.push(Property { key: FormatProperties::VideoModifier.as_raw(), flags, value });
            pods.push(enum_format(properties));
        }
    }
    let layouts = [VideoFormat::RGBx, VideoFormat::RGBA, VideoFormat::BGRx, VideoFormat::BGRA];
    pods.push(enum_format(video_properties(
        size,
        Value::Choice(ChoiceValue::Id(Choice(
            ChoiceFlags::empty(),
            ChoiceEnum::Enum {
                default: Id(layouts[0].as_raw()),
                alternatives: layouts.iter().map(|f| Id(f.as_raw())).collect(),
            },
        ))),
    )));
    pods
}

fn buffers_pod(blocks: i32, data_type: u32, size_stride: Option<(i32, i32)>) -> Vec<u8> {
    let mut properties = vec![
        Property::new(
            spa_sys::SPA_PARAM_BUFFERS_buffers,
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range { default: 4, min: 2, max: 16 },
            ))),
        ),
        Property::new(spa_sys::SPA_PARAM_BUFFERS_blocks, Value::Int(blocks)),
        Property::new(spa_sys::SPA_PARAM_BUFFERS_dataType, Value::Int(1 << data_type)),
    ];
    if let Some((size, stride)) = size_stride {
        properties.push(Property::new(spa_sys::SPA_PARAM_BUFFERS_size, Value::Int(size)));
        properties.push(Property::new(spa_sys::SPA_PARAM_BUFFERS_stride, Value::Int(stride)));
    }
    serialize(Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties,
    })
}

/// Buffers of shared memory holding one frame each.
fn shm_buffers_pod(width: u32, height: u32) -> Vec<u8> {
    let stride = width as i32 * 4;
    buffers_pod(1, spa_sys::SPA_DATA_MemFd, Some((stride * height as i32, stride)))
}

/// GPU buffers of `planes` planes.
fn gpu_buffers_pod(planes: usize) -> Vec<u8> {
    buffers_pod(planes as i32, spa_sys::SPA_DATA_DmaBuf, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pods_parse() {
        let size = Size::from((1920, 1080));
        for pod in format_pods(size, None, None) {
            assert!(Pod::from_bytes(&pod).is_some());
        }
        assert!(Pod::from_bytes(&shm_buffers_pod(1920, 1080)).is_some());
        assert!(Pod::from_bytes(&gpu_buffers_pod(2)).is_some());
    }

    #[test]
    fn layouts_round_trip() {
        for (fourcc, format) in LAYOUTS {
            assert_eq!(fourcc_of(format), Some(fourcc));
            assert_eq!(video_format_of(fourcc), format);
        }
    }

    #[test]
    fn modifiers_come_back_out_of_a_format() {
        let modifiers = [Modifier::Linear, Modifier::from(0x0100_0000_0000_0001u64)];
        let mut properties =
            video_properties(Size::from((64, 64)), Value::Id(Id(VideoFormat::BGRx.as_raw())));
        properties.push(Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
            value: Value::Choice(ChoiceValue::Long(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: u64::from(modifiers[0]) as i64,
                    alternatives: modifiers.iter().map(|&m| u64::from(m) as i64).collect(),
                },
            ))),
        });
        let pod = enum_format(properties);
        let found = offered_modifiers(Pod::from_bytes(&pod).expect("pod"));
        assert!(found.contains(&modifiers[0]) && found.contains(&modifiers[1]));
    }
}
