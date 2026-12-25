//! The stops of the test signals, sent until they count.
//!
//! The renderer plays a test until it is told to stop. So a stop is the one
//! command that must not be lost when the renderer is not known
//! (`osc::issued`): it waits here until it is. A test started since replaces
//! it, and another renderer has no test of ours.

use std::time::{Duration, Instant};

use rosc::OscType;

use super::Tick;
use crate::host::commands::{OscControlMsg, SharedState, send_control};

/// How long a lost link can go unnoticed: the heartbeat's timeout, and the
/// time between two looks at it.
const LOSS_WINDOW: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Test {
    Speaker,
    Object,
}

/// The last stop of each test, until it is replaced.
#[derive(Default, Debug)]
pub(crate) struct TestStops([Option<Stop>; 2]);

impl TestStops {
    /// The listener did not send this message, the renderer being unknown by
    /// then. If it was a stop, and not a start, it waits again.
    pub(crate) fn not_sent(&mut self, address: &str, args: &[OscType]) {
        for stop in self.0.iter_mut().flatten() {
            if stop.address == address && stop.args.first() == args.first() {
                stop.sent = None;
            }
        }
    }

    /// The link was found lost: a stop sent since it was may have gone
    /// nowhere, and waits again.
    pub(crate) fn link_lost(&mut self, now: Instant) {
        for stop in self.0.iter_mut().flatten() {
            stop.sent = stop
                .sent
                .filter(|at| now.saturating_duration_since(*at) >= LOSS_WINDOW);
        }
    }
}

#[derive(Debug)]
struct Stop {
    address: &'static str,
    args: Vec<OscType>,
    /// `None`: not yet.
    sent: Option<Instant>,
}

/// `test` is being started: no earlier stop of it is to be sent any more.
/// Unless the start itself is not sent, and what plays goes on.
pub(crate) fn started(state: &SharedState, test: Test) {
    if !state.renderer_known() {
        return;
    }
    state.inner.lock().unwrap().test_stops.0[test as usize] = None;
}

/// Stop `test` with this message, now or once the renderer is known.
pub(crate) fn stop(state: &SharedState, test: Test, address: &'static str, args: Vec<OscType>) {
    let known = state.renderer_known();
    let sent = known.then(Instant::now);
    {
        let mut live = state.inner.lock().unwrap();
        match &mut live.test_stops.0[test as usize] {
            // Any stop does to stop again. A muted object that is dragged
            // sends one per movement: nothing is copied for it.
            Some(stop) => stop.sent = sent,
            slot => {
                *slot = Some(Stop {
                    address,
                    args: args.clone(),
                    sent,
                });
            }
        }
    }
    if known {
        send(state, address, args);
    } else {
        // It may have become known since it was looked at.
        (state.waker)();
    }
}

fn send(state: &SharedState, address: &str, args: Vec<OscType>) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendArgs {
            address: address.to_owned(),
            args,
        },
    );
}

