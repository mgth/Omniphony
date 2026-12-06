//! Named config profile controls: switch, create, delete and rename.
//!
//! Each command forwards the profile name(s) to the renderer over OSC; the
//! renderer answers with a fresh `/omniphony/state/profiles` broadcast (and,
//! after a switch, the full state bundle plus a topology recompute).

use super::OscControlMsg;
use super::{SharedState, send_control};
use crate::osc::dispatch::ProfileOp;
use crate::osc_contract;

/// Send a profile operation: drafts of the profile shown end, and fields and
/// actions wait for its answer (`ProfileSettle`). Recorded and queued under
/// the model's lock, so that a state refresh the services' clock queues for
/// the wait is behind it on the control channel, never ahead.
fn asking(state: &SharedState, op: ProfileOp, msg: OscControlMsg, save_first: bool) {
    {
        let mut live = state.inner.lock().unwrap();
        live.layout_context_generation = live.layout_context_generation.wrapping_add(1);
        live.profile_settle.asked(op, std::time::Instant::now());
        if save_first {
            live.save_requested = true;
        }
        send_control(&state.osc_tx, msg);
    }
    // The services' clock keeps the wait's deadline.
    (state.waker)();
}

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
    asking(
        state,
        ProfileOp::Create(name.clone()),
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_PROFILE_CREATE.to_string(),
            value: name,
        },
        false,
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
    asking(
        state,
        ProfileOp::Delete(name.clone()),
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_PROFILE_DELETE.to_string(),
            value: name,
        },
        false,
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
        Some(Resolved::Switch(name)) => profile_switch_in_session(state, name, false),
        Some(Resolved::SaveAndSwitch(name)) => profile_switch_in_session(state, name, true),
        // The new profile is made from what the user hears, unsaved edits
        // included, so switching to it discards nothing.
        Some(Resolved::CreateAndSwitch(name)) => {
            profile_create_in_session(state, name.clone());
            profile_switch_in_session(state, name, false);
        }
        Some(Resolved::Rename(old, name)) => profile_rename_in_session(state, old, name),
        // The profile being deleted takes its unsaved edits with it; the
        // delete confirmation already asked.
        Some(Resolved::SwitchAndDelete { keep, delete }) => {
            profile_switch_in_session(state, keep, false);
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
