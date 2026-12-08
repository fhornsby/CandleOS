//! DRM/KMS backend for real sessions.
//!
//! * device access through libseat (logind or seatd), with VT switching;
//! * input through libinput, configured from the compositor config;
//! * every GPU is driven through Smithay's `GpuManager`, so outputs on a
//!   secondary GPU (hybrid laptops, DisplayLink) are composited on the
//!   primary GPU and copied over;
//! * connectors are hot-plugged through udev; non-desktop displays (VR
//!   headsets) are offered for DRM leasing instead of being mapped;
//! * linux-dmabuf feedback advertises scan-out capable formats per output,
//!   and linux-drm-syncobj (explicit sync) is exposed when the kernel
//!   supports it.

use std::{collections::HashMap, io, path::Path, time::Duration};

use anyhow::{Context, anyhow};
use smithay::{
    backend::{
        SwapBuffersError,
        allocator::{
            Fourcc, Modifier,
            dmabuf::Dmabuf,
            format::FormatSet,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
        },
        drm::{
            CreateDrmNodeError, DrmDevice, DrmDeviceFd, DrmError, DrmEvent, DrmEventMetadata, DrmEventTime,
            DrmNode, DrmSurface, NodeType,
            compositor::FrameFlags,
            exporter::gbm::GbmFramebufferExporter,
            output::{DrmOutput, DrmOutputManager, DrmOutputRenderElements},
        },
        egl::{EGLContext, EGLDevice, EGLDisplay, context::ContextPriority},
        input::InputEvent,
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::{
            Color32F, ImportDma, ImportEgl, ImportMemWl, Renderer,
            damage::OutputDamageTracker,
            element::RenderElement,
            gles::{GlesRenderer, GlesTexture},
            multigpu::{GpuManager, MultiRenderer, MultiTexture, gbm::GbmGlesBackend},
        },
        session::{Event as SessionEvent, Session, libseat::LibSeatSession},
        udev::{UdevBackend, UdevEvent, all_gpus, primary_gpu},
    },
    desktop::utils::OutputPresentationFeedback,
    input::keyboard::LedState,
    output::{Mode as WlMode, Output, PhysicalProperties, Scale},
    reexports::{
        calloop::{LoopHandle, RegistrationToken},
        drm::{
            Device as _,
            control::{Device as _, ModeTypeFlags, connector, crtc},
        },
        input::{AccelProfile as LibinputAccelProfile, DeviceCapability, Libinput},
        rustix::fs::OFlags,
        wayland_protocols::wp::{
            linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1,
            presentation_time::server::wp_presentation_feedback,
        },
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::DeviceFd,
    wayland::{
        dmabuf::DmabufFeedbackBuilder,
        drm_lease::{
            DrmLease, DrmLeaseBuilder, DrmLeaseHandler, DrmLeaseRequest, DrmLeaseState, LeaseRejected,
        },
        drm_syncobj::{DrmSyncobjState, supports_syncobj_eventfd},
        presentation::Refresh,
    },
};
use smithay_drm_extras::drm_scanner::{DrmScanEvent, DrmScanner};
use tracing::{debug, error, info, trace, warn};

use super::{Backend, RenderResult};
use crate::{
    config::{AccelProfile, Config},
    render::{CLEAR_COLOR, CandleRenderer, OutputRenderElement, output_elements, render_offscreen_with},
    state::{Candle, State, SurfaceDmabufFeedback},
    utils::{guess_scale, round_scale},
};

/// 10-bit formats first for better gradients, with 8-bit fallbacks.
const COLOR_FORMATS: &[Fourcc] =
    &[Fourcc::Abgr2101010, Fourcc::Argb2101010, Fourcc::Abgr8888, Fourcc::Argb8888];
const COLOR_FORMATS_8BIT: &[Fourcc] = &[Fourcc::Abgr8888, Fourcc::Argb8888];

type GpuBackend = GbmGlesBackend<GlesRenderer, DrmDeviceFd>;
type UdevRenderer<'a> = MultiRenderer<'a, 'a, GpuBackend, GpuBackend>;

impl CandleRenderer for MultiRenderer<'_, '_, GpuBackend, GpuBackend> {
    fn supports_blur(&self) -> bool {
        // Effects run on the render GPU; when another GPU drives the output
        // its framebuffers live there, so skip blur for that output.
        self.target_as_ref().is_none()
    }

    fn gles(&mut self) -> Option<&mut GlesRenderer> {
        Some(self.as_mut())
    }

    fn create_gles_texture(
        &mut self,
        size: smithay::utils::Size<i32, smithay::utils::Buffer>,
    ) -> anyhow::Result<GlesTexture> {
        crate::blur::create_texture(self.as_mut(), size)
    }

    fn render_offscreen<E: RenderElement<Self>>(
        &mut self,
        target: &mut GlesTexture,
        tracker: &mut OutputDamageTracker,
        age: usize,
        elements: &[E],
        clear: Color32F,
    ) -> anyhow::Result<bool> {
        render_offscreen_with(self, target, tracker, age, elements, clear)
    }

    fn import_gles_texture(&mut self, texture: GlesTexture) -> Option<MultiTexture> {
        let context = self.as_mut().context_id();
        MultiTexture::from_native_texture::<GpuBackend>(&context, texture)
    }
}
type CandleDrmOutputManager = DrmOutputManager<
    GbmAllocator<DrmDeviceFd>,
    GbmFramebufferExporter<DrmDeviceFd>,
    Option<OutputPresentationFeedback>,
    DrmDeviceFd,
>;
type CandleDrmOutput = DrmOutput<
    GbmAllocator<DrmDeviceFd>,
    GbmFramebufferExporter<DrmDeviceFd>,
    Option<OutputPresentationFeedback>,
    DrmDeviceFd,
>;

/// Attached to every output created by this backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UdevOutputId {
    node: DrmNode,
    crtc: crtc::Handle,
}

