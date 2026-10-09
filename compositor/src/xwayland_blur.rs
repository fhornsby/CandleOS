//! `_KDE_NET_WM_BLUR_BEHIND_REGION` for X11 windows.
//!
//! Avalonia's X11 backend (and KDE/Qt apps) ask for blur behind a window
//! with this property: a list of x, y, width, height quadruples in window
//! coordinates, or an empty list for the whole window. Smithay's window
//! manager does not report arbitrary properties, so a watcher thread with
//! its own X connection follows the property on mapped windows. The
//! compositor thread never blocks on X: it only queues window ids and gets
//! results back through a calloop channel.

use std::{
    sync::mpsc::{self, Receiver, Sender},
    time::Duration,
};

use smithay::{
    reexports::calloop::{LoopHandle, channel},
    utils::{Logical, Rectangle},
};
use tracing::{debug, warn};
use x11rb::{
    connection::Connection,
    protocol::{
        Event,
        xproto::{AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, Window as XWindow},
    },
    rust_connection::RustConnection,
};

use crate::{protocols::blur::BlurRegion, state::State};

/// A window's blur region in X11 pixels, `None` when it asks for none.
pub type X11BlurUpdate = (u32, Option<Vec<[u32; 4]>>);

pub struct BlurWatcher {
    windows: Sender<u32>,
}

impl BlurWatcher {
    pub fn start(display: u32, handle: &LoopHandle<'static, State>) -> Option<Self> {
        let (results, receiver) = channel::channel::<X11BlurUpdate>();
        let (windows, window_rx) = mpsc::channel();
        handle
            .insert_source(receiver, |event, _, state| {
                if let channel::Event::Msg((id, region)) = event {
                    apply(state, id, region);
                }
            })
            .ok()?;
        std::thread::Builder::new()
            .name("x11-blur".into())
            .spawn(move || {
                if let Err(err) = run(display, &window_rx, &results) {
                    warn!("X11 blur watcher stopped: {err}");
                }
            })
            .ok()?;
        Some(Self { windows })
    }

    /// Start following the blur property of a mapped toplevel.
    pub fn watch(&self, window: u32) {
        let _ = self.windows.send(window);
    }
}

fn read(conn: &RustConnection, atom: u32, window: XWindow) -> Option<Option<Vec<[u32; 4]>>> {
    let reply = conn.get_property(false, window, atom, AtomEnum::CARDINAL, 0, 4 * 64).ok()?.reply().ok()?;
    if reply.type_ == u32::from(AtomEnum::NONE) {
        return Some(None);
    }
    let values: Vec<u32> = reply.value32()?.collect();
    Some(Some(values.as_chunks::<4>().0.to_vec()))
}

fn run(
    display: u32,
    windows: &Receiver<u32>,
    results: &channel::Sender<X11BlurUpdate>,
) -> anyhow::Result<()> {
    let (conn, _) = RustConnection::connect(Some(&format!(":{display}")))?;
    let atom = conn.intern_atom(false, b"_KDE_NET_WM_BLUR_BEHIND_REGION")?.reply()?.atom;
    loop {
        loop {
            match windows.try_recv() {
                Ok(window) => {
                    let mask = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
                    // The window may already be gone; that is fine.
                    if conn.change_window_attributes(window, &mask).is_ok()
                        && let Some(region) = read(&conn, atom, window)
                    {
                        let _ = results.send((window, region));
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
            }
        }
        conn.flush()?;
        while let Some(event) = conn.poll_for_event()? {
            if let Event::PropertyNotify(notify) = event
                && notify.atom == atom
                && let Some(region) = read(&conn, atom, notify.window)
            {
                let _ = results.send((notify.window, region));
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn apply(state: &mut State, id: u32, region: Option<Vec<[u32; 4]>>) {
    let lindos = &mut state.lindos;
    let scale = lindos.xwayland.scale.max(1.0);
    let Some(window) = lindos
        .space
        .elements()
        .chain(lindos.minimized_windows.iter())
        .chain(lindos.hidden_windows.iter())
        .find(|w| w.x11_surface().is_some_and(|x| x.window_id() == id))
        .cloned()
    else {
        return;
    };
    // X11 coordinates are scaled by the Xwayland client scale.
    let region = region.map(|rects| {
        if rects.is_empty() {
            BlurRegion::Whole
        } else {
            BlurRegion::Rects(
                rects
                    .into_iter()
                    .map(|[x, y, w, h]| {
                        Rectangle::<f64, Logical>::new(
                            (x as f64 / scale, y as f64 / scale).into(),
                            (w as f64 / scale, h as f64 / scale).into(),
                        )
                        .to_i32_round()
                    })
                    .collect(),
            )
        }
    });
    debug!(window = id, ?region, "X11 blur region");
    crate::shell::window_state(&window).x11_blur = region;
    lindos.queue_redraw_all();
}
