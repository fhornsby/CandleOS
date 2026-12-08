//! Animations: windows and popups fade in as they open, and switching
//! desktops slides the old desktop's windows out and the new one's in.
//!
//! Animations only change where and how opaque things are drawn: clients
//! never see them, and input goes to the final positions straight away.
//! The desktop's reduced-motion setting (Candle Settings → Appearance)
//! turns them off.
//!
//! A session also starts under a cover, the welcome screen (see
//! [`crate::shell::welcome`]), until its desktop is drawn behind it, so the
//! pieces of the desktop don't appear one by one; the login screen starts
//! under a black one.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use smithay::{
    backend::renderer::utils::with_renderer_surface_state,
    desktop::{LayerSurface, Window},
    reexports::wayland_server::{Resource, backend::ObjectId},
    utils::{IsAlive, Logical, Point},
    wayland::shell::wlr_layer::{Anchor, Layer},
};

const OPEN: Duration = Duration::from_millis(180);
const POPUP: Duration = Duration::from_millis(160);
const SWITCH: Duration = Duration::from_millis(260);
const COVER_FADE: Duration = Duration::from_millis(450);
/// The welcome screen gives way to the desktop quicker.
const WELCOME_FADE: Duration = Duration::from_millis(250);
/// The startup cover stops waiting for the desktop after this.
pub const COVER_TIMEOUT: Duration = Duration::from_secs(8);
/// How far popups and windows rise as they open.
const RISE: f64 = 10.0;

/// How a surface is drawn this frame: moved by `offset`, at `alpha`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Look {
    pub offset: Point<i32, Logical>,
    pub alpha: f32,
}

impl Look {
    pub fn still() -> Look {
        Look { offset: Point::from((0, 0)), alpha: 1.0 }
    }

    fn then(self, other: Look) -> Look {
        Look { offset: self.offset + other.offset, alpha: self.alpha * other.alpha }
    }
}

/// A desktop switch in progress.
#[derive(Debug)]
pub struct Slide {
    start: Instant,
    /// +1: the new desktop comes in from the right (it is further along).
    direction: i32,
    /// The old desktop's windows and where they were.
    pub outgoing: Vec<(Window, Point<i32, Logical>)>,
}

/// Over every screen while a session starts, until its desktop is drawn;
/// then it fades away.
#[derive(Debug, Clone, Copy)]
pub struct Cover {
    pub since: Instant,
    lifted: Option<Instant>,
    /// The welcome screen, rather than black.
    pub welcome: bool,
}

impl Cover {
    /// Black.
    pub fn new() -> Self {
        Self { since: Instant::now(), lifted: None, welcome: false }
    }

    /// The welcome screen.
    pub fn welcome() -> Self {
        Self { welcome: true, ..Self::new() }
    }

    fn fade(&self) -> Duration {
        if self.welcome { WELCOME_FADE } else { COVER_FADE }
    }

    pub fn is_lifted(&self) -> bool {
        self.lifted.is_some()
    }
}

#[derive(Debug)]
pub struct Animations {
    pub enabled: bool,
    /// The startup cover, while it is up or fading.
    pub cover: Option<Cover>,
    windows: Vec<(Window, Instant)>,
    /// Layer surfaces seen with content, and when they first had it.
    layers: HashMap<ObjectId, (LayerSurface, Instant)>,
    pub slide: Option<Slide>,
}

impl Default for Animations {
    fn default() -> Self {
        Self { enabled: true, cover: None, windows: Vec::new(), layers: HashMap::new(), slide: None }
    }
}

/// `CANDLE_ANIMATION_SLOWDOWN=10` plays animations ten times slower, to
/// look at them closely.
fn slowdown() -> f64 {
    static SLOWDOWN: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *SLOWDOWN.get_or_init(|| {
        std::env::var("CANDLE_ANIMATION_SLOWDOWN")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|v| *v > 0.0)
            .unwrap_or(1.0)
    })
}

fn eased(start: Instant, duration: Duration, now: Instant) -> Option<f64> {
    let t = now.saturating_duration_since(start).as_secs_f64() / (duration.as_secs_f64() * slowdown());
    // Cubic ease-out: quick at first, settling gently.
    (t < 1.0).then(|| 1.0 - (1.0 - t).powi(3))
}

impl Animations {
    /// Whether anything is still moving (so the next frame is needed).
    pub fn is_active(&self) -> bool {
        let now = Instant::now();
        self.enabled
            && (self.windows.iter().any(|(_, start)| eased(*start, OPEN, now).is_some())
                || self.layers.values().any(|(_, start)| eased(*start, POPUP, now).is_some())
                || self.slide.as_ref().is_some_and(|s| eased(s.start, SWITCH, now).is_some())
                || self.cover.is_some_and(|c| match c.lifted {
                    // The welcome screen's spinner turns.
                    None => c.welcome,
                    Some(at) => eased(at, c.fade(), now).is_some(),
                }))
    }