struct Surface {
    output: Output,
    drm_output: CandleDrmOutput,
    refresh_interval: Duration,
}

struct GpuDevice {
    drm_output_manager: CandleDrmOutputManager,
    drm_scanner: DrmScanner,
    render_node: Option<DrmNode>,
    surfaces: HashMap<crtc::Handle, Surface>,
    non_desktop_connectors: Vec<(connector::Handle, crtc::Handle)>,
    lease_state: Option<DrmLeaseState>,
    active_leases: Vec<DrmLease>,
    registration_token: RegistrationToken,
}

pub struct Udev {
    session: LibSeatSession,
    libinput: Libinput,
    primary_gpu: DrmNode,
    /// Whether the primary GPU renders in hardware (not llvmpipe).
    primary_hardware: bool,
    gpus: GpuManager<GpuBackend>,
    devices: HashMap<DrmNode, GpuDevice>,
    keyboards: Vec<smithay::reexports::input::Device>,
    /// Every libinput device, to apply changed settings to.
    input_devices: Vec<smithay::reexports::input::Device>,
    udev_backend: Option<UdevBackend>,
}

#[derive(Debug, thiserror::Error)]
enum DeviceAddError {
    #[error("failed to open the device through libseat: {0}")]
    Open(smithay::backend::session::libseat::Error),
    #[error("failed to initialize the DRM device: {0}")]
    Drm(DrmError),
    #[error("failed to initialize GBM: {0}")]
    Gbm(io::Error),
    #[error("failed to access the DRM node: {0}")]
    Node(CreateDrmNodeError),
    #[error("no usable allocator (the primary GPU is missing)")]
    NoAllocator,
}

fn udev_mut(state: &mut State) -> Option<(&mut Udev, &mut Candle)> {
    let State { backend, candle } = state;
    match backend {
        Backend::Udev(udev) => Some((udev, candle)),
        _ => None,
    }
}

impl Udev {
    pub fn new(loop_handle: &LoopHandle<'static, State>) -> anyhow::Result<Self> {
        let (session, notifier) = LibSeatSession::new()
            .map_err(|err| anyhow!("{err}"))
            .context("failed to start a libseat session")?;
        let seat = session.seat();
        info!(seat, "Session started");

        let primary_gpu = match std::env::var("CANDLE_DRM_DEVICE") {
            Ok(path) => DrmNode::from_path(&path).with_context(|| format!("invalid DRM device {path}"))?,
            Err(_) => primary_gpu(&seat)
                .ok()
                .flatten()
                .and_then(|path| DrmNode::from_path(path).ok()?.node_with_type(NodeType::Render)?.ok())
                .or_else(|| all_gpus(&seat).ok()?.into_iter().find_map(|path| DrmNode::from_path(path).ok()))
                .context("no GPU found")?,
        };
        info!(gpu = %primary_gpu, "Primary GPU selected");

        let gpus = GpuManager::new(GbmGlesBackend::with_factory(|display: &EGLDisplay| {
            let context = EGLContext::new_with_priority(display, ContextPriority::High)?;
            // SAFETY: the context is freshly created and current on this thread.
            Ok(unsafe { GlesRenderer::new(context)? })
        }))
        .context("failed to create the GPU manager")?;

        let mut libinput =
            Libinput::new_with_udev::<LibinputSessionInterface<LibSeatSession>>(session.clone().into());
        libinput.udev_assign_seat(&seat).map_err(|()| anyhow!("failed to assign libinput to seat {seat}"))?;
        let libinput_backend = LibinputInputBackend::new(libinput.clone());

        loop_handle
            .insert_source(libinput_backend, |mut event, _, state| {
                if let InputEvent::DeviceAdded { device } = &mut event {
                    configure_libinput_device(device, &state.candle.config);
                    if let Backend::Udev(udev) = &mut state.backend {
                        udev.input_devices.push(device.clone());
                    }
                    if device.has_capability(DeviceCapability::Keyboard) {
                        let leds = state.candle.keyboard.led_state();
                        device.led_update(leds.into());
                        if let Backend::Udev(udev) = &mut state.backend {
                            udev.keyboards.push(device.clone());
                        }
                    }
                } else if let InputEvent::DeviceRemoved { device } = &event
                    && let Backend::Udev(udev) = &mut state.backend
                {
                    udev.keyboards.retain(|d| d != device);
                    udev.input_devices.retain(|d| d != device);
                }
                crate::input::process_input_event(state, event);
            })
            .map_err(|err| anyhow!("failed to register libinput: {err}"))?;

        loop_handle
            .insert_source(notifier, |event, _, state| match event {
                SessionEvent::PauseSession => on_session_paused(state),
                SessionEvent::ActivateSession => on_session_activated(state),
            })
            .map_err(|err| anyhow!("failed to register the session notifier: {err}"))?;

        let udev_backend = UdevBackend::new(&seat).context("failed to start udev monitoring")?;

        Ok(Self {
            session,
            libinput,
            primary_gpu,
            primary_hardware: false,
            gpus,
            devices: HashMap::new(),
            keyboards: Vec::new(),
            input_devices: Vec::new(),
            udev_backend: Some(udev_backend),
        })
    }

    pub fn seat_name(&self) -> String {
        self.session.seat()
    }

