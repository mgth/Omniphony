//! Takes back to the renderer the wait for the answer to a profile
//! operation, or for a profile's values, when it has lasted too long.
//!
//! The wait holds fields and actions back, and time alone releases nothing:
//! after a refusal the renderer only logs, or a datagram lost, what is shown
//! is not known to be what a commit would land on. The renderer is asked for
//! its state again, now and then by the listener for as long as no whole
//! snapshot comes (`StateSync`), and the whole snapshot it answers with ends
//! the wait (`ProfileSettle`).
//!
//! A renderer older than the state generation has no such request. There
//! the wait is given up, as it used to be.

use std::time::Instant;

use super::Tick;
use crate::host::commands::SharedState;
use crate::osc::dispatch::Settle;

pub fn tick(state: &SharedState, now: Instant) -> Tick {
    let mut live = state.inner.lock().unwrap();
    let (settle, next) = live.profile_settle.tick(now);
    if settle == Settle::Nothing {
        return Tick {
            changed: false,
            next,
        };
    }
    if !live.state_sync.counted() {
        live.profile_settle.give_up();
        return Tick {
            changed: true,
            next: None,
        };
    }
    live.state_sync.ask();
    drop(live);
    // Now, not at the next packet: an idle renderer sends one every few
    // seconds only.
    let _ = state.osc_tx.send(crate::osc::Control::RefreshState);
    Tick {
        changed: false,
        next: None,
    }
}
