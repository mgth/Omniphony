//! The second step of a profile action that takes two: switch to the profile
//! just created, delete the profile just switched away from.
//!
//! The renderer may refuse the first step, or run another profile by the time
//! it hears it, so the second is sent only once the renderer says the first is
//! done. It is not kept for long, nor past another profile action or the
//! connection: late, it would act on a choice nobody remembers making.

use std::time::{Duration, Instant};

use super::Tick;
use crate::host::commands::{SharedState, profiles};
use crate::osc::dispatch::Live;

/// How long the renderer has to say it runs the other profile before a delete
/// is given up: a lost announcement is noticed at the next heartbeat, 5 s
/// apart, and asked again.
const DELETE_PATIENCE: Duration = Duration::from_secs(10);
/// How long it has to say the new profile exists. Shorter: the switch drops
/// what was edited since the profile was made.
const SWITCH_PATIENCE: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Switch to this profile, once it exists.
    SwitchTo(String),
    /// Delete `name`, once `running` is the profile that runs.
    Delete { name: String, running: String },
}

impl Step {
    fn due(&self, live: &Live) -> bool {
        match self {
            Self::SwitchTo(name) => live.app.profile_names.contains(name),
            Self::Delete { running, .. } => live.app.active_profile.as_ref() == Some(running),
        }
    }

    fn patience(&self) -> Duration {
        match self {
            Self::SwitchTo(_) => SWITCH_PATIENCE,
            Self::Delete { .. } => DELETE_PATIENCE,
        }
    }
}

/// A second step waiting for its first.
#[derive(Clone, Debug)]
pub struct Pending {
    step: Step,
    until: Instant,
}

impl Pending {
    pub fn new(step: Step) -> Self {
        Self {
            until: Instant::now() + step.patience(),
            step,
        }
    }

    /// The log line of a step that will not be sent.
    pub fn given_up(&self, why: &str) -> String {
        match &self.step {
            Step::SwitchTo(name) => format!("Not switched to the new profile \"{name}\": {why}"),
            Step::Delete { name, .. } => format!("Profile \"{name}\" not deleted: {why}"),
        }
    }
}