    pub fn init(&mut self, candle: &mut Candle) -> anyhow::Result<()> {
        let udev_backend = self.udev_backend.take().expect("init called twice");

        // Bring up the primary GPU first so that display-only devices can
        // fall back to it for rendering.
        let primary_node = self.primary_gpu.node_with_type(NodeType::Primary).and_then(Result::ok);
        let devices: Vec<_> = udev_backend.device_list().map(|(id, path)| (id, path.to_owned())).collect();
        let (primary, others): (Vec<_>, Vec<_>) = devices.into_iter().partition(|(id, _)| {
            primary_node.is_some_and(|n| n.dev_id() == *id) || self.primary_gpu.dev_id() == *id
        });
        for (device_id, path) in primary.into_iter().chain(others) {
            let result = DrmNode::from_dev_id(device_id)
                .map_err(DeviceAddError::Node)
                .and_then(|node| self.device_added(candle, node, &path));
            if let Err(err) = result {
                warn!(path = %path.display(), "Skipping GPU: {err}");
            }
        }

        let mut renderer = self
            .gpus
            .single_renderer(&self.primary_gpu)
            .map_err(|err| anyhow!("{err}"))
            .context("the primary GPU has no renderer")?;
        candle.shm_state.update_formats(renderer.shm_formats());
        match renderer.bind_wl_display(&candle.display_handle) {
            Ok(()) => info!("EGL hardware acceleration enabled"),
            Err(err) => info!("EGL wl_display binding unavailable: {err}"),
        }

        let formats = renderer.dmabuf_formats();
        drop(renderer);
        let default_feedback = DmabufFeedbackBuilder::new(self.primary_gpu.dev_id(), formats)
            .build()
            .context("failed to build the default dmabuf feedback")?;
        let global = candle
            .dmabuf_state
            .create_global_with_default_feedback::<State>(&candle.display_handle, &default_feedback);
        candle.dmabuf_global = Some(global);
        self.refresh_dmabuf_feedback(candle);

        // Explicit sync (linux-drm-syncobj-v1) when the kernel supports it.
        if let Some(device) = primary_node.and_then(|n| self.devices.get(&n)) {
            let fd = device.drm_output_manager.device().device_fd().clone();
            if supports_syncobj_eventfd(&fd) {
                candle.syncobj_state = Some(DrmSyncobjState::new::<State>(&candle.display_handle, fd));
                info!("Explicit sync enabled");
            }
        }

        candle
            .loop_handle
            .insert_source(udev_backend, |event, _, state| {
                let Some((udev, candle)) = udev_mut(state) else {
                    return;
                };
                match event {
                    UdevEvent::Added { device_id, path } => {
                        let result = DrmNode::from_dev_id(device_id)
                            .map_err(DeviceAddError::Node)
                            .and_then(|node| udev.device_added(candle, node, &path));
                        if let Err(err) = result {
                            warn!(path = %path.display(), "Skipping hot-plugged GPU: {err}");
                        }
                        udev.refresh_dmabuf_feedback(candle);
                    }
                    UdevEvent::Changed { device_id } => {
                        if let Ok(node) = DrmNode::from_dev_id(device_id) {
                            udev.device_changed(candle, node);
                            udev.refresh_dmabuf_feedback(candle);
                        }
                    }
                    UdevEvent::Removed { device_id } => {
                        if let Ok(node) = DrmNode::from_dev_id(device_id) {
                            udev.device_removed(candle, node);
                        }
                    }
                }
            })
            .map_err(|err| anyhow!("failed to register udev monitoring: {err}"))?;

        if candle.output_state.is_empty() {
            warn!("No connected displays found");
        }
        Ok(())
    }

    fn device_added(
        &mut self,
        candle: &mut Candle,
        node: DrmNode,
        path: &Path,
    ) -> Result<(), DeviceAddError> {
        let fd = self
            .session
            .open(path, OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK)
            .map_err(DeviceAddError::Open)?;
        let fd = DrmDeviceFd::new(DeviceFd::from(fd));
        let (drm, notifier) = DrmDevice::new(fd.clone(), true).map_err(DeviceAddError::Drm)?;
        let gbm = GbmDevice::new(fd).map_err(DeviceAddError::Gbm)?;

        let registration_token = candle
            .loop_handle
            .insert_source(notifier, move |event, metadata, state| match event {
                DrmEvent::VBlank(crtc) => {
                    if let Some((udev, candle)) = udev_mut(state) {
                        udev.on_vblank(candle, node, crtc, metadata);
                    }
                }
                DrmEvent::Error(err) => error!(%node, "DRM error: {err:?}"),
            })
            .expect("failed to register DRM event source");

        // A device without (hardware) rendering, e.g. DisplayLink or a
        // display controller split from the GPU, renders on the primary GPU.
        // The primary GPU itself may only render in software (llvmpipe):
        // virtual GPUs without 3D acceleration (VirtualBox, VMware and
        // virtio without 3D, QEMU's standard VGA). Slow, but it works.
        let primary_gpu = self.primary_gpu;
        let is_primary = primary_gpu.dev_id() == node.dev_id()
            || primary_gpu.node_with_type(NodeType::Primary).and_then(Result::ok).is_some_and(|n| n == node);
        let render_node = (|| {
            // SAFETY: the GBM device stays alive as long as the EGL display.
            let display = unsafe { EGLDisplay::new(gbm.clone()) }.ok()?;
            let egl_device = EGLDevice::device_for_display(&display).ok();
            let render_node = match &egl_device {
                Some(device) if !device.is_software() => {
                    if is_primary {
                        self.primary_hardware = true;
                    }
                    device.try_get_render_node().ok().flatten().unwrap_or(node)
                }
                _ if is_primary => {
                    warn!(%node, "No hardware rendering on the primary GPU; rendering in software");
                    primary_gpu
                }
                _ => return None,
            };
            self.gpus.as_mut().add_node(render_node, gbm.clone()).ok()?;
            Some(render_node)
        })();
        if render_node.is_none() {
            info!(%node, "GPU cannot render; compositing on the primary GPU");
        }

        let allocator = match render_node {
            Some(_) => GbmAllocator::new(gbm.clone(), GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT),
            None => self
                .devices
                .values()
                .find(|d| d.render_node == Some(self.primary_gpu))
                .map(|d| d.drm_output_manager.allocator().clone())
                .ok_or(DeviceAddError::NoAllocator)?,
        };
        let exporter = GbmFramebufferExporter::new(gbm.clone(), render_node.into());

        let color_formats = if std::env::var_os("CANDLE_DISABLE_10BIT").is_some() {
            COLOR_FORMATS_8BIT
        } else {
            COLOR_FORMATS
        };
        let render_formats = {
            let mut renderer = self
                .gpus
                .single_renderer(&render_node.unwrap_or(self.primary_gpu))
                .map_err(|_| DeviceAddError::NoAllocator)?;
            renderer
                .as_mut()
                .egl_context()
                .dmabuf_render_formats()
                .iter()
                .filter(|format| render_node.is_some() || format.modifier == Modifier::Linear)
                .copied()
                .collect::<FormatSet>()
        };

        let drm_output_manager = DrmOutputManager::new(
            drm,
            allocator,
            exporter,
            Some(gbm),
            color_formats.iter().copied(),
            render_formats,
        );

        let lease_state = DrmLeaseState::new::<State>(&candle.display_handle, &node)
            .inspect_err(|err| debug!(%node, "DRM leasing unavailable: {err}"))
            .ok();

        self.devices.insert(
            node,
            GpuDevice {
                drm_output_manager,
                drm_scanner: DrmScanner::new(),
                render_node,
                surfaces: HashMap::new(),
                non_desktop_connectors: Vec::new(),
                lease_state,
                active_leases: Vec::new(),
                registration_token,
            },
        );
        info!(%node, path = %path.display(), "GPU added");
        self.device_changed(candle, node);
        Ok(())
    }

