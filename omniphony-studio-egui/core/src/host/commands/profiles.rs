//! Named config profile controls: switch, create, delete and rename.
//!
//! Each command forwards the profile name(s) to the renderer over OSC; the
//! renderer answers with a fresh `/omniphony/state/profiles` broadcast (and,
//! after a switch, the full state bundle plus a topology recompute).

use super::OscControlMsg;
use super::SharedState;
use crate::osc::dispatch::ProfileOp;
use crate::osc_contract;

/// Send a profile operation: drafts of the profile shown end, and fields and
/// actions wait for its answer (`ProfileSettle`). Recorded and queued under
/// the model's lock, so that a state refresh the services' clock queues for
/// the wait is behind it on the control channel, never ahead.
fn asking(state: &SharedState, op: ProfileOp, msg: OscControlMsg, save_first: bool, how: How) {
    {
        let mut live = state.inner.lock().unwrap();
        live.layout_context_generation = live.layout_context_generation.wrapping_add(1);
        let now = std::time::Instant::now();
        match how.then {
            Some(then) => live.profile_settle.asked_then(op, then, now),
            None => live.profile_settle.asked(op, now),
        }
        if save_first {
            live.save_requested = true;
        }
        if let Some(control) = super::control_of(msg) {
            // Queued here and now, also inside a commit's group (whose
            // owner it takes): the order the doc above relies on.
            let issued = how.issued.unwrap_or_else(|| state.osc_tx.issued());
            let _ = state.osc_tx.send_as(issued, control);
        }
    }
    // The services' clock keeps the wait's deadline.
    (state.waker)();
}

/// How a profile operation is sent, when not simply now and alone.
#[derive(Default)]
struct How {
    /// The second half of a two-step action, sent once the renderer has
    /// announced this one done ([`follow_up`]).
    then: Option<ProfileOp>,
    /// The renderer and profile state it is for, when that is not what is
    /// shown at the send: the announcement a second half answers.
    issued: Option<crate::osc::Issued>,
}

/// Whether a two-step action goes one step at a time. A renderer that
/// checks guards (contract revision 12) takes a profile operation only as
/// its bundle's last control, and each one moves the profile generation: a
/// second one sent with the first would carry a guard the first has just
/// made stale. It is sent when the first is announced, guarded for that
/// announcement. An older renderer takes both at once, as before.
///
/// So does one that has not said yet which it is: the first step waits for
/// it to say (`Issued::Unknown`), and both would leave under one guard.
fn one_step_at_a_time(state: &SharedState) -> bool {
    !matches!(state.osc_tx.issued(), crate::osc::Issued::Plain { .. })
}

/// Send the second half of a two-step action: the renderer announced the
/// first done, in a state that `issued` names. For the services' clock.
/// Not sent when a connection is being made: the renderer it was for is
/// being left.
pub(crate) fn follow_up(state: &SharedState, op: ProfileOp, issued: crate::osc::Issued) {
    let _session = state.connection_request.lock().unwrap();
    {
        let mut live = state.inner.lock().unwrap();
        if live.pending_connection_request.is_some() || live.queued_connection_request.is_some() {
            live.push_log(
                "warn",
                "studio",
                "Profile action left half done: the renderer connection was changing",
            );
            return;
        }
    }
    let how = How {
        then: None,
        issued: Some(issued),
    };
    match op {
        ProfileOp::Switch(name) => profile_switch_in_session(state, name, false, how),
        ProfileOp::Delete(name) => profile_delete_in_session(state, name, how),
        // No action ends with a create or a rename.
        ProfileOp::Create(_) | ProfileOp::Rename { .. } => {}
    }
}

/// Switch profiles. The renderer discards the outgoing profile's unsaved
/// edits, unless `save_first`: then it saves them — the Save button — and
/// switches only when the save succeeded (docs/persistence-policy.md).
pub fn control_profile_switch(state: &SharedState, value: String, save_first: bool) {
    let _session = state.connection_request.lock().unwrap();
    profile_switch_in_session(state, value, save_first, How::default());
}

