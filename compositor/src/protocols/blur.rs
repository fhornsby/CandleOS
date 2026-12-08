//! Client-requested background blur.
//!
//! * `ext-background-effect-v1`: the standard protocol (GTK, Qt 6.9+, ...).
//! * `org_kde_kwin_blur`: KDE's protocol, used by Qt/KDE apps and many
//!   others that predate the standard.
//!
//! Both set a blur region per `wl_surface`, double-buffered and applied on
//! the next `wl_surface.commit`. X11 windows ask through
//! `_KDE_NET_WM_BLUR_BEHIND_REGION` instead (see `xwayland.rs`), and
//! Avalonia's Wayland backend, which has no blur API, is covered by the
//! `blur.app-ids` rule in the compositor config.

use std::sync::Mutex;

use smithay::{
    reexports::wayland_server::{
        Client, DataInit, DisplayHandle, GlobalDispatch, New, Resource,
        backend::{ClientId, GlobalId},
        protocol::{wl_region::WlRegion, wl_surface::WlSurface},
    },
    utils::{Logical, Rectangle},
    wayland::{
        Dispatch2, GlobalDispatch2,
        compositor::{RectangleKind, get_region_attributes, with_states},
    },
};
use wayland_protocols::ext::background_effect::v1::server::{
    ext_background_effect_manager_v1::{self, ExtBackgroundEffectManagerV1},
    ext_background_effect_surface_v1::{self, ExtBackgroundEffectSurfaceV1},
};
use wayland_protocols_plasma::blur::server::{
    org_kde_kwin_blur::{self, OrgKdeKwinBlur},
    org_kde_kwin_blur_manager::{self, OrgKdeKwinBlurManager},
};

use crate::state::State;

/// Where a surface wants its background blurred.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlurRegion {
    /// The whole surface.
    Whole,
    /// These rectangles, surface-local.
    Rects(Vec<Rectangle<i32, Logical>>),
}

#[derive(Default)]
struct SurfaceBlur {
    /// `Some(x)`: the next commit sets the region to `x`.
    pending: Option<Option<BlurRegion>>,
    current: Option<BlurRegion>,
    /// An `ext_background_effect_surface_v1` exists for this surface.
    has_ext_object: bool,
}

type SurfaceBlurData = Mutex<SurfaceBlur>;

fn with_blur<T>(surface: &WlSurface, f: impl FnOnce(&mut SurfaceBlur) -> T) -> T {
    with_states(surface, |states| {
        let data = states.data_map.get_or_insert_threadsafe(SurfaceBlurData::default);
        f(&mut data.lock().unwrap())
    })
}

/// The blur region currently in effect for `surface`.
pub fn current(surface: &WlSurface) -> Option<BlurRegion> {
    with_states(surface, |states| {
        states.data_map.get::<SurfaceBlurData>().and_then(|data| data.lock().unwrap().current.clone())
    })
}

/// Apply pending blur state; called on every `wl_surface.commit`.
pub fn commit(surface: &WlSurface) {
    with_states(surface, |states| {
        if let Some(data) = states.data_map.get::<SurfaceBlurData>() {
            let mut blur = data.lock().unwrap();
            if let Some(pending) = blur.pending.take() {
                blur.current = pending;
            }
        }
    });
}

fn region_rects(region: &WlRegion) -> Vec<Rectangle<i32, Logical>> {
    let attributes = get_region_attributes(region);
    let mut rects: Vec<Rectangle<i32, Logical>> = Vec::new();
    for (kind, rect) in attributes.rects {
        match kind {
            RectangleKind::Add => rects.push(rect),
            RectangleKind::Subtract => {
                rects = rects.into_iter().flat_map(|r| r.subtract_rect(rect)).collect();
            }
        }
    }
    rects.retain(|r| !r.is_empty());
    rects
}

/// Keeps the two blur globals; they live as long as the compositor.
pub struct BlurProtocolState {
    _ext_global: GlobalId,
    _kde_global: GlobalId,
    /// Bound `ext_background_effect_manager_v1`s, told again when blur turns
    /// on or off (the Translucency setting).
    ext_managers: Vec<ExtBackgroundEffectManagerV1>,
}

