//! Named config profile controls: switch, create, delete and rename.
//!
//! Each command forwards the profile name(s) to the renderer over OSC; the
//! renderer answers with a fresh `/omniphony/state/profiles` broadcast (and,
//! after a switch, the full state bundle plus a topology recompute).

use super::OscControlMsg;
use super::{SharedState, send_control};
use crate::osc::dispatch::ProfileOp;
use crate::osc_contract;

/// Switch profiles. The renderer discards the outgoing profile's unsaved
/// edits, unless `save_first`: then it saves them — the Save button — and
/// switches only when the save succeeded (docs/persistence-policy.md).
pub fn control_profile_switch(state: &SharedState, value: String, save_first: bool) {
    let _session = state.connection_request.lock().unwrap();
    profile_switch_in_session(state, value, save_first);
}

/// The same, for a caller that holds the connection lock.
fn profile_switch_in_session(state: &SharedState, value: String, save_first: bool) {
    let name = value.trim().to_string();
    if name.is_empty() {
        return;
    }
    {
        let mut live = state.inner.lock().unwrap();
        live.layout_context_generation = live.layout_context_generation.wrapping_add(1);
        live.profile_settle
            .asked(ProfileOp::Switch(name.clone()), std::time::Instant::now());
        if save_first {
            live.save_requested = true;
        }
    }
    let mut args = vec![rosc::OscType::String(name)];
    if save_first {
        args.push(rosc::OscType::String("save".into()));
    }
    // The services' clock takes the wait just started back to the renderer
    // if it lasts.
    (state.waker)();
    send_control(
        &state.osc_tx,
        OscControlMsg::SendArgs {
            address: osc_contract::CONTROL_PROFILE_SWITCH.to_string(),
            args,
        },
    );
}

pub fn control_profile_create(state: &SharedState, value: String) {
    let _session = state.connection_request.lock().unwrap();
    profile_create_in_session(state, value);
}

/// The same, for a caller that holds the connection lock.
fn profile_create_in_session(state: &SharedState, value: String) {
    let name = value.trim().to_string();
    if name.is_empty() {
        return;
    }
    {
        let mut live = state.inner.lock().unwrap();
        live.layout_context_generation = live.layout_context_generation.wrapping_add(1);
        live.profile_settle
            .asked(ProfileOp::Create(name.clone()), std::time::Instant::now());
    }
    // The services' clock takes the wait just started back to the renderer
    // if it lasts.
    (state.waker)();
    send_control(
        &state.osc_tx,
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_PROFILE_CREATE.to_string(),
            value: name,
        },
    );
}

pub fn control_profile_delete(state: &SharedState, value: String) {
    let _session = state.connection_request.lock().unwrap();
    profile_delete_in_session(state, value);
}

/// The same, for a caller that holds the connection lock.
fn profile_delete_in_session(state: &SharedState, value: String) {
    let name = value.trim().to_string();
    if name.is_empty() {
        return;
    }
    {
        let mut live = state.inner.lock().unwrap();
        live.layout_context_generation = live.layout_context_generation.wrapping_add(1);
        live.profile_settle
            .asked(ProfileOp::Delete(name.clone()), std::time::Instant::now());
    }
    // The services' clock takes the wait just started back to the renderer
    // if it lasts.
    (state.waker)();
    send_control(
        &state.osc_tx,
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_PROFILE_DELETE.to_string(),
            value: name,
        },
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
    {
        let mut live = state.inner.lock().unwrap();
        live.layout_context_generation = live.layout_context_generation.wrapping_add(1);
        live.profile_settle.asked(
            ProfileOp::Rename {
                old: old.clone(),
                new: new.clone(),
            },
            std::time::Instant::now(),
        );
    }
    // The services' clock takes the wait just started back to the renderer
    // if it lasts.
    (state.waker)();
    send_control(
        &state.osc_tx,
        OscControlMsg::SendArgs {
            address: osc_contract::CONTROL_PROFILE_RENAME.to_string(),
            args: vec![rosc::OscType::String(old), rosc::OscType::String(new)],
        },
    );
}