    fn device_changed(&mut self, candle: &mut Candle, node: DrmNode) {
        let Some(device) = self.devices.get_mut(&node) else {
            return;
        };
        let events = match device.drm_scanner.scan_connectors(device.drm_output_manager.device()) {
            Ok(events) => events,
            Err(err) => {
                warn!(%node, "Failed to scan connectors: {err}");
                return;
            }
        };
        for event in events {
            match event {
                DrmScanEvent::Connected { connector, crtc: Some(crtc) } => {
                    self.connector_connected(candle, node, connector, crtc)
                }
                DrmScanEvent::Disconnected { connector, crtc: Some(crtc) } => {
                    self.connector_disconnected(candle, node, connector, crtc)
                }
                DrmScanEvent::Changed { connector, crtc: Some(crtc) } => {
                    // The mode list changed (late EDID): pick the mode again.
                    self.connector_disconnected(candle, node, connector.clone(), crtc);
                    self.connector_connected(candle, node, connector, crtc);
                }
                _ => {}
            }
        }
    }

    fn device_removed(&mut self, candle: &mut Candle, node: DrmNode) {
        let Some(device) = self.devices.get_mut(&node) else {
            return;
        };
        let crtcs: Vec<_> = device.drm_scanner.crtcs().map(|(info, crtc)| (info.clone(), crtc)).collect();
        for (connector, crtc) in crtcs {
            self.connector_disconnected(candle, node, connector, crtc);
        }
        if let Some(mut device) = self.devices.remove(&node) {
            if let Some(mut lease_state) = device.lease_state.take() {
                lease_state.disable_global::<State>();
            }
            if let Some(render_node) = device.render_node {
                self.gpus.as_mut().remove_node(&render_node);
            }
            candle.loop_handle.remove(device.registration_token);
        }
        info!(%node, "GPU removed");
    }