/// Woken by what it waits for, the renderer's state.
pub(crate) fn tick(state: &SharedState, now: Instant) -> Tick {
    if !state.renderer_known() {
        return Tick::idle();
    }
    let mut live = state.inner.lock().unwrap();
    for stop in live.test_stops.0.iter_mut().flatten() {
        if stop.sent.is_none() {
            stop.sent = Some(now);
            send(state, stop.address, stop.args.clone());
        }
    }
    Tick::idle()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::host::commands::gain;
    use crate::host::commands::tests::{announce, announce_nothing, state_with_outbox};
    use crate::host::services::{Services, speaker_test};
    use crate::osc::Outbox;
    use crate::osc_contract::{CONTROL_OBJECT_TEST, CONTROL_SPEAKER_TEST};

    fn object(state: &SharedState, on: bool) {
        gain::control_object_test(
            state,
            on,
            0.0,
            0.0,
            0.0,
            0.1,
            0.0,
            "test_only".into(),
            "pink".into(),
        );
    }

    fn sent(rx: &Outbox) -> Vec<(String, OscType)> {
        rx.try_iter()
            .map(|control| match control {
                crate::osc::Control::Send { address, args } => (address, args[0].clone()),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    fn stops() -> Vec<(String, OscType)> {
        vec![
            (CONTROL_SPEAKER_TEST.into(), OscType::Int(-1)),
            (CONTROL_OBJECT_TEST.into(), OscType::Int(0)),
        ]
    }

    /// The renderer plays until it is told to stop: a stop it cannot be sent
    /// yet is not lost, and goes through the running clock.
    #[test]
    fn a_stop_waits_for_the_renderer_to_be_known() {
        let (state, rx) = state_with_outbox(Arc::new(|| {}));
        let mut services = Services::default();
        speaker_test::start(&state, 2, -8.0, "test_only".into(), "toggle");
        object(&state, true);
        rx.try_iter().for_each(drop);
        announce_nothing(&state);
        speaker_test::stop(&state);
        object(&state, false);
        services.tick(&state, Instant::now());
        assert!(sent(&rx).is_empty());
        announce(&state);
        services.tick(&state, Instant::now());
        assert_eq!(sent(&rx), stops());
        services.tick(&state, Instant::now());
        assert!(sent(&rx).is_empty(), "once");
    }

    /// The start is not sent, so what played before goes on until stopped.
    #[test]
    fn a_start_that_is_not_sent_does_not_undo_the_stop_that_waits() {
        let (state, rx) = state_with_outbox(Arc::new(|| {}));
        announce_nothing(&state);
        gain::control_speaker_test(&state, -1, 0.0, "test_only".into());
        speaker_test::start(&state, 2, -8.0, "test_only".into(), "toggle");
        assert_eq!(state.read().speaker_test.running, None, "nothing plays");
        rx.try_iter().for_each(drop);
        announce(&state);
        tick(&state, Instant::now());
        assert_eq!(sent(&rx), stops()[..1]);
    }

    #[test]
    fn a_test_started_since_is_not_stopped_by_an_earlier_stop() {
        let (state, rx) = state_with_outbox(Arc::new(|| {}));
        announce_nothing(&state);
        object(&state, false);
        announce(&state);
        object(&state, true);
        rx.try_iter().for_each(drop);
        tick(&state, Instant::now());
        assert!(sent(&rx).is_empty());
    }

    /// The renderer was lost with the stop in the queue.
    #[test]
    fn a_stop_the_listener_did_not_send_waits_again() {
        let (state, rx) = state_with_outbox(Arc::new(|| {}));
        gain::control_speaker_test(&state, -1, 0.0, "test_only".into());
        object(&state, false);
        assert_eq!(sent(&rx).len(), 2);
        tick(&state, Instant::now());
        assert!(sent(&rx).is_empty());
        let not_sent = |id| {
            let mut live = state.inner.lock().unwrap();
            let stops = &mut live.test_stops;
            stops.not_sent(CONTROL_SPEAKER_TEST, &[OscType::Int(id)]);
        };
        not_sent(3);
        tick(&state, Instant::now());
        assert!(sent(&rx).is_empty(), "that was a start");
        not_sent(-1);
        tick(&state, Instant::now());
        assert_eq!(sent(&rx), stops()[..1]);
    }

    /// The loss is noticed after a while: what was sent meanwhile may have
    /// gone nowhere. An older stop arrived, and another client may be testing.
    #[test]
    fn a_stop_sent_as_the_link_was_being_lost_waits_again() {
        let (state, rx) = state_with_outbox(Arc::new(|| {}));
        object(&state, false);
        let given = Instant::now();
        rx.try_iter().for_each(drop);
        let lost = |at| state.inner.lock().unwrap().test_stops.link_lost(at);
        lost(given + LOSS_WINDOW);
        tick(&state, given);
        assert!(sent(&rx).is_empty());
        lost(given + LOSS_WINDOW / 2);
        tick(&state, given);
        assert_eq!(sent(&rx), stops()[1..]);
    }
}
