//! Ends the wait for the answer to a profile operation, or for a profile's
//! values, when it has lasted too long.
//!
//! The wait holds fields and actions back. A refusal the renderer only logs
//! is answered by nothing, so the end of the wait is an event of its own:
//! without it the fields stay as they were drawn until something else
//! happens.

use std::time::Instant;

use super::Tick;
use crate::host::commands::SharedState;

pub fn tick(state: &SharedState, now: Instant) -> Tick {
    let (changed, next) = state.inner.lock().unwrap().profile_settle.tick(now);
    Tick { changed, next }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::commands::layout_io::DraftContext;
    use std::time::Duration;

    /// A switch the renderer refuses without a word: the fields and the
    /// actions come back when the wait is given up, with no frame drawn and
    /// no packet received, and the view is told.
    #[test]
    fn a_wait_given_up_is_ended_without_frames() {
        let state = crate::host::commands::tests::state();
        assert!(tick(&state, Instant::now()).next.is_none());
        crate::host::commands::profiles::control_profile_switch(&state, "Gone".into(), false);
        assert!(!DraftContext::fields_settled(&state));
        assert!(!DraftContext::actions_settled(&state));
        let now = Instant::now();
        let waiting = tick(&state, now);
        assert!(!waiting.changed);
        let due = waiting.next.expect("the wait has an end");
        assert!(due > now && due <= now + Duration::from_secs(4));
        assert!(!tick(&state, due - Duration::from_millis(1)).changed);
        assert!(!DraftContext::fields_settled(&state));
        let ended = tick(&state, due);
        assert!(ended.changed);
        assert!(ended.next.is_none());
        assert!(DraftContext::fields_settled(&state));
        assert!(DraftContext::actions_settled(&state));
        assert!(!tick(&state, due + Duration::from_secs(1)).changed);
    }
}