pub fn tick(state: &SharedState, now: Instant) -> Tick {
    // Mostly there is none: the connection's lock can be held across a write
    // to disk, and this clock also ends the test signals.
    if state.inner.lock().unwrap().profile_step.is_none() {
        return Tick::idle();
    }
    // Held until the step is queued: no reconnection gets in between.
    let session = state.connection_request.lock().unwrap();
    let step = {
        let mut live = state.inner.lock().unwrap();
        let Some(pending) = &live.profile_step else {
            return Tick::idle();
        };
        if now >= pending.until {
            let message = pending.given_up("the renderer did not say the step before was done");
            live.profile_step = None;
            live.push_log("warn", "studio", message);
            return Tick {
                changed: true,
                next: None,
            };
        }
        // Not while another renderer is being connected to: it was asked
        // nothing. The connection, once made, drops the step.
        let leaving =
            live.pending_connection_request.is_some() || live.queued_connection_request.is_some();
        if leaving || !pending.step.due(&live) {
            return Tick {
                changed: false,
                next: Some(pending.until),
            };
        }
        // The profile it waited for came after this pass began: issued for the
        // one before, the step would be refused, and it is sent once.
        if live.said.issued() != state.osc_tx.issued() {
            return Tick {
                changed: false,
                next: Some(now),
            };
        }
        // Nothing is sent to a renderer that is not known.
        if !state.renderer_known() {
            return Tick {
                changed: false,
                next: Some(pending.until),
            };
        }
        pending.step.clone()
    };
    match step {
        Step::SwitchTo(name) => profiles::send_switch(state, &session, name, false),
        Step::Delete { name, .. } => profiles::send_delete(state, &session, name),
    }
    Tick::idle()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::commands::profiles::{Action, NameEditor, apply};
    use crate::host::commands::tests::state_with_outbox;
    use crate::osc::Control;
    use crate::osc::dispatch::apply_event;
    use crate::osc::parser::OscEvent;
    use crate::osc_contract::{
        CONTROL_PROFILE_CREATE, CONTROL_PROFILE_DELETE, CONTROL_PROFILE_SWITCH,
    };
    use std::sync::Arc;

    fn running_a() -> (SharedState, crate::osc::Outbox) {
        let (state, rx) = state_with_outbox(Arc::new(|| {}));
        announce(&state, "A", &["A", "B"]);
        (state, rx)
    }

    fn announce(state: &SharedState, active: &str, names: &[&str]) {
        apply_event(
            &mut state.inner.lock().unwrap(),
            OscEvent::StateProfiles {
                value: serde_json::json!({ "active": active, "names": names }).to_string(),
            },
        );
    }

    fn create(name: &str) -> Action {
        Action::Submit {
            editor: NameEditor::Create,
            name: name.into(),
        }
    }

    /// Address and first argument of everything sent.
    fn sent(rx: &crate::osc::Outbox) -> Vec<(String, String)> {
        rx.try_iter()
            .map(|control| match control {
                Control::Send { address, args } => match args.first() {
                    Some(rosc::OscType::String(name)) => (address.into_owned(), name.clone()),
                    other => panic!("{address}: {other:?}"),
                },
                other => panic!("{other:?}"),
            })
            .collect()
    }

    /// Sent, it would be dropped, and it is sent once.
    #[test]
    fn a_step_waits_for_the_renderer_to_be_known() {
        use crate::host::commands::tests::announce_nothing;
        let (state, rx) = running_a();
        apply(&state, create("C"));
        rx.try_iter().for_each(drop);
        announce_nothing(&state);
        announce(&state, "A", &["A", "B", "C"]);
        let now = Instant::now();
        assert!(tick(&state, now).next.is_some());
        assert!(sent(&rx).is_empty());
        crate::host::commands::tests::announce(&state);
        tick(&state, now);
        assert_eq!(sent(&rx), [message(CONTROL_PROFILE_SWITCH, "C")]);
    }

    /// The announcement it waits for arrives as the clock's pass has begun:
    /// issued for the profile before, it would be refused, and is sent once.
    #[test]
    fn a_step_is_not_issued_for_the_profile_before_its_announcement() {
        use crate::host::commands::tests::announce_guarding;
        let (state, rx) = state_with_outbox(Arc::new(|| {}));
        announce_guarding(&state, 1, 1);
        apply(&state, create("B"));
        assert_eq!(sent(&rx), [message(CONTROL_PROFILE_CREATE, "B")]);
        let now = Instant::now();
        let created = r#"{"active":"A","names":["A","B"],"generation":2,"instance_epoch":1}"#;
        let again = state.pinned(|| {
            apply_event(
                &mut state.inner.lock().unwrap(),
                OscEvent::StateProfiles {
                    value: created.into(),
                },
            );
            tick(&state, now).next
        });
        assert!(sent(&rx).is_empty());
        assert_eq!(again, Some(now), "in a pass of its own, at once");
        tick(&state, now);
        let step = rx.next().expect("the switch");
        assert_eq!(step.issued, state.osc_tx.issued());
        assert!(tick(&state, now).next.is_none());
    }

    fn message(address: &str, name: &str) -> (String, String) {
        (address.to_owned(), name.to_owned())
    }

    #[test]
    fn a_new_profile_is_switched_to_once_the_renderer_has_it() {
        let (state, rx) = running_a();
        apply(&state, create("C"));
        assert_eq!(sent(&rx), [message(CONTROL_PROFILE_CREATE, "C")]);
        // The renderer says something else first: not yet.
        announce(&state, "A", &["A", "B"]);
        assert!(tick(&state, Instant::now()).next.is_some());
        assert_eq!(sent(&rx), []);

        announce(&state, "A", &["A", "B", "C"]);
        tick(&state, Instant::now());
        assert_eq!(sent(&rx), [message(CONTROL_PROFILE_SWITCH, "C")]);
        // Once.
        tick(&state, Instant::now());
        assert_eq!(sent(&rx), []);
    }

    #[test]
    fn a_profile_is_deleted_once_the_renderer_runs_the_other_one() {
        let (state, rx) = running_a();
        apply(&state, Action::Delete("A".into()));
        assert_eq!(sent(&rx), [message(CONTROL_PROFILE_SWITCH, "B")]);
        tick(&state, Instant::now());
        assert_eq!(sent(&rx), []);

        announce(&state, "B", &["A", "B"]);
        tick(&state, Instant::now());
        assert_eq!(sent(&rx), [message(CONTROL_PROFILE_DELETE, "A")]);
    }

    /// A refused switch is announced as the state it left unchanged.
    #[test]
    fn nothing_is_deleted_when_the_switch_was_refused() {
        let (state, rx) = running_a();
        apply(&state, Action::Delete("A".into()));
        sent(&rx);
        announce(&state, "A", &["A", "B"]);
        let end = tick(&state, Instant::now()).next.expect("a time limit");
        assert!(tick(&state, end).changed);
        assert_eq!(state.read().log.len(), 1, "and the log says so");
        // Too late: B runs because someone else chose it.
        announce(&state, "B", &["A", "B"]);
        tick(&state, end);
        assert_eq!(sent(&rx), []);
    }

    #[test]
    fn another_profile_action_replaces_the_step_that_was_waiting() {
        let (state, rx) = running_a();
        apply(&state, create("C"));
        apply(&state, Action::Switch("B".into()));
        sent(&rx);
        announce(&state, "B", &["A", "B", "C"]);
        tick(&state, Instant::now());
        assert_eq!(sent(&rx), [], "B was chosen last");
    }

    #[test]
    fn a_step_is_not_sent_while_another_renderer_is_being_connected_to() {
        let (state, rx) = running_a();
        apply(&state, Action::Delete("A".into()));
        sent(&rx);
        state.inner.lock().unwrap().queued_connection_request = Some(1);
        announce(&state, "B", &["A", "B"]);
        tick(&state, Instant::now());
        assert_eq!(sent(&rx), []);
        // The connection was not made after all (its name has no address).
        state.inner.lock().unwrap().queued_connection_request = None;
        tick(&state, Instant::now());
        assert_eq!(sent(&rx), [message(CONTROL_PROFILE_DELETE, "A")]);
    }

    /// Late, the switch would drop what was edited since.
    #[test]
    fn a_new_profile_announced_late_is_not_switched_to() {
        let (state, rx) = running_a();
        apply(&state, create("C"));
        sent(&rx);
        announce(&state, "A", &["A", "B", "C"]);
        tick(&state, Instant::now() + SWITCH_PATIENCE);
        tick(&state, Instant::now());
        assert_eq!(sent(&rx), []);
        assert_eq!(state.read().log.len(), 1, "and the log says so");
    }

    #[test]
    fn the_core_clock_sends_the_step() {
        let (state, rx) = running_a();
        apply(&state, create("C"));
        sent(&rx);
        announce(&state, "A", &["A", "B", "C"]);
        super::super::Services::default().tick(&state, Instant::now());
        assert_eq!(sent(&rx), [message(CONTROL_PROFILE_SWITCH, "C")]);
    }

    /// The clock sleeps until the earliest deadline it knew about.
    #[test]
    fn a_waiting_step_wakes_the_clock() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let woken = Arc::new(AtomicUsize::new(0));
        let (state, _rx) = state_with_outbox({
            let woken = woken.clone();
            Arc::new(move || {
                woken.fetch_add(1, Ordering::Relaxed);
            })
        });
        announce(&state, "A", &["A"]);
        apply(&state, create("C"));
        assert_eq!(woken.load(Ordering::Relaxed), 1);
    }
}