    fn connector_connected(
        &mut self,
        candle: &mut Candle,
        node: DrmNode,
        connector: connector::Info,
        crtc: crtc::Handle,
    ) {
        let Some(device) = self.devices.get_mut(&node) else {
            return;
        };
        let name = connector_name(&connector);
        let drm = device.drm_output_manager.device();

        let non_desktop = drm
            .get_properties(connector.handle())
            .ok()
            .and_then(|props| {
                props.into_iter().find_map(|(handle, value)| {
                    let info = drm.get_property(handle).ok()?;
                    (info.name().to_str() == Ok("non-desktop"))
                        .then(|| info.value_type().convert_value(value).as_boolean())
                        .flatten()
                })
            })
            .unwrap_or(false);

        let info = super::edid::for_connector(drm, connector.handle());
        let make = info.as_ref().and_then(|i| i.make()).unwrap_or_else(|| "Unknown".into());
        let model = info.as_ref().and_then(|i| i.model()).unwrap_or_else(|| "Unknown".into());
        let serial = info.as_ref().and_then(|i| i.serial()).unwrap_or_else(|| "Unknown".into());

        if non_desktop {
            info!(name, "Non-desktop display, offering it for DRM leasing");
            device.non_desktop_connectors.push((connector.handle(), crtc));
            if let Some(lease_state) = device.lease_state.as_mut() {
                lease_state.add_connector::<State>(connector.handle(), name, format!("{make} {model}"));
            }
            return;
        }

        let config = candle.config.output(&name).cloned();
        if config.as_ref().is_some_and(|c| !c.enable) {
            info!(name, "Output disabled in the configuration");
            return;
        }
        if connector.modes().is_empty() {
            warn!(name, "Connector reports no modes");
            return;
        }

        // Mode: configured one if available, else the preferred one.
        let drm_mode = config
            .as_ref()
            .and_then(|c| c.mode)
            .and_then(|wanted| {
                connector
                    .modes()
                    .iter()
                    .filter(|m| m.size() == (wanted.width, wanted.height))
                    .min_by_key(|m| match wanted.refresh {
                        Some(hz) => ((m.vrefresh() as f64 - hz).abs() * 1000.0) as i64,
                        // Highest refresh rate when only a size was given.
                        None => -(m.vrefresh() as i64),
                    })
                    .copied()
            })
            .or_else(|| {
                connector.modes().iter().find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED)).copied()
            })
            .unwrap_or(connector.modes()[0]);
        let wl_mode = WlMode::from(drm_mode);

        let (phys_w, phys_h) = connector.size().unwrap_or((0, 0));
        let output = Output::new(
            name.clone(),
            PhysicalProperties {
                size: (phys_w as i32, phys_h as i32).into(),
                subpixel: connector.subpixel().into(),
                make,
                model,
                serial_number: serial,
            },
        );
        let scale = config
            .as_ref()
            .and_then(|c| c.scale)
            .map(round_scale)
            .unwrap_or_else(|| guess_scale(wl_mode.size, (phys_w as i32, phys_h as i32).into()));
        let transform = config.as_ref().map(|c| c.transform.into()).unwrap_or_default();
        // Every mode, for clients and the settings app; the preferred one
        // is the monitor's own.
        for mode in connector.modes() {
            output.add_mode(WlMode::from(*mode));
        }
        if let Some(preferred) =
            connector.modes().iter().find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
        {
            output.set_preferred(WlMode::from(*preferred));
        }
        output.change_current_state(Some(wl_mode), Some(transform), Some(Scale::Fractional(scale)), None);
        output.user_data().insert_if_missing(|| UdevOutputId { node, crtc });

        let mut planes = match drm.planes(&crtc) {
            Ok(planes) => planes,
            Err(err) => {
                warn!(name, "Failed to query planes: {err}");
                return;
            }
        };
        // Overlay planes are unreliable on the NVIDIA proprietary driver.
        if let Ok(driver) = drm.get_driver()
            && driver.name().to_string_lossy().to_lowercase().contains("nvidia")
        {
            planes.overlay.clear();
        }

        let render_node = device.render_node.unwrap_or(self.primary_gpu);
        let Ok(mut renderer) = self.gpus.single_renderer(&render_node) else {
            warn!(name, "No renderer for this output's GPU");
            return;
        };
        let drm_output = match device
            .drm_output_manager
            .lock()
            .initialize_output::<_, OutputRenderElement<UdevRenderer<'_>>>(
                crtc,
                drm_mode,
                &[connector.handle()],
                &output,
                Some(planes),
                &mut renderer,
                &DrmOutputRenderElements::default(),
            ) {
            Ok(output) => output,
            Err(err) => {
                warn!(name, "Failed to initialize output: {err}");
                return;
            }
        };

        let refresh_interval = if wl_mode.refresh > 0 {
            Duration::from_nanos(1_000_000_000_000 / wl_mode.refresh as u64)
        } else {
            Duration::from_micros(16_667)
        };
        info!(
            name,
            mode = format!("{}x{}@{:.2}", wl_mode.size.w, wl_mode.size.h, wl_mode.refresh as f64 / 1000.0),
            scale,
            "Connector connected"
        );
        device.surfaces.insert(crtc, Surface { output: output.clone(), drm_output, refresh_interval });
        candle.add_output(output, refresh_interval);
        self.refresh_dmabuf_feedback(candle);
    }

    fn connector_disconnected(
        &mut self,
        candle: &mut Candle,
        node: DrmNode,
        connector: connector::Info,
        crtc: crtc::Handle,
    ) {
        let Some(device) = self.devices.get_mut(&node) else {
            return;
        };
        if let Some(pos) =
            device.non_desktop_connectors.iter().position(|(handle, _)| *handle == connector.handle())
        {
            device.non_desktop_connectors.remove(pos);
            if let Some(lease_state) = device.lease_state.as_mut() {
                lease_state.withdraw_connector(connector.handle());
            }
            return;
        }
        let Some(surface) = device.surfaces.remove(&crtc) else {
            return;
        };
        info!(name = surface.output.name(), "Connector disconnected");
        candle.remove_output(&surface.output);

        let render_node = device.render_node.unwrap_or(self.primary_gpu);
        if let Ok(mut renderer) = self.gpus.single_renderer(&render_node) {
            let _ = device
                .drm_output_manager
                .lock()
                .try_to_restore_modifiers::<_, OutputRenderElement<UdevRenderer<'_>>>(
                    &mut renderer,
                    &DrmOutputRenderElements::default(),
                );
        }
    }

    /// Per-output dmabuf feedback: prefer formats the output's planes can
    /// scan out directly, so fullscreen games and video skip composition.
    fn refresh_dmabuf_feedback(&mut self, candle: &mut Candle) {
        let Ok(primary_formats) = self.gpus.single_renderer(&self.primary_gpu).map(|r| r.dmabuf_formats())
        else {
            return;
        };
        for (node, device) in self.devices.iter() {
            let render_formats = device
                .render_node
                .and_then(|n| self.gpus.single_renderer(&n).ok())
                .map(|r| r.dmabuf_formats())
                .unwrap_or_default();
            for surface in device.surfaces.values() {
                let feedback = surface.drm_output.with_compositor(|compositor| {
                    surface_feedback(
                        self.primary_gpu,
                        device.render_node,
                        *node,
                        &primary_formats,
                        &render_formats,
                        compositor.surface(),
                    )
                });
                if let Some(state) = candle.output_state.get_mut(&surface.output) {
                    state.dmabuf_feedback = feedback;
                }
            }
        }
    }

    pub fn render(&mut self, candle: &mut Candle, output: &Output) -> RenderResult {
        let Some(id) = output.user_data().get::<UdevOutputId>().copied() else {
            return RenderResult::Skipped;
        };
        if !self.session.is_active() {
            return RenderResult::Skipped;
        }
        let primary_gpu = self.primary_gpu;
        let Some(device) = self.devices.get_mut(&id.node) else {
            return RenderResult::Skipped;
        };
        let Some(surface) = device.surfaces.get_mut(&id.crtc) else {
            return RenderResult::Skipped;
        };

        let render_node = device.render_node.unwrap_or(primary_gpu);
        let renderer = if render_node == primary_gpu {
            self.gpus.single_renderer(&render_node)
        } else {
            let format = surface.drm_output.format();
            self.gpus.renderer(&primary_gpu, &render_node, format)
        };
        let mut renderer = match renderer {
            Ok(renderer) => renderer,
            Err(err) => {
                warn!("Failed to get a renderer: {err}");
                return RenderResult::Skipped;
            }
        };

        let elements = output_elements(candle, &mut renderer, output, true);
        let result =
            surface.drm_output.render_frame(&mut renderer, &elements, CLEAR_COLOR, FrameFlags::DEFAULT);
        let result = match result {
            Ok(result) => result,
            Err(err) => {
                warn!(output = output.name(), "Rendering failed: {err}");
                return RenderResult::Skipped;
            }
        };
        let is_empty = result.is_empty;
        let states = result.states;
        candle.update_primary_scanout_output(output, &states);
        candle.send_dmabuf_feedback(output, &states);
        if is_empty {
            return RenderResult::NoDamage;
        }

        let feedback = candle.take_presentation_feedback(output, &states);
        match surface.drm_output.queue_frame(Some(feedback)) {
            Ok(()) => RenderResult::Submitted,
            Err(err) => {
                let err = SwapBuffersError::from(err);
                warn!(output = output.name(), "Failed to queue frame: {err}");
                if let SwapBuffersError::ContextLost(err) = &err
                    && matches!(err.downcast_ref::<DrmError>(), Some(DrmError::TestFailed(_)))
                {
                    // Usually after a VT switch, when another DRM master
                    // changed the CRTC/connector routing behind our back.
                    if let Err(err) = device.drm_output_manager.device_mut().reset_state() {
                        error!("Failed to reset DRM state: {err}");
                    }
                }
                RenderResult::Skipped
            }
        }
    }

    fn on_vblank(
        &mut self,
        candle: &mut Candle,
        node: DrmNode,
        crtc: crtc::Handle,
        metadata: &mut Option<DrmEventMetadata>,
    ) {
        let Some(surface) = self.devices.get_mut(&node).and_then(|d| d.surfaces.get_mut(&crtc)) else {
            trace!("VBlank for an unknown output");
            return;
        };
        let presentation_time = metadata.as_ref().and_then(|m| match m.time {
            DrmEventTime::Monotonic(time) if !time.is_zero() => Some(time),
            _ => None,
        });
        let (time, flags) = match presentation_time {
            Some(time) => (
                time,
                wp_presentation_feedback::Kind::Vsync
                    | wp_presentation_feedback::Kind::HwClock
                    | wp_presentation_feedback::Kind::HwCompletion,
            ),
            None => (candle.clock.now().into(), wp_presentation_feedback::Kind::Vsync),
        };
        let sequence = metadata.as_ref().map(|m| m.sequence).unwrap_or(0);

        match surface.drm_output.frame_submitted() {
            Ok(Some(Some(mut feedback))) => {
                feedback.presented::<_, smithay::utils::Monotonic>(
                    time,
                    Refresh::fixed(surface.refresh_interval),
                    sequence as u64,
                    flags,
                );
            }
            Ok(_) => {}
            Err(err) => warn!("Frame submission error: {err}"),
        }
        let output = surface.output.clone();
        candle.on_vblank(&output, time);
    }

    pub fn early_import(&mut self, surface: &WlSurface) {
        if let Err(err) = self.gpus.early_import(self.primary_gpu, surface) {
            trace!("Early buffer import failed: {err}");
        }
    }

    pub fn capture(
        &mut self,
        candle: &mut Candle,
        target: &crate::screenshot::Target,
    ) -> anyhow::Result<crate::screenshot::Capture> {
        let mut renderer = self.gpus.single_renderer(&self.primary_gpu).map_err(|err| anyhow!("{err}"))?;
        crate::screenshot::capture::<_, GlesTexture>(&mut renderer, candle, target)
    }

    pub fn screencast_gpu(&mut self) -> Option<crate::screencast::GpuBuffers> {
        if !self.primary_hardware {
            return None;
        }
        let device = self.devices.values().find(|d| d.render_node == Some(self.primary_gpu))?;
        let allocator = device.drm_output_manager.allocator().clone();
        let mut renderer = self.gpus.single_renderer(&self.primary_gpu).ok()?;
        let formats = renderer.as_mut().egl_context().dmabuf_render_formats().clone();
        Some(crate::screencast::GpuBuffers { allocator, formats })
    }

    pub fn render_to_dmabuf(
        &mut self,
        candle: &mut Candle,
        target: &crate::screenshot::Target,
        dmabuf: &mut Dmabuf,
    ) -> anyhow::Result<()> {
        let mut renderer = self.gpus.single_renderer(&self.primary_gpu).map_err(|err| anyhow!("{err}"))?;
        crate::screenshot::render_to_dmabuf(&mut renderer, candle, target, dmabuf)
    }

    pub fn import_dmabuf(&mut self, dmabuf: &Dmabuf) -> bool {
        let Ok(mut renderer) = self.gpus.single_renderer(&self.primary_gpu) else {
            return false;
        };
        if renderer.import_dmabuf(dmabuf, None).is_err() {
            return false;
        }
        if dmabuf.node().is_none() {
            dmabuf.set_node(self.primary_gpu);
        }
        true
    }

    pub fn update_led_state(&mut self, led_state: LedState) {
        for keyboard in &mut self.keyboards {
            keyboard.led_update(led_state.into());
        }
    }

    pub fn change_vt(&mut self, vt: i32) {
        if let Err(err) = self.session.change_vt(vt) {
            error!(vt, "Failed to switch VT: {err}");
        }
    }
}