/// The same, for a caller that holds the connection lock.
fn profile_switch_in_session(state: &SharedState, value: String, save_first: bool, how: How) {
    let name = value.trim().to_string();
    if name.is_empty() {
        return;
    }
    let mut args = vec![rosc::OscType::String(name.clone())];
    if save_first {
        args.push(rosc::OscType::String("save".into()));
    }
    asking(
        state,
        ProfileOp::Switch(name),
        OscControlMsg::SendArgs {
            address: osc_contract::CONTROL_PROFILE_SWITCH.to_string(),
            args,
        },
        save_first,
        how,
    );
}

pub fn control_profile_create(state: &SharedState, value: String) {
    let _session = state.connection_request.lock().unwrap();
    profile_create_in_session(state, value, How::default());
}

/// The same, for a caller that holds the connection lock.
fn profile_create_in_session(state: &SharedState, value: String, how: How) {
    let name = value.trim().to_string();
    if name.is_empty() {
        return;
    }
    asking(
        state,
        ProfileOp::Create(name.clone()),
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_PROFILE_CREATE.to_string(),
            value: name,
        },
        false,
        how,
    );
}

pub fn control_profile_delete(state: &SharedState, value: String) {
    let _session = state.connection_request.lock().unwrap();
    profile_delete_in_session(state, value, How::default());
}

/// The same, for a caller that holds the connection lock.
fn profile_delete_in_session(state: &SharedState, value: String, how: How) {
    let name = value.trim().to_string();
    if name.is_empty() {
        return;
    }
    asking(
        state,
        ProfileOp::Delete(name.clone()),
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_PROFILE_DELETE.to_string(),
            value: name,
        },
        false,
        how,
    );
}

pub fn control_profile_rename(state: &SharedState, old: String, new: String) {
    let _session = state.connection_request.lock().unwrap();
    profile_rename_in_session(state, old, new);
}

/// The same, for a caller that holds the connection lock.
fn profile_rename_in_session(state: &SharedState, old: String, new: String) {
    let old = old.trim().to_string();
    let new = new.trim().to_string();
    if old.is_empty() || new.is_empty() {
        return;
    }
    asking(
        state,
        ProfileOp::Rename {
            old: old.clone(),
            new: new.clone(),
        },
        OscControlMsg::SendArgs {
            address: osc_contract::CONTROL_PROFILE_RENAME.to_string(),
            args: vec![rosc::OscType::String(old), rosc::OscType::String(new)],
        },
        false,
        How::default(),
    );
}

/// A small read model that lets any frontend draw profiles without the host.
#[derive(Default)]
pub struct Snapshot {
    pub active: Option<String>,
    pub names: Vec<String>,
    /// A switch is to ask first: the renderer holds unsaved edits, which a
    /// switch would discard, or has not said whether it does
    /// ([`SaveState::Unknown`] is not read as clean).
    pub unsaved: bool,
    /// An action would not be sent now (a connection being made, a profile
    /// operation's answer or a profile's values waited for): what is being
    /// chosen or typed is kept, and confirmed once this is over.
    pub busy: bool,
    /// The session and profile this was read under, in the same look at
    /// the model as the names: what the user opens from this picture (a
    /// name editor, a confirmation) is theirs, whatever is announced
    /// before it is confirmed.
    pub owner: Option<super::layout_io::DraftContext>,
}

impl Snapshot {
    pub fn of(app: &crate::model::app_state::AppState) -> Self {
        Self {
            active: app.active_profile.clone(),
            names: app.profile_names.clone(),
            unsaved: SaveState::of(app) != SaveState::Clean,
            busy: false,
            owner: None,
        }
    }

    /// The read model with the renderer's unsaved state, which needs the
    /// connection as well as the model.
    pub fn read(state: &SharedState) -> Self {
        super::layout_io::DraftContext::read(state, |owner, live| Self {
            busy: live.pending_connection_request.is_some()
                || live.queued_connection_request.is_some()
                || live.profile_settle.waited(),
            owner: Some(owner),
            ..Self::of(&live.app)
        })
    }
}

/// What the renderer said of its unsaved edits, for the profile active now:
/// its `config/saved` flag, which a profile announced with another name
/// clears until that profile's own arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveState {
    Clean,
    Modified,
    /// Not said yet (a profile just announced, a renderer just registered):
    /// a switch asks first, as for [`SaveState::Modified`].
    Unknown,
}

