//! Takes back to the renderer the wait for the answer to a profile
//! operation, or for a profile's values, when it has lasted too long.
//!
//! The wait holds fields and actions back, and time alone releases nothing
//! while the renderer can be asked: after a refusal it only logs, or a
//! datagram lost, what is shown is not known to be what a commit would land
//! on. The renderer is asked for its state again, now and then by the
//! listener for as long as no whole snapshot comes (`StateSync`), and the
//! whole snapshot it answers with ends the wait (`ProfileSettle`).
//!
//! A renderer older than the state generation (contract revision 0, as its
//! registration said) has no such request: there the wait is given up, as
//! the lesser harm. One whose revision is not known yet (its registration's
//! snapshot is still to come) is asked like a recent one; that snapshot ends
//! the wait whichever it turns out to be.

use std::time::Instant;

use super::Tick;
use crate::host::commands::SharedState;
use crate::osc::dispatch::Settle;

pub fn tick(state: &SharedState, now: Instant) -> Tick {
    let mut live = state.inner.lock().unwrap();
    // The second half of a two-step profile action, whose first the
    // renderer has just announced done.
    if let Some((op, issued)) = live.profile_settle.take_ready() {
        drop(live);
        crate::host::commands::profiles::follow_up(state, op, issued);
        // Its own wait starts now: come back for its deadline.
        return Tick {
            changed: true,
            next: Some(now),
        };
    }
    let (settle, next) = live.profile_settle.tick(now);
    if settle == Settle::Nothing {
        return Tick {
            changed: false,
            next,
        };
    }
    if live.engine_counts_state() == Some(false) {
        live.profile_settle.give_up();
        return Tick {
            changed: true,
            next: None,
        };
    }
    // Asked again by the listener until a whole snapshot comes. Queued
    // now, not at the next packet (an idle renderer sends one every few
    // seconds only), and under the model's lock: behind every operation
    // recorded before, which `profiles` queues under that lock too.
    live.state_sync.ask();
    let _ = state.osc_tx.send(crate::osc::Control::RefreshState);
    drop(live);
    Tick {
        changed: false,
        next: None,
    }
}