fn surface_feedback(
    primary_gpu: DrmNode,
    render_node: Option<DrmNode>,
    scanout_node: DrmNode,
    primary_formats: &FormatSet,
    render_formats: &FormatSet,
    surface: &DrmSurface,
) -> Option<SurfaceDmabufFeedback> {
    let all_render_formats: FormatSet =
        primary_formats.iter().chain(render_formats.iter()).copied().collect();
    let planes = surface.planes().clone();
    // Only advertise scan-out formats we could also composite, so there is
    // always a fallback path.
    let plane_formats: FormatSet = surface
        .plane_info()
        .formats
        .iter()
        .copied()
        .chain(planes.overlay.into_iter().flat_map(|p| p.formats))
        .collect::<FormatSet>()
        .intersection(&all_render_formats)
        .copied()
        .collect();

    let builder = DmabufFeedbackBuilder::new(primary_gpu.dev_id(), primary_formats.clone());
    let render = match render_node {
        Some(node) => builder
            .clone()
            .add_preference_tranche(
                node.dev_id(),
                zwp_linux_dmabuf_feedback_v1::TrancheFlags::Sampling,
                render_formats.clone(),
                3u32..=6,
            )
            .build()
            .ok()?,
        None => builder.clone().build().ok()?,
    };
    let scanout = builder
        .add_preference_tranche(
            surface.device_fd().dev_id().ok()?,
            zwp_linux_dmabuf_feedback_v1::TrancheFlags::Scanout,
            plane_formats,
            4u32..=6,
        )
        .add_preference_tranche(
            scanout_node.dev_id(),
            zwp_linux_dmabuf_feedback_v1::TrancheFlags::Sampling,
            render_formats.clone(),
            4u32..=6,
        )
        .build()
        .ok()?;
    Some(SurfaceDmabufFeedback { render, scanout })
}