impl SaveState {
    pub fn of(app: &crate::model::app_state::AppState) -> Self {
        match app.config_saved {
            Some(1) => Self::Clean,
            Some(_) => Self::Modified,
            None => Self::Unknown,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NameEditor {
    Create,
    Rename(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// Switch, chosen with no unsaved edit shown: refused at commit unless
    /// the renderer still says it has none ([`SaveState::Clean`]).
    Switch(String),
    /// Switch, discarding the unsaved edits of the outgoing profile, which
    /// the user was asked about.
    DiscardAndSwitch(String),
    /// Save the unsaved edits into the outgoing profile, then switch.
    SaveAndSwitch(String),
    Submit {
        editor: NameEditor,
        name: String,
    },
    /// Delete `delete` after switching to `keep`: the two names the
    /// confirmation showed. The fallback is the one that was confirmed, not
    /// one chosen again from a list that changed since.
    Delete {
        delete: String,
        keep: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum Resolved {
    Switch(String),
    SaveAndSwitch(String),
    CreateAndSwitch(String),
    Rename(String, String),
    SwitchAndDelete { keep: String, delete: String },
}

fn resolve(action: Action, snapshot: &Snapshot) -> Option<Resolved> {
    let exists = |name: &str| snapshot.names.iter().any(|n| n == name);
    match action {
        // Chosen without asking: only while nothing would be lost.
        Action::Switch(name) => {
            (exists(&name) && !snapshot.unsaved).then_some(Resolved::Switch(name))
        }
        Action::DiscardAndSwitch(name) => exists(&name).then_some(Resolved::Switch(name)),
        Action::SaveAndSwitch(name) => exists(&name).then_some(Resolved::SaveAndSwitch(name)),
        Action::Submit { editor, name } => {
            let name = name.trim().to_owned();
            if name.is_empty() {
                return None;
            }
            match editor {
                NameEditor::Create if exists(&name) => Some(Resolved::Switch(name)),
                NameEditor::Create => Some(Resolved::CreateAndSwitch(name)),
                NameEditor::Rename(old) => (snapshot.active.as_deref() == Some(old.as_str())
                    && old != name
                    && !exists(&name))
                .then_some(Resolved::Rename(old, name)),
            }
        }
        Action::Delete { delete, keep } => (delete != keep && exists(&delete) && exists(&keep))
            .then_some(Resolved::SwitchAndDelete { keep, delete }),
    }
}

/// Revalidate against the latest renderer echo, then send in the required
/// order. Do not hold the model lock while sending, or optimistically mutate it.
pub fn apply(state: &SharedState, action: Action) {
    let _session = state.connection_request.lock().unwrap();
    apply_in_session(state, action);
}

/// [`apply`] for an action chosen or typed under `owner` (a name being
/// edited, a confirmation that was open): refused, and nothing sent, when
/// the session or the profile is no longer the one it was made for. The
/// same name can exist on another renderer, so the names alone do not tell.
/// Returns whether it was taken as `owner`'s (the names shown may still make
/// it a no-op, as in [`apply`]).
pub fn apply_for(
    state: &SharedState,
    owner: &super::layout_io::DraftContext,
    action: Action,
) -> bool {
    owner
        .commit(state, || {
            // Profile actions wait for the renderer's values with or
            // without a registration: the save flag a switch checks comes
            // with them (`Snapshot::busy` says the same to the panel).
            let waited = state.inner.lock().unwrap().profile_settle.waited();
            if waited {
                state.inner.lock().unwrap().push_log(
                    "warn",
                    "studio",
                    "Profile action not taken: the renderer's state is still awaited",
                );
            } else {
                apply_in_session(state, action);
            }
            !waited
        })
        .is_some_and(|taken| taken)
}

fn apply_in_session(state: &SharedState, action: Action) {
    let snapshot = Snapshot::of(&state.read().app);
    // Every action that ends in a plain switch (a switch, a create under a
    // name that exists) drops unsaved edits: only the one the user chose
    // knowing that (`DiscardAndSwitch`) goes ahead while the renderer has
    // them, or has not said.
    let discard_chosen = matches!(action, Action::DiscardAndSwitch(_));
    let resolved = resolve(action, &snapshot);
    if let Some(Resolved::Switch(name)) = &resolved
        && snapshot.unsaved
        && !discard_chosen
    {
        let mut live = state.inner.lock().unwrap();
        live.push_log(
            "warn",
            "studio",
            format!(
                "Profile not switched to '{name}': the renderer now has unsaved edits, \
                 or has not said whether it has any"
            ),
        );
        return;
    }
    match resolved {
        Some(Resolved::Switch(name)) => {
            profile_switch_in_session(state, name, false, How::default())
        }
        Some(Resolved::SaveAndSwitch(name)) => {
            profile_switch_in_session(state, name, true, How::default())
        }
        // The new profile is made from what the user hears, unsaved edits
        // included, so switching to it discards nothing.
        Some(Resolved::CreateAndSwitch(name)) => {
            if one_step_at_a_time(state) {
                let then = Some(ProfileOp::Switch(name.clone()));
                profile_create_in_session(state, name, How { then, issued: None });
            } else {
                profile_create_in_session(state, name.clone(), How::default());
                profile_switch_in_session(state, name, false, How::default());
            }
        }
        Some(Resolved::Rename(old, name)) => profile_rename_in_session(state, old, name),
        // The profile being deleted takes its unsaved edits with it; the
        // delete confirmation already asked.
        Some(Resolved::SwitchAndDelete { keep, delete }) => {
            if one_step_at_a_time(state) {
                let then = Some(ProfileOp::Delete(delete));
                profile_switch_in_session(state, keep, false, How { then, issued: None });
            } else {
                profile_switch_in_session(state, keep, false, How::default());
                profile_delete_in_session(state, delete, How::default());
            }
        }
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn snapshot() -> Snapshot {
        Snapshot {
            active: Some("A".into()),
            names: vec!["A".into(), "B".into()],
            ..Default::default()
        }
    }
    fn delete(delete: &str, keep: &str) -> Action {
        Action::Delete {
            delete: delete.into(),
            keep: keep.into(),
        }
    }
    fn submit(editor: NameEditor, name: &str) -> Action {
        Action::Submit {
            editor,
            name: name.into(),
        }
    }
    #[test]
    fn creation_trims_and_switches_an_existing_name() {
        assert_eq!(
            resolve(submit(NameEditor::Create, "  B  "), &snapshot()),
            Some(Resolved::Switch("B".into()))
        );
        assert_eq!(
            resolve(submit(NameEditor::Create, " C "), &snapshot()),
            Some(Resolved::CreateAndSwitch("C".into()))
        );
        assert_eq!(resolve(submit(NameEditor::Create, "  "), &snapshot()), None);
    }
    #[test]
    fn a_stale_rename_cannot_rename_the_new_selection_or_overwrite_a_profile() {
        for name in ["A", "B"] {
            assert_eq!(
                resolve(submit(NameEditor::Rename("A".into()), name), &snapshot()),
                None
            );
        }
        let mut current = snapshot();
        current.active = Some("B".into());
        assert_eq!(
            resolve(submit(NameEditor::Rename("A".into()), "C"), &current),
            None
        );
        assert_eq!(
            resolve(submit(NameEditor::Rename("A".into()), "C"), &snapshot()),
            Some(Resolved::Rename("A".into(), "C".into()))
        );
    }
    #[test]
    fn deletion_revalidates_the_remaining_profiles() {
        let mut current = snapshot();
        assert_eq!(
            resolve(delete("A", "B"), &current),
            Some(Resolved::SwitchAndDelete {
                keep: "B".into(),
                delete: "A".into()
            })
        );
        assert_eq!(resolve(delete("A", "A"), &current), None);
        current.names = vec!["A".into()];
        assert_eq!(resolve(delete("A", "B"), &current), None);
        assert_eq!(resolve(delete("B", "A"), &current), None);
        assert_eq!(resolve(Action::Switch("B".into()), &current), None);
    }

    /// The fallback is the profile the confirmation named: one announced
    /// ahead of it since is not switched to, and the deletion is not made
    /// with another when the one confirmed is gone.
    #[test]
    fn deletion_switches_to_the_confirmed_profile_or_not_at_all() {
        let mut current = snapshot();
        current.names = vec!["A".into(), "AA".into(), "B".into()];
        assert_eq!(
            resolve(delete("A", "B"), &current),
            Some(Resolved::SwitchAndDelete {
                keep: "B".into(),
                delete: "A".into()
            })
        );
        current.names = vec!["A".into(), "AA".into()];
        assert_eq!(resolve(delete("A", "B"), &current), None);
    }

    /// A name typed, or a confirmation given, under one session is not
    /// applied to another, also when the names there make it look valid
    /// (the same active profile name on another renderer).
    #[test]
    fn an_action_made_under_another_session_or_profile_sends_nothing() {
        use crate::host::commands::layout_io::DraftContext;
        let rename = || submit(NameEditor::Rename("A".into()), "C");
        let actions: [fn() -> Action; 4] = [
            || submit(NameEditor::Rename("A".into()), "C"),
            || submit(NameEditor::Create, "C"),
            || delete("A", "B"),
            || Action::Switch("B".into()),
        ];
        for action in actions {
            let (state, rx) =
                crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
            {
                let mut live = state.inner.lock().unwrap();
                live.app.active_profile = Some("A".into());
                live.app.profile_names = vec!["A".into(), "B".into()];
                live.app.config_saved = Some(1);
            }
            let owner = DraftContext::of(&state);
            // Another renderer session, whose active profile is also "A".
            state
                .stats
                .connection_epoch
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            assert!(!apply_for(&state, &owner, action()));
            assert_eq!(rx.try_iter().count(), 0);
            // Made under the session shown, it goes out.
            let owner = DraftContext::of(&state);
            assert!(apply_for(&state, &owner, action()));
            assert!(rx.try_iter().count() > 0);
            // And it ended that context: a second one typed before is stale.
            assert!(!apply_for(&state, &owner, rename()));
        }
    }

    /// A renderer that checks guards takes one profile operation per guard,
    /// and each moves the generation: a two-step action sends its first
    /// step alone, and the second when the first is announced done, guarded
    /// for that announcement. Fields and actions wait throughout. A first
    /// step refused sends no second.
    #[test]
    fn a_two_step_action_goes_one_guarded_step_at_a_time() {
        use crate::osc::dispatch::apply_event;
        use crate::osc::parser::OscEvent;
        use crate::osc::{Control, Issued, Owner};
        let owner = |generation| Owner {
            instance_epoch: 7,
            profile_generation: generation,
        };
        let announce = |state: &SharedState, active: &str, names: &str, generation: i32| {
            let mut live = state.inner.lock().unwrap();
            apply_event(
                &mut live,
                OscEvent::StateProfiles {
                    value: format!(
                        r#"{{"active":"{active}","names":[{names}],"generation":{generation},"instance_epoch":7}}"#
                    ),
                },
            );
            // What the listener does with the model.
            state.stats.issue.set(live.issued, live.session);
        };
        let setup = || {
            let (state, rx) =
                crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
            announce(&state, "A", r#""A","B""#, 3);
            {
                let mut live = state.inner.lock().unwrap();
                live.app.config_saved = Some(1);
                live.profile_settle = Default::default();
            }
            (state, rx)
        };
        let tick = |state: &SharedState| {
            crate::host::services::profile_settle::tick(state, std::time::Instant::now())
        };
        let sent = |rx: &crate::osc::ControlRx| -> Vec<(Issued, String)> {
            std::iter::from_fn(|| rx.try_recv_queued().ok())
                .filter_map(|queued| match queued.control {
                    Control::Send { address, .. } => Some((queued.issued, address)),
                    _ => None,
                })
                .collect()
        };

        // Create "C" and switch to it.
        let (state, rx) = setup();
        apply(
            &state,
            Action::Submit {
                editor: NameEditor::Create,
                name: "C".into(),
            },
        );
        assert_eq!(
            sent(&rx),
            [(
                Issued::Guarded(owner(3)),
                osc_contract::CONTROL_PROFILE_CREATE.to_owned()
            )]
        );
        tick(&state);
        assert!(sent(&rx).is_empty(), "the switch waits for the create");
        assert!(state.inner.lock().unwrap().profile_settle.waited());
        announce(&state, "A", r#""A","B","C""#, 4);
        assert!(state.inner.lock().unwrap().profile_settle.waited());
        // Announced again by another client before the clock runs: the
        // second step is still for the state that showed the first done.
        announce(&state, "A", r#""A","B","C","D""#, 5);
        tick(&state);
        assert_eq!(
            sent(&rx),
            [(
                Issued::Guarded(owner(4)),
                osc_contract::CONTROL_PROFILE_SWITCH.to_owned()
            )]
        );
        tick(&state);
        assert!(sent(&rx).is_empty(), "sent once");

        // Switch to "A" and delete "B", from "B".
        let (state, rx) = setup();
        announce(&state, "B", r#""A","B""#, 3);
        {
            let mut live = state.inner.lock().unwrap();
            live.app.config_saved = Some(1);
            live.profile_settle = Default::default();
        }
        apply(
            &state,
            Action::Delete {
                delete: "B".into(),
                keep: "A".into(),
            },
        );
        assert_eq!(sent(&rx).len(), 1);
        announce(&state, "A", r#""A","B""#, 4);
        tick(&state);
        assert_eq!(
            sent(&rx),
            [(
                Issued::Guarded(owner(4)),
                osc_contract::CONTROL_PROFILE_DELETE.to_owned()
            )]
        );

        // The first step refused as stale: no second, and the wait is
        // taken back to the renderer.
        let (state, rx) = setup();
        apply(
            &state,
            Action::Submit {
                editor: NameEditor::Create,
                name: "C".into(),
            },
        );
        assert_eq!(sent(&rx).len(), 1);
        apply_event(
            &mut state.inner.lock().unwrap(),
            OscEvent::StateControlError {
                address: crate::osc::guard::CONTROL_GUARD.into(),
                code: crate::osc::guard::ERROR_STALE_DESTINATION.into(),
                message: "not applied".into(),
            },
        );
        tick(&state);
        announce(&state, "A", r#""A","B","C""#, 9);
        tick(&state);
        assert!(
            sent(&rx).is_empty(),
            "nothing follows a first step that was refused"
        );

        // An edit in flight under the generation the first step moved is
        // refused after the announcement: that says nothing of the first
        // step, and the second is still sent.
        let (state, rx) = setup();
        apply(
            &state,
            Action::Submit {
                editor: NameEditor::Create,
                name: "C".into(),
            },
        );
        assert_eq!(sent(&rx).len(), 1);
        announce(&state, "A", r#""A","B","C""#, 4);
        apply_event(
            &mut state.inner.lock().unwrap(),
            OscEvent::StateControlError {
                address: crate::osc::guard::CONTROL_GUARD.into(),
                code: crate::osc::guard::ERROR_STALE_DESTINATION.into(),
                message: "not applied".into(),
            },
        );
        tick(&state);
        assert_eq!(
            sent(&rx),
            [(
                Issued::Guarded(owner(4)),
                osc_contract::CONTROL_PROFILE_SWITCH.to_owned()
            )]
        );

        // A connection being made when the second step is due: not sent.
        let (state, rx) = setup();
        apply(
            &state,
            Action::Submit {
                editor: NameEditor::Create,
                name: "C".into(),
            },
        );
        assert_eq!(sent(&rx).len(), 1);
        announce(&state, "A", r#""A","B","C""#, 4);
        state.inner.lock().unwrap().queued_connection_request = Some(1);
        tick(&state);
        assert!(sent(&rx).is_empty());

        // An older renderer: both at once, as before.
        let (state, rx) = setup();
        state.stats.issue.set(Issued::Plain { session: 0 }, 0);
        apply(
            &state,
            Action::Submit {
                editor: NameEditor::Create,
                name: "C".into(),
            },
        );
        assert_eq!(
            sent(&rx),
            [
                (
                    Issued::Plain { session: 0 },
                    osc_contract::CONTROL_PROFILE_CREATE.to_owned()
                ),
                (
                    Issued::Plain { session: 0 },
                    osc_contract::CONTROL_PROFILE_SWITCH.to_owned()
                ),
            ]
        );
    }

    /// "Save and switch" asks the renderer to save before it switches, in one
    /// message, so a failed save cannot be followed by the switch anyway.
    #[test]
    fn save_and_switch_is_one_message_carrying_the_save() {
        let (state, rx) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        {
            let mut live = state.inner.lock().unwrap();
            live.app.active_profile = Some("A".into());
            live.app.profile_names = vec!["A".into(), "B".into()];
            live.app.config_saved = Some(1);
        }
        apply(&state, Action::SaveAndSwitch("B".into()));
        let sent: Vec<_> = rx.try_iter().collect();
        assert_eq!(sent.len(), 1);
        let crate::osc::Control::Send { address, args } = &sent[0] else {
            panic!("{sent:?}");
        };
        assert_eq!(address, osc_contract::CONTROL_PROFILE_SWITCH);
        assert_eq!(
            args,
            &vec![
                rosc::OscType::String("B".into()),
                rosc::OscType::String("save".into())
            ]
        );
        assert!(state.inner.lock().unwrap().save_requested);

        apply(&state, Action::Switch("B".into()));
        let crate::osc::Control::Send { args, .. } = rx.try_recv().unwrap() else {
            panic!();
        };
        assert_eq!(args, vec![rosc::OscType::String("B".into())]);
    }

    /// A switch the user was not asked about goes out only while the
    /// renderer says nothing would be lost: unsaved edits, or a flag not said
    /// yet (a profile just announced clears the one of before), refuse it at
    /// commit, and the panel asks first for both. The answer to that
    /// question (save, or discard) goes out whatever the flag.
    #[test]
    fn a_switch_not_asked_about_needs_the_renderer_to_say_nothing_is_lost() {
        use crate::osc::dispatch::apply_event;
        use crate::osc::parser::OscEvent;
        for (flag, expected) in [
            (Some(1), SaveState::Clean),
            (Some(0), SaveState::Modified),
            (None, SaveState::Unknown),
        ] {
            let (state, rx) =
                crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
            {
                let mut live = state.inner.lock().unwrap();
                live.app.active_profile = Some("A".into());
                live.app.profile_names = vec!["A".into(), "B".into()];
                live.app.config_saved = flag;
                assert_eq!(SaveState::of(&live.app), expected);
            }
            let clean = expected == SaveState::Clean;
            assert_eq!(Snapshot::read(&state).unsaved, !clean);
            // Creating under a name that exists is a switch: the same rule.
            apply(
                &state,
                Action::Submit {
                    editor: NameEditor::Create,
                    name: "B".into(),
                },
            );
            assert_eq!(rx.try_iter().count(), usize::from(clean), "{expected:?}");
            if clean {
                state.inner.lock().unwrap().app.active_profile = Some("A".into());
            }
            apply(&state, Action::Switch("B".into()));
            assert_eq!(rx.try_iter().count(), usize::from(clean), "{expected:?}");
            if !clean {
                assert!(
                    state
                        .read()
                        .log
                        .iter()
                        .any(|line| line.message.starts_with("Profile not switched to 'B'")),
                    "{expected:?}"
                );
                apply(&state, Action::DiscardAndSwitch("B".into()));
                assert_eq!(rx.try_iter().count(), 1, "{expected:?}");
            }
        }
        // The flag is the active profile's: another one announced makes it
        // unknown until its own arrives; the same one announced again does
        // not.
        let state = crate::host::commands::tests::state();
        let announce = |active: &str| {
            apply_event(
                &mut state.inner.lock().unwrap(),
                OscEvent::StateProfiles {
                    value: format!(r#"{{"active":"{active}","names":["A","B"]}}"#),
                },
            );
        };
        announce("A");
        apply_event(
            &mut state.inner.lock().unwrap(),
            OscEvent::StateConfigSaved { saved: true },
        );
        announce("A");
        assert_eq!(SaveState::of(&state.read().app), SaveState::Clean);
        announce("B");
        assert_eq!(SaveState::of(&state.read().app), SaveState::Unknown);
        apply_event(
            &mut state.inner.lock().unwrap(),
            OscEvent::StateConfigSaved { saved: false },
        );
        assert_eq!(SaveState::of(&state.read().app), SaveState::Modified);
    }
}
