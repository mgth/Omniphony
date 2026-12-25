//! The messages of the test signals, sent until they count.
//!
//! The renderer plays a test until it is told to stop, and never says how it
//! plays it: what the Studio shows of a test is what was asked. So the last
//! thing asked must not be lost when the renderer is not known (`osc::issued`):
//! it waits here until it is.
//!
//! Except a start. One given to a renderer that is not known is not sent, like
//! any command: nothing begins to play long after the button was pressed. And
//! another renderer has no test of ours.

use std::time::{Duration, Instant};

use rosc::OscType;

use super::Tick;
use crate::host::commands::gain::TestAsk;
use crate::host::commands::{OscControlMsg, SharedState, send_control};
use crate::osc::dispatch::Live;
use crate::osc_contract;

/// How long a lost link can go unnoticed: the heartbeat's timeout, and the
/// time between two looks at it.
const LOSS_WINDOW: Duration = Duration::from_secs(15);

/// In the order what waits is sent: an orbit before the object that follows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Test {
    Speaker,
    Orbit,
    Object,
}

impl Test {
    const ALL: [Self; 3] = [Self::Speaker, Self::Orbit, Self::Object];

    fn address(self) -> &'static str {
        match self {
            Self::Speaker => osc_contract::CONTROL_SPEAKER_TEST,
            Self::Orbit => osc_contract::CONTROL_OBJECT_TEST_ROTATION,
            Self::Object => osc_contract::CONTROL_OBJECT_TEST,
        }
    }
}

/// The last message of each test, until it is replaced.
#[derive(Default, Debug)]
pub(crate) struct TestStops([Option<Kept>; 3]);

impl TestStops {
    /// The listener did not send this message, the renderer being unknown by
    /// then. If it is the last one, and not an earlier one the other way (a
    /// start before a stop), it waits again.
    pub(crate) fn not_sent(&mut self, address: &str, args: &[OscType]) {
        for (test, kept) in Test::ALL.iter().zip(&mut self.0) {
            let Some(kept) = kept else { continue };
            if test.address() == address && kept.args.first() == args.first() {
                kept.sent = None;
            }
        }
    }

    /// The link was found lost: what was sent since it was may have gone
    /// nowhere, and waits again.
    pub(crate) fn link_lost(&mut self, now: Instant) {
        for kept in self.0.iter_mut().flatten() {
            kept.sent = kept
                .sent
                .filter(|at| now.saturating_duration_since(*at) >= LOSS_WINDOW);
        }
    }

    fn keep(&mut self, test: Test, args: &[OscType], sent: Option<Instant>) {
        match &mut self.0[test as usize] {
            // A drag sends one per movement: only what changes is copied, and
            // that is numbers.
            Some(kept) if kept.args.len() == args.len() => {
                kept.sent = sent;
                for (kept, new) in kept.args.iter_mut().zip(args) {
                    if kept != new {
                        kept.clone_from(new);
                    }
                }
            }
            slot => {
                let args = args.to_vec();
                *slot = Some(Kept { args, sent });
            }
        }
    }
}

#[derive(Debug)]
struct Kept {
    args: Vec<OscType>,
    /// `None`: not yet.
    sent: Option<Instant>,
}

/// Give a test's message, now or, unless it starts one, once the renderer is
/// known. Whether that is now.
///
/// With the model held: whether the renderer is known changes only under it,
/// so the answer, what is kept here and what the command is issued under agree.
/// The caller wakes the clock when the answer is no.
pub(crate) fn give(
    state: &SharedState,
    live: &mut Live,
    test: Test,
    ask: TestAsk,
    args: Vec<OscType>,
) -> bool {
    let known = state.renderer_known();
    let start = ask == TestAsk::Start;
    match test {
        // What plays goes on.
        _ if start && !known => {}
        // Its safety window runs from now: it is not begun again later.
        Test::Speaker if start => live.test_stops.0[test as usize] = None,
        _ => {
            let sent = known.then(Instant::now);
            live.test_stops.keep(test, &args, sent);
        }
    }
    // A start that is not sent goes to the listener all the same, which says so.
    if known || start {
        send(state, test, args);
    }
    known
}

fn send(state: &SharedState, test: Test, args: Vec<OscType>) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendArgs {
            address: test.address().to_owned(),
            args,
        },
    );
}