/// A small read model that lets any frontend draw profiles without the host.
#[derive(Default)]
pub struct Snapshot {
    pub active: Option<String>,
    pub names: Vec<String>,
    /// The renderer holds unsaved edits, which a switch would discard.
    pub unsaved: bool,
    /// An action would not be sent now (a connection being made, an
    /// operation on the profiles not answered yet): what is being chosen
    /// or typed is kept, and confirmed once this is over.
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
            unsaved: false,
            busy: false,
            owner: None,
        }
    }

    /// The read model with the renderer's unsaved state, which needs the
    /// connection as well as the model.
    pub fn read(state: &SharedState) -> Self {
        let unsaved = super::engine::has_unsaved_edits(state);
        super::layout_io::DraftContext::read(state, |owner, live| Self {
            unsaved,
            busy: live.pending_connection_request.is_some()
                || live.queued_connection_request.is_some()
                || live.profile_settle.operations_waited(),
            owner: Some(owner),
            ..Self::of(&live.app)
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NameEditor {
    Create,
    Rename(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// Switch, discarding any unsaved edit of the outgoing profile.
    Switch(String),
    /// Save the unsaved edits into the outgoing profile, then switch.
    SaveAndSwitch(String),
    Submit {
        editor: NameEditor,
        name: String,
    },
    Delete(String),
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
        Action::Switch(name) => exists(&name).then_some(Resolved::Switch(name)),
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
        Action::Delete(delete) => {
            if !exists(&delete) {
                return None;
            }
            let keep = snapshot.names.iter().find(|n| *n != &delete)?.clone();
            Some(Resolved::SwitchAndDelete { keep, delete })
        }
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
        .commit_action(state, || apply_in_session(state, action))
        .is_some()
}

fn apply_in_session(state: &SharedState, action: Action) {
    let resolved = resolve(action, &Snapshot::of(&state.read().app));
    match resolved {
        Some(Resolved::Switch(name)) => profile_switch_in_session(state, name, false),
        Some(Resolved::SaveAndSwitch(name)) => profile_switch_in_session(state, name, true),
        // The new profile is made from what the user hears, unsaved edits
        // included, so switching to it discards nothing.
        Some(Resolved::CreateAndSwitch(name)) => {
            profile_create_in_session(state, name.clone());
            // The second of a pair is bound to the first, not to the
            // destination: the answer to the first can move that before
            // this one is sent, and it names its target itself.
            let _unbound = crate::osc::CommitScope::none();
            profile_switch_in_session(state, name, false);
        }
        Some(Resolved::Rename(old, name)) => profile_rename_in_session(state, old, name),
        // The profile being deleted takes its unsaved edits with it; the
        // delete confirmation already asked.
        Some(Resolved::SwitchAndDelete { keep, delete }) => {
            profile_switch_in_session(state, keep, false);
            let _unbound = crate::osc::CommitScope::none();
            profile_delete_in_session(state, delete);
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
            resolve(Action::Delete("A".into()), &current),
            Some(Resolved::SwitchAndDelete {
                keep: "B".into(),
                delete: "A".into()
            })
        );
        current.names = vec!["A".into()];
        assert_eq!(resolve(Action::Delete("A".into()), &current), None);
        assert_eq!(resolve(Action::Delete("B".into()), &current), None);
        assert_eq!(resolve(Action::Switch("B".into()), &current), None);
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
            || Action::Delete("A".into()),
            || Action::Switch("B".into()),
        ];
        for action in actions {
            let (state, rx) =
                crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
            {
                let mut live = state.inner.lock().unwrap();
                live.app.active_profile = Some("A".into());
                live.app.profile_names = vec!["A".into(), "B".into()];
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

    /// With a switch asked and not answered, the profile shown is not the
    /// one the renderer will be on when it gets to the next message: a
    /// create ("a copy of the current one"), a rename or a delete chosen on
    /// what is shown sends nothing. Once the switch is answered, what is
    /// chosen for the profile announced goes out, before its values come
    /// and after.
    #[test]
    fn an_action_waits_for_the_answer_to_the_switch_before_it() {
        use crate::host::commands::layout_io::DraftContext;
        use crate::osc::{dispatch::apply_event, parser::OscEvent};
        let (state, rx) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        let announce = |active: &str| {
            let value = format!(r#"{{"active":"{active}","names":["A","B"]}}"#);
            apply_event(
                &mut state.inner.lock().unwrap(),
                OscEvent::StateProfiles { value },
            );
        };
        announce("A");
        apply_event(
            &mut state.inner.lock().unwrap(),
            OscEvent::StateSnapshotComplete,
        );
        control_profile_switch(&state, "B".into(), false);
        assert_eq!(rx.try_iter().count(), 1);
        let shown = DraftContext::of(&state);
        for action in [
            submit(NameEditor::Create, "Copy of A"),
            submit(NameEditor::Rename("A".into()), "C"),
            Action::Delete("A".into()),
        ] {
            assert!(!apply_for(&state, &shown, action));
        }
        // A snapshot repeating A is no answer.
        announce("A");
        assert!(!apply_for(
            &state,
            &shown,
            submit(NameEditor::Create, "Copy of A")
        ));
        assert_eq!(rx.try_iter().count(), 0);

        announce("B");
        let chosen = DraftContext::of(&state);
        apply_event(
            &mut state.inner.lock().unwrap(),
            OscEvent::StateSnapshotComplete,
        );
        // B's own values arriving did not end what was chosen for B.
        assert!(apply_for(
            &state,
            &chosen,
            submit(NameEditor::Rename("B".into()), "C")
        ));
        assert_eq!(rx.try_iter().count(), 1);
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
        }
        apply(&state, Action::SaveAndSwitch("B".into()));
        let sent: Vec<_> = rx.try_iter().collect();
        assert_eq!(sent.len(), 1);
        let crate::osc::Control::Send { address, args, .. } = &sent[0] else {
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
}