/// `HDMI-A-1`, `eDP-1`: the kernel's connector name.
fn connector_name(connector: &connector::Info) -> String {
    format!("{}-{}", connector.interface().as_str(), connector.interface_id())
}

impl Udev {
    pub fn reconnect_output(&mut self, candle: &mut Candle, name: &str) {
        let mut found = Vec::new();
        for (node, device) in &self.devices {
            for (connector, crtc) in device.drm_scanner.crtcs() {
                if connector_name(connector) == name {
                    found.push((*node, connector.clone(), crtc));
                }
            }
        }
        for (node, connector, crtc) in found {
            self.connector_disconnected(candle, node, connector.clone(), crtc);
            self.connector_connected(candle, node, connector, crtc);
        }
    }

    pub fn output_infos(&self, candle: &Candle) -> Vec<crate::displays::OutputInfo> {
        use crate::displays::{ModeInfo, OutputInfo};
        let mut infos = Vec::new();
        for device in self.devices.values() {
            for (connector, crtc) in device.drm_scanner.crtcs() {
                if device.non_desktop_connectors.iter().any(|(c, _)| *c == connector.handle()) {
                    continue;
                }
                if let Some(surface) = device.surfaces.get(&crtc) {
                    infos.push(OutputInfo::from_output(&surface.output, candle));
                    continue;
                }
                // Turned off: what the monitor offers.
                let info = super::edid::for_connector(device.drm_output_manager.device(), connector.handle());
                let (width_mm, height_mm) = connector.size().unwrap_or((0, 0));
                infos.push(OutputInfo {
                    name: connector_name(connector),
                    make: info.as_ref().and_then(|i| i.make()).unwrap_or_else(|| "Unknown".into()),
                    model: info.as_ref().and_then(|i| i.model()).unwrap_or_else(|| "Unknown".into()),
                    serial: info.as_ref().and_then(|i| i.serial()).unwrap_or_default(),
                    width_mm: width_mm as i32,
                    height_mm: height_mm as i32,
                    enabled: false,
                    modes: connector
                        .modes()
                        .iter()
                        .map(|m| {
                            ModeInfo::new(WlMode::from(*m), m.mode_type().contains(ModeTypeFlags::PREFERRED))
                        })
                        .collect(),
                    current_mode: None,
                    scale: 1.0,
                    transform: "normal",
                    x: 0,
                    y: 0,
                });
            }
        }
        infos
    }

    /// Load gamma ramps that warm the colours to `kelvin` (6500: neutral).
    pub fn set_color_temperature(&mut self, kelvin: u32) {
        use smithay::reexports::drm::control::Device as _;
        if !self.session.is_active() {
            return;
        }
        let (r, g, b) = crate::night_shift::white_point(kelvin);
        for device in self.devices.values() {
            let drm = device.drm_output_manager.device();
            for crtc in device.surfaces.keys() {
                let Ok(info) = drm.get_crtc(*crtc) else {
                    continue;
                };
                let size = info.gamma_length() as usize;
                if size < 2 {
                    continue;
                }
                let ramp = |factor: f64| -> Vec<u16> {
                    (0..size)
                        .map(|i| (i as f64 / (size - 1) as f64 * factor * 65535.0).round() as u16)
                        .collect()
                };
                if let Err(err) = drm.set_gamma(*crtc, &ramp(r), &ramp(g), &ramp(b)) {
                    debug!("Cannot set gamma: {err}");
                }
            }
        }
    }

    /// Switch every CRTC off; the next frame queued on one switches it on.
    pub fn set_screens_on(&mut self, on: bool) {
        if on {
            return;
        }
        for device in self.devices.values_mut() {
            for surface in device.surfaces.values_mut() {
                if let Err(err) = surface.drm_output.with_compositor(|compositor| compositor.clear()) {
                    warn!("Cannot turn the screen off: {err}");
                }
            }
        }
    }

