//! Turning the screens off when nobody is using the computer, and back on
//! at the first touch of a key, the mouse or the touchpad.
//!
//! After `screen-off-minutes` (desktop settings; 10 by default, 0 for
//! never) without input, the outputs are switched off (DPMS off: the CRTCs
//! are disabled, so monitors go to standby). Apps that keep the screen
//! awake (an idle inhibitor on a visible surface: video players,
//! presentations) prevent it, as they prevent locking.

use std::time::{Duration, Instant};

use smithay::reexports::calloop::{
    LoopHandle,
    timer::{TimeoutAction, Timer},
};
use tracing::{info, warn};

use crate::state::State;

const CHECK_EVERY: Duration = Duration::from_secs(5);

pub fn watch(loop_handle: &LoopHandle<'static, State>) {
    let result = loop_handle.insert_source(Timer::from_duration(CHECK_EVERY), |_, _, state| {
        check(state);
        TimeoutAction::ToDuration(CHECK_EVERY)
    });
    if let Err(err) = result {
        warn!("Cannot turn screens off when idle: {err}");
    }
}

fn check(state: &mut State) {
    let lindos = &state.lindos;
    let Some(after) = lindos.screen_off_after else {
        return;
    };
    if lindos.screens_off || lindos.idle_inhibited || lindos.last_activity.elapsed() < after {
        return;
    }
    info!("Idle: turning the screens off");
    state.lindos.screens_off = true;
    state.backend.set_screens_on(false);
}

/// Input happened: note it, and wake the screens if they are off.
pub fn activity(state: &mut State) {
    state.lindos.last_activity = Instant::now();
    if state.lindos.screens_off {
        info!("Input: turning the screens on");
        state.lindos.screens_off = false;
        state.backend.set_screens_on(true);
        state.lindos.queue_redraw_all();
    }
}

/// `screen-off-minutes` as a duration; `None` for never.
pub fn from_minutes(minutes: Option<f64>) -> Option<Duration> {
    let minutes = minutes.unwrap_or(10.0);
    (minutes > 0.0).then(|| Duration::from_secs_f64(minutes * 60.0))
}