    /// How opaque the startup cover is this frame, if it is there.
    pub fn cover_alpha(&self) -> Option<f32> {
        let cover = self.cover?;
        match cover.lifted {
            None => Some(1.0),
            Some(_) if !self.enabled => None,
            Some(at) => eased(at, cover.fade(), Instant::now()).map(|t| (1.0 - t) as f32),
        }
    }

    /// The desktop is ready (or we stopped waiting): fade the cover away.
    pub fn lift_cover(&mut self) {
        if let Some(cover) = &mut self.cover
            && cover.lifted.is_none()
        {
            cover.lifted = Some(Instant::now());
        }
    }

    /// Drop finished animations and gone surfaces.
    pub fn prune(&mut self) {
        let now = Instant::now();
        self.windows.retain(|(window, start)| window.alive() && eased(*start, OPEN, now).is_some());
        // Layer surfaces stay listed while alive, so they only animate once.
        self.layers.retain(|_, (layer, _)| layer.alive());
        if self.slide.as_ref().is_some_and(|s| eased(s.start, SWITCH, now).is_none()) {
            self.slide = None;
        }
        if self.cover_alpha().is_none() {
            self.cover = None;
        }
    }

    pub fn window_opened(&mut self, window: &Window) {
        if self.enabled {
            self.windows.push((window.clone(), Instant::now()));
        }
    }

    pub fn begin_slide(&mut self, direction: i32, outgoing: Vec<(Window, Point<i32, Logical>)>) {
        if self.enabled && direction != 0 {
            self.slide = Some(Slide { start: Instant::now(), direction, outgoing });
        }
    }

    /// A window on the current desktop: opening, and sliding in after a
    /// desktop switch. `width` is the output's, for the slide distance.
    pub fn window(&self, window: &Window, width: i32) -> Look {
        if !self.enabled {
            return Look::still();
        }
        let now = Instant::now();
        let mut look = Look::still();
        if let Some(e) =
            self.windows.iter().find(|(w, _)| w == window).and_then(|(_, s)| eased(*s, OPEN, now))
        {
            look = look
                .then(Look { offset: Point::from((0, (RISE * (1.0 - e)).round() as i32)), alpha: e as f32 });
        }
        if let Some(slide) = &self.slide
            && let Some(e) = eased(slide.start, SWITCH, now)
        {
            let distance = f64::from(width) / 6.0 * (1.0 - e) * f64::from(slide.direction);
            look = look.then(Look { offset: Point::from((distance.round() as i32, 0)), alpha: e as f32 });
        }
        look
    }

    /// A window of the desktop being left, while the switch lasts.
    pub fn outgoing(&self, width: i32) -> Option<Look> {
        let slide = self.slide.as_ref()?;
        let e = eased(slide.start, SWITCH, Instant::now())?;
        let distance = -f64::from(width) / 6.0 * e * f64::from(slide.direction);
        Some(Look { offset: Point::from((distance.round() as i32, 0)), alpha: (1.0 - e) as f32 })
    }

    /// A layer surface: popups (start menu, quick settings, menus,
    /// notifications) fade in, rising from the edge they hang from. Panels
    /// and the wallpaper stay put.
    pub fn layer(&mut self, layer: &LayerSurface) -> Look {
        if !self.enabled {
            return Look::still();
        }
        let state = layer.cached_state();
        if !matches!(state.layer, Layer::Top | Layer::Overlay)
            || !matches!(state.exclusive_zone, smithay::wayland::shell::wlr_layer::ExclusiveZone::Neutral)
        {
            return Look::still();
        }
        let id = layer.wl_surface().id();
        let now = Instant::now();
        let start = match self.layers.get(&id) {
            Some((_, start)) => *start,
            None => {
                // Start once there is something to show.
                let has_content = with_renderer_surface_state(layer.wl_surface(), |s| s.buffer().is_some())
                    .unwrap_or(false);
                if !has_content {
                    return Look::still();
                }
                self.layers.insert(id, (layer.clone(), now));
                now
            }
        };
        let Some(e) = eased(start, POPUP, now) else {
            return Look::still();
        };
        let anchor = state.anchor;
        let rise = (RISE * (1.0 - e)).round() as i32;
        let dy = if anchor.contains(Anchor::BOTTOM) && !anchor.contains(Anchor::TOP) {
            rise
        } else if anchor.contains(Anchor::TOP) && !anchor.contains(Anchor::BOTTOM) {
            -rise
        } else {
            0
        };
        Look { offset: Point::from((0, dy)), alpha: e as f32 }
    }
}