    /// Apply changed input settings to every connected device.
    pub fn configure_input_devices(&mut self, config: &Config) {
        for device in &mut self.input_devices {
            configure_libinput_device(device, config);
        }
    }
}

fn configure_libinput_device(device: &mut smithay::reexports::input::Device, config: &Config) {
    let is_touchpad = device.config_tap_finger_count() > 0;
    if is_touchpad {
        let tp = &config.input.touchpad;
        let _ = device.config_tap_set_enabled(tp.tap);
        let _ = device.config_scroll_set_natural_scroll_enabled(tp.natural_scroll);
        let _ = device.config_dwt_set_enabled(tp.disable_while_typing);
        let _ = device.config_accel_set_speed(tp.accel_speed.clamp(-1.0, 1.0));
        let _ = device.config_left_handed_set(tp.left_handed);
        let _ = device.config_middle_emulation_set_enabled(tp.middle_emulation);
    } else if device.has_capability(DeviceCapability::Pointer) {
        let mouse = &config.input.mouse;
        let _ = device.config_scroll_set_natural_scroll_enabled(mouse.natural_scroll);
        let _ = device.config_accel_set_speed(mouse.accel_speed.clamp(-1.0, 1.0));
        let _ = device.config_left_handed_set(mouse.left_handed);
        if let Some(profile) = mouse.accel_profile {
            let _ = device.config_accel_set_profile(match profile {
                AccelProfile::Adaptive => LibinputAccelProfile::Adaptive,
                AccelProfile::Flat => LibinputAccelProfile::Flat,
            });
        }
    }
}

fn on_session_paused(state: &mut State) {
    info!("Session paused");
    crate::input::release_all_keys(state);
    let Some((udev, _candle)) = udev_mut(state) else {
        return;
    };
    udev.libinput.suspend();
    for device in udev.devices.values_mut() {
        device.drm_output_manager.pause();
        device.active_leases.clear();
        if let Some(lease_state) = device.lease_state.as_mut() {
            lease_state.suspend();
        }
    }
}

fn on_session_activated(state: &mut State) {
    info!("Session resumed");
    let Some((udev, candle)) = udev_mut(state) else {
        return;
    };
    if let Err(err) = udev.libinput.resume() {
        error!("Failed to resume libinput: {err:?}");
    }
    for device in udev.devices.values_mut() {
        // Keep the current routing; if another DRM master changed it, the
        // first commit fails its test and render() resets the state.
        if let Err(err) = device.drm_output_manager.lock().activate(false) {
            error!("Failed to reactivate DRM device: {err}");
        }
        if let Some(lease_state) = device.lease_state.as_mut() {
            lease_state.resume::<State>();
        }
        for surface in device.surfaces.values() {
            surface.drm_output.reset_buffers();
        }
    }
    // Outputs may have been unplugged while we were away.
    let nodes: Vec<_> = udev.devices.keys().copied().collect();
    for node in nodes {
        udev.device_changed(candle, node);
    }
    for state in candle.output_state.values_mut() {
        // Any vblank we were waiting for is lost.
        state.redraw_state = crate::state::RedrawState::Queued;
    }
    candle.queue_redraw_all();
}

impl DrmLeaseHandler for State {
    fn drm_lease_state(&mut self, node: DrmNode) -> &mut DrmLeaseState {
        let Backend::Udev(udev) = &mut self.backend else {
            unreachable!("DRM leasing is only offered by the udev backend");
        };
        udev.devices
            .get_mut(&node)
            .and_then(|d| d.lease_state.as_mut())
            .expect("lease request for a device without a lease global")
    }

    fn lease_request(
        &mut self,
        node: DrmNode,
        request: DrmLeaseRequest,
    ) -> Result<DrmLeaseBuilder, LeaseRejected> {
        let Backend::Udev(udev) = &self.backend else {
            return Err(LeaseRejected::default());
        };
        let device = udev.devices.get(&node).ok_or_else(LeaseRejected::default)?;
        let drm = device.drm_output_manager.device();
        let mut builder = DrmLeaseBuilder::new(drm);
        for conn in request.connectors {
            let Some((_, crtc)) = device.non_desktop_connectors.iter().find(|(handle, _)| *handle == conn)
            else {
                warn!("Lease requested for a desktop connector; denying");
                return Err(LeaseRejected::default());
            };
            builder.add_connector(conn);
            builder.add_crtc(*crtc);
            let planes = drm.planes(crtc).map_err(LeaseRejected::with_cause)?;
            let (primary, claim) = planes
                .primary
                .iter()
                .find_map(|plane| drm.claim_plane(plane.handle, *crtc).map(|claim| (plane, claim)))
                .ok_or_else(LeaseRejected::default)?;
            builder.add_plane(primary.handle, claim);
            if let Some((cursor, claim)) = planes
                .cursor
                .iter()
                .find_map(|plane| drm.claim_plane(plane.handle, *crtc).map(|claim| (plane, claim)))
            {
                builder.add_plane(cursor.handle, claim);
            }
        }
        Ok(builder)
    }

    fn new_active_lease(&mut self, node: DrmNode, lease: DrmLease) {
        if let Backend::Udev(udev) = &mut self.backend
            && let Some(device) = udev.devices.get_mut(&node)
        {
            device.active_leases.push(lease);
        }
    }

    fn lease_destroyed(&mut self, node: DrmNode, lease_id: u32) {
        if let Backend::Udev(udev) = &mut self.backend
            && let Some(device) = udev.devices.get_mut(&node)
        {
            device.active_leases.retain(|l| l.id() != lease_id);
        }
    }
}