impl BlurProtocolState {
    pub fn new<D>(dh: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<ExtBackgroundEffectManagerV1, ExtGlobalData>
            + GlobalDispatch<OrgKdeKwinBlurManager, KdeGlobalData>
            + 'static,
    {
        Self {
            _ext_global: dh.create_global::<D, ExtBackgroundEffectManagerV1, _>(1, ExtGlobalData),
            _kde_global: dh.create_global::<D, OrgKdeKwinBlurManager, _>(1, KdeGlobalData),
            ext_managers: Vec::new(),
        }
    }

    /// Blur turned on or off: "the compositor may send this event again
    /// when the supported effects change", so apps can stop being
    /// see-through where nothing blurs behind them.
    pub fn blur_enabled_changed(&mut self, enabled: bool) {
        self.ext_managers.retain(|m| m.is_alive());
        for manager in &self.ext_managers {
            manager.capabilities(ext_capabilities(enabled));
        }
    }
}

fn ext_capabilities(blur: bool) -> ext_background_effect_manager_v1::Capability {
    if blur {
        ext_background_effect_manager_v1::Capability::Blur
    } else {
        ext_background_effect_manager_v1::Capability::empty()
    }
}

// ---------------------------------------------------------------------------
// ext-background-effect-v1
// ---------------------------------------------------------------------------

pub struct ExtGlobalData;
pub struct ExtManagerData;
/// User data of an `ext_background_effect_surface_v1`.
pub struct ExtSurfaceData(smithay::reexports::wayland_server::Weak<WlSurface>);

impl GlobalDispatch2<ExtBackgroundEffectManagerV1, State> for ExtGlobalData {
    fn bind(
        &self,
        state: &mut State,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ExtBackgroundEffectManagerV1>,
        data_init: &mut DataInit<'_, State>,
    ) {
        let manager = data_init.init(resource, ExtManagerData);
        manager.capabilities(ext_capabilities(state.candle.blur_enabled()));
        let managers = &mut state.candle.blur_protocol_state.ext_managers;
        managers.retain(|m| m.is_alive());
        managers.push(manager);
    }
}

impl Dispatch2<ExtBackgroundEffectManagerV1, State> for ExtManagerData {
    fn request(
        &self,
        _state: &mut State,
        _client: &Client,
        resource: &ExtBackgroundEffectManagerV1,
        request: ext_background_effect_manager_v1::Request,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        match request {
            ext_background_effect_manager_v1::Request::GetBackgroundEffect { id, surface } => {
                let exists = with_blur(&surface, |blur| std::mem::replace(&mut blur.has_ext_object, true));
                if exists {
                    resource.post_error(
                        ext_background_effect_manager_v1::Error::BackgroundEffectExists,
                        "the surface already has a background effect object",
                    );
                    return;
                }
                data_init.init(id, ExtSurfaceData(surface.downgrade()));
            }
            ext_background_effect_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch2<ExtBackgroundEffectSurfaceV1, State> for ExtSurfaceData {
    fn request(
        &self,
        _state: &mut State,
        _client: &Client,
        resource: &ExtBackgroundEffectSurfaceV1,
        request: ext_background_effect_surface_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
        let Ok(surface) = self.0.upgrade() else {
            if matches!(request, ext_background_effect_surface_v1::Request::SetBlurRegion { .. }) {
                resource.post_error(
                    ext_background_effect_surface_v1::Error::SurfaceDestroyed,
                    "the surface has been destroyed",
                );
            }
            return;
        };
        match request {
            ext_background_effect_surface_v1::Request::SetBlurRegion { region } => {
                let region =
                    region.map(|r| region_rects(&r)).filter(|r| !r.is_empty()).map(BlurRegion::Rects);
                with_blur(&surface, |blur| blur.pending = Some(region));
            }
            ext_background_effect_surface_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(&self, _state: &mut State, _client: ClientId, _resource: &ExtBackgroundEffectSurfaceV1) {
        if let Ok(surface) = self.0.upgrade() {
            with_blur(&surface, |blur| {
                blur.has_ext_object = false;
                // "The effect regions will be removed on the next commit."
                blur.pending = Some(None);
            });
        }
    }
}

// ---------------------------------------------------------------------------
// org_kde_kwin_blur
// ---------------------------------------------------------------------------

pub struct KdeGlobalData;
pub struct KdeManagerData;
/// User data of an `org_kde_kwin_blur`: its surface and uncommitted region.
pub struct KdeBlurData {
    surface: smithay::reexports::wayland_server::Weak<WlSurface>,
    /// `None`: whole surface.
    region: Mutex<Option<Vec<Rectangle<i32, Logical>>>>,
}

impl GlobalDispatch2<OrgKdeKwinBlurManager, State> for KdeGlobalData {
    fn bind(
        &self,
        _state: &mut State,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<OrgKdeKwinBlurManager>,
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, KdeManagerData);
    }
}

impl Dispatch2<OrgKdeKwinBlurManager, State> for KdeManagerData {
    fn request(
        &self,
        _state: &mut State,
        _client: &Client,
        _resource: &OrgKdeKwinBlurManager,
        request: org_kde_kwin_blur_manager::Request,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        match request {
            org_kde_kwin_blur_manager::Request::Create { id, surface } => {
                data_init.init(id, KdeBlurData { surface: surface.downgrade(), region: Mutex::new(None) });
            }
            org_kde_kwin_blur_manager::Request::Unset { surface } => {
                with_blur(&surface, |blur| blur.pending = Some(None));
            }
            _ => {}
        }
    }
}

impl Dispatch2<OrgKdeKwinBlur, State> for KdeBlurData {
    fn request(
        &self,
        _state: &mut State,
        _client: &Client,
        _resource: &OrgKdeKwinBlur,
        request: org_kde_kwin_blur::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
        match request {
            org_kde_kwin_blur::Request::SetRegion { region } => {
                *self.region.lock().unwrap() = region.map(|r| region_rects(&r));
            }
            org_kde_kwin_blur::Request::Commit => {
                if let Ok(surface) = self.surface.upgrade() {
                    let region = match self.region.lock().unwrap().clone() {
                        None => Some(BlurRegion::Whole),
                        Some(rects) if rects.is_empty() => None,
                        Some(rects) => Some(BlurRegion::Rects(rects)),
                    };
                    with_blur(&surface, |blur| blur.pending = Some(region));
                }
            }
            org_kde_kwin_blur::Request::Release => {}
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_subtraction() {
        let a: Rectangle<i32, Logical> = Rectangle::new((0, 0).into(), (100, 100).into());
        let b: Rectangle<i32, Logical> = Rectangle::new((0, 0).into(), (100, 50).into());
        let rest = a.subtract_rect(b);
        assert_eq!(rest.iter().map(|r| r.size.w * r.size.h).sum::<i32>(), 5000);
    }
}