/// Woken by what it waits for, the renderer's state.
pub(crate) fn tick(state: &SharedState, now: Instant) -> Tick {
    let mut live = state.inner.lock().unwrap();
    if !state.renderer_known() {
        return Tick::idle();
    }
    for (test, kept) in Test::ALL.into_iter().zip(&mut live.test_stops.0) {
        let Some(kept) = kept else { continue };
        if kept.sent.is_none() {
            kept.sent = Some(now);
            send(state, test, kept.args.clone());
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
        let ask = if on { TestAsk::Start } else { TestAsk::Stop };
        ask_object(state, ask, 0.0);
    }

    fn ask_object(state: &SharedState, ask: TestAsk, x: f32) -> bool {
        gain::control_object_test(
            state,
            ask,
            x,
            0.0,
            0.0,
            0.1,
            0.0,
            "test_only".into(),
            "pink".into(),
        )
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

    /// The panel shows what was asked, and nothing corrects it: muted then
    /// unmuted, or moved, with the link lost, the test goes on as shown.
    #[test]
    fn the_last_change_of_a_playing_object_test_waits_in_place_of_a_stop() {
        let (state, rx) = state_with_outbox(Arc::new(|| {}));
        assert!(ask_object(&state, TestAsk::Start, 0.0));
        rx.try_iter().for_each(drop);
        announce_nothing(&state);
        assert!(!ask_object(&state, TestAsk::Stop, 0.0));
        ask_object(&state, TestAsk::Change, 0.25);
        ask_object(&state, TestAsk::Change, 0.5);
        gain::control_object_test_rotation(&state, "z".into(), 1.0, 4.0, 0.0, 0.0);
        assert!(sent(&rx).is_empty(), "nor told as not sent");
        announce(&state);
        tick(&state, Instant::now());
        let given: Vec<_> = rx.try_iter().collect();
        let [orbit, object] = &given[..] else {
            panic!("{given:?}");
        };
        let of = |control: &crate::osc::Control| match control {
            crate::osc::Control::Send { address, args } => (address.clone(), args.clone()),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            of(orbit).0,
            crate::osc_contract::CONTROL_OBJECT_TEST_ROTATION
        );
        let (address, args) = of(object);
        assert_eq!(address, CONTROL_OBJECT_TEST);
        assert_eq!(args[..2], [OscType::Int(1), OscType::Float(0.5)]);
        tick(&state, Instant::now());
        assert!(sent(&rx).is_empty(), "once");
    }

    /// Nothing begins to play long after the button was pressed.
    #[test]
    fn a_start_given_to_an_unknown_renderer_is_not_sent_later() {
        let (state, rx) = state_with_outbox(Arc::new(|| {}));
        announce_nothing(&state);
        assert!(!ask_object(&state, TestAsk::Start, 0.0));
        speaker_test::start(&state, 2, -8.0, "test_only".into(), "toggle");
        // For the listener to say it is not sent.
        assert_eq!(sent(&rx).len(), 2);
        announce(&state);
        tick(&state, Instant::now());
        assert!(sent(&rx).is_empty());
    }

    /// A drag was on its way when the renderer was lost: the last movement is
    /// what is shown, not the first one the listener gives back.
    #[test]
    fn a_drag_the_listener_did_not_send_ends_where_it_is_shown() {
        let (state, rx) = state_with_outbox(Arc::new(|| {}));
        ask_object(&state, TestAsk::Start, 0.0);
        ask_object(&state, TestAsk::Change, 0.25);
        ask_object(&state, TestAsk::Change, 0.5);
        for control in rx.try_iter() {
            let crate::osc::Control::Send { address, args } = control else {
                panic!("{control:?}");
            };
            state
                .inner
                .lock()
                .unwrap()
                .test_stops
                .not_sent(&address, &args);
        }
        tick(&state, Instant::now());
        let Ok(crate::osc::Control::Send { args, .. }) = rx.try_recv() else {
            panic!("nothing sent");
        };
        assert_eq!(args[1], OscType::Float(0.5));
        assert!(rx.try_recv().is_err());
    }

    /// The renderer becomes known, or is lost, at any time on the listener's
    /// thread. Whatever is sent of a start, its safety window is armed for it.
    #[test]
    fn a_start_is_armed_exactly_when_it_is_sent() {
        use crate::osc::issued::Issued;
        use std::sync::atomic::{AtomicBool, Ordering};
        let (state, rx) = state_with_outbox(Arc::new(|| {}));
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    announce_nothing(&state);
                    announce(&state);
                }
            });
            let mut wrong = 0;
            for _ in 0..20_000 {
                speaker_test::start(&state, 2, -8.0, "test_only".into(), "burst");
                let armed = {
                    let mut live = state.inner.lock().unwrap();
                    std::mem::take(&mut live.speaker_test).running.is_some()
                };
                let issued = rx.next().expect("a start").issued;
                wrong += usize::from(armed != (issued == Issued::Plain));
            }
            done.store(true, Ordering::Relaxed);
            assert_eq!(wrong, 0);
        });
    }
}
