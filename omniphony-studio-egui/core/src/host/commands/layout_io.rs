//! Layout selection and import/export, and what the file dialogs need from the
//! core: where they start, what they remember, the names they propose. The
//! dialogs themselves are UI (`ui::file_dialogs`).
//!
//! Unlike most command modules these touch the shared [`AppState`] layout list
//! and the local filesystem rather than only forwarding over OSC.
//!
//! [`AppState`]: crate::model::app_state::AppState

use super::HostPaths;

use super::SharedState;
use crate::model::layouts::{self, Layout};
use std::path::Path;

pub fn select_layout(state: &SharedState, key: String) -> bool {
    let mut s = state.inner.lock().unwrap();
    let exists = s.layouts.iter().any(|l| l.key == key);
    if exists {
        s.selected_layout_key = Some(key);
    }
    exists
}

pub fn import_layout_from_path(
    state: &SharedState,
    path: String,
) -> Result<serde_json::Value, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("empty layout path".to_string());
    }
    let mut layout = layouts::load_layout_file(Path::new(trimmed))
        .ok_or_else(|| "failed to parse layout file".to_string())?;

    let mut s = state.inner.lock().unwrap();
    let base_key = layout.key.clone();
    let mut suffix = 1usize;
    while s.layouts.iter().any(|l| l.key == layout.key) {
        layout.key = format!("{base_key}-{}", suffix);
        suffix += 1;
    }
    s.selected_layout_key = Some(layout.key.clone());
    s.layouts.push(layout);
    s.layouts
        .sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

    Ok(serde_json::json!({
        "layouts": s.layouts,
        "selectedLayoutKey": s.selected_layout_key
    }))
}

/// The renderer session and profile that text being typed belongs to: a draft
/// typed under one is never committed to another. A connection asked for, a
/// session that changed (a reconnection included) and a profile operation
/// each end it, and so does, for text typed over a field's value, the
/// arrival of the values of a profile just announced; echoes and ordinary
/// snapshots do not. Unlike a [`SessionToken`], one taken while a connection
/// is pending is usable: text can be typed then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftContext {
    request: u64,
    epoch: u64,
    context_generation: u64,
    /// The values the fields showed (`Live::values_generation`): text typed
    /// over the values of the profile of before is not for the one whose
    /// values then arrive. Not part of the identity an action on the
    /// profiles is checked against.
    values_generation: u64,
    profile: Option<String>,
}
impl DraftContext {
    pub fn of(state: &SharedState) -> Self {
        Self::read(state, |context, _| context)
    }

    /// A context of no session, the `n`th: equal to itself only and current
    /// nowhere. For a frontend's tests, which have no host to take one of.
    #[doc(hidden)]
    pub fn detached(n: u64) -> Self {
        Self {
            request: u64::MAX - n,
            epoch: u64::MAX,
            context_generation: u64::MAX,
            values_generation: u64::MAX,
            profile: None,
        }
    }

    /// The context, and whatever `read` takes from the model in the same
    /// look at it: a picture drawn from the one is owned by the other.
    pub(crate) fn read<R>(
        state: &SharedState,
        read: impl FnOnce(Self, &crate::osc::dispatch::Live) -> R,
    ) -> R {
        let request = *state.connection_request.lock().unwrap();
        let live = state.inner.lock().unwrap();
        let context = Self {
            request,
            epoch: state
                .stats
                .connection_epoch
                .load(std::sync::atomic::Ordering::Relaxed),
            context_generation: live.layout_context_generation,
            values_generation: live.values_generation,
            profile: live.app.active_profile.clone(),
        };
        read(context, &live)
    }

    /// Commit what was typed under it: `work` (the model writes and the
    /// commands of the commit) runs only if the session and profile are
    /// still the ones it was typed for, and no connection is being made.
    /// Nothing can change them from the validation to the last command
    /// `work` queues: the connection lock keeps a DNS worker from queuing a
    /// reconnect, the listener's gate keeps a renderer message (another
    /// profile, another session) from being applied. `work` must not ask for
    /// anything that takes the connection lock itself, which is not
    /// reentrant: a connection, a profile operation (`profiles::apply_for`
    /// is the way for those), or taking or checking a context or a
    /// [`SessionToken`].
    ///
    /// Refused too between a profile operation asked here and the
    /// renderer's answer, and between the announcement of another profile
    /// (or a connection made anew) and the whole snapshot of its values:
    /// the fields show the profile of before meanwhile (`ProfileSettle`).
    /// A refusal is said in the log.
    ///
    /// The commands `work` queues are sent by the listener, which applies
    /// what it has received first: each carries the destination it was
    /// validated for and is dropped at the send if an announcement moved it
    /// in between (`Control::Send::destination`).
    ///
    /// What neither can see is a change another client asked for that the
    /// renderer has made and whose announcement has not reached this
    /// machine: the protocol names no profile in a command, so the
    /// renderer cannot refuse it.
    pub fn commit<R>(&self, state: &SharedState, work: impl FnOnce() -> R) -> Option<R> {
        self.commit_checked(state, true, work)
    }

    /// [`commit`](Self::commit) for an action on the profiles themselves (a
    /// switch, a name) or bound to the session and profile only (a document
    /// of the renderer's): it does not depend on the values shown, so it is
    /// neither held back while those of a profile just announced are
    /// awaited nor ended by their arrival. It is held back like any commit
    /// while a profile operation asked here is not answered: the renderer
    /// would run it after that operation, on another profile than the one
    /// shown (a copy of "the current profile" made of the next one).
    pub(crate) fn commit_action<R>(
        &self,
        state: &SharedState,
        work: impl FnOnce() -> R,
    ) -> Option<R> {
        self.commit_checked(state, false, work)
    }

    fn commit_checked<R>(
        &self,
        state: &SharedState,
        values_shown: bool,
        work: impl FnOnce() -> R,
    ) -> Option<R> {
        let request = state.connection_request.lock().unwrap();
        let _applying = state.stats.apply_gate.lock().unwrap();
        let destination = {
            let mut live = state.inner.lock().unwrap();
            if live.pending_connection_request.is_some()
                || live.queued_connection_request.is_some()
                || live.profile_settle.operations_waited()
                || (values_shown
                    && (live.profile_settle.values_awaited()
                        || live.values_generation != self.values_generation))
                || *request != self.request
                || state
                    .stats
                    .connection_epoch
                    .load(std::sync::atomic::Ordering::Relaxed)
                    != self.epoch
                || live.layout_context_generation != self.context_generation
                || live.app.active_profile != self.profile
            {
                // The field already went back to the renderer's value: say
                // why what was typed is not there.
                live.push_log(
                    "warn",
                    "studio",
                    "Edit not applied: the renderer connection or profile was changing",
                );
                return None;
            }
            live.destination_generation
        };
        // The gate holds until `work` has queued its commands; the
        // listener can still have received another profile's announcement
        // and apply it before it drains them, so each carries what it was
        // validated for and is dropped there if that moved.
        let _commit = crate::osc::CommitScope::enter(destination);
        Some(work())
    }

    /// Whether drafts typed under it still belong to the session and profile
    /// shown, and to the values shown (no allocation: asked every frame).
    pub fn is_current(&self, state: &SharedState) -> bool {
        self.still(state, true)
    }

    /// Whether the session and the profile are still the ones it was taken
    /// under, whatever became of the values shown: what was chosen for the
    /// profile itself (a name being typed, a confirmation) lives as long.
    pub fn identity_is_current(&self, state: &SharedState) -> bool {
        self.still(state, false)
    }

    fn still(&self, state: &SharedState, values: bool) -> bool {
        let request = state.connection_request.lock().unwrap();
        let live = state.inner.lock().unwrap();
        *request == self.request
            && state
                .stats
                .connection_epoch
                .load(std::sync::atomic::Ordering::Relaxed)
                == self.epoch
            && live.layout_context_generation == self.context_generation
            && (!values || live.values_generation == self.values_generation)
            && live.app.active_profile == self.profile
    }

    /// Whether a field's text could be committed now: no connection being
    /// made, no profile operation unanswered, the values shown being those
    /// of the profile shown. A field that cannot be committed is not to be
    /// typed into (no allocation and no clock: asked every frame; a wait
    /// that lasts is taken back to the renderer by
    /// `services::profile_settle`, and ends with its snapshot).
    pub fn fields_settled(state: &SharedState) -> bool {
        let live = state.inner.lock().unwrap();
        live.pending_connection_request.is_none()
            && live.queued_connection_request.is_none()
            && !live.profile_settle.waited()
    }

    /// Whether an action on the profiles could be sent now: the same, less
    /// the values, which an action does not depend on.
    pub fn actions_settled(state: &SharedState) -> bool {
        let live = state.inner.lock().unwrap();
        live.pending_connection_request.is_none()
            && live.queued_connection_request.is_none()
            && !live.profile_settle.operations_waited()
    }
}

/// Run `work` for something bound to the session and profile `owner` was
/// taken under and not to a field's value (a document of the renderer's
/// being saved): refused when either changed, while a connection is being
/// made, and while a profile operation asked here is unanswered. The rules
/// of [`DraftContext::commit`] about what `work` may do apply. Returns
/// whether it ran.
pub fn commit_for_profile(state: &SharedState, owner: &DraftContext, work: impl FnOnce()) -> bool {
    owner.commit_action(state, work).is_some()
}

/// Identity captured when the user starts choosing a layout. A late file read
/// must not replace a different renderer session or profile.
#[derive(Debug)]
pub struct SessionToken {
    eligible: bool,
    request: u64,
    epoch: u64,
    context_generation: u64,
    /// For a choice made from the values shown (a row of a list, a speaker
    /// by its place): the `Live::values_generation` it was made under.
    values_generation: Option<u64>,
    profile: Option<String>,
}
impl SessionToken {
    pub fn new(state: &SharedState) -> Self {
        Self::taken(state, false)
    }

    /// A token for a choice that is about the values shown, not only the
    /// session and profile: which speaker of the layout a file is for, the
    /// list a path is appended to. Not usable when taken while the values
    /// of the profile shown are still awaited (what is shown is the profile
    /// of before's), and ended by their arrival.
    pub fn for_values(state: &SharedState) -> Self {
        Self::taken(state, true)
    }

    fn taken(state: &SharedState, values: bool) -> Self {
        let request = *state.connection_request.lock().unwrap();
        let live = state.inner.lock().unwrap();
        Self {
            eligible: live.pending_connection_request.is_none()
                && live.queued_connection_request.is_none()
                && !(values && live.profile_settle.values_awaited()),
            values_generation: values.then_some(live.values_generation),
            request,
            epoch: state
                .stats
                .connection_epoch
                .load(std::sync::atomic::Ordering::Relaxed),
            profile: live.app.active_profile.clone(),
            context_generation: live.layout_context_generation,
        }
    }

    /// Whether a delayed UI choice still belongs to this renderer/profile.
    /// Commands revalidate on the application thread before queuing their work.
    pub fn is_current(&self, state: &SharedState) -> bool {
        let request = state.connection_request.lock().unwrap();
        let live = state.inner.lock().unwrap();
        self.eligible
            && live.pending_connection_request.is_none()
            && live.queued_connection_request.is_none()
            && *request == self.request
            && state
                .stats
                .connection_epoch
                .load(std::sync::atomic::Ordering::Relaxed)
                == self.epoch
            && live.layout_context_generation == self.context_generation
            && self.values_still(&live)
            && live.app.active_profile == self.profile
    }

    /// Whether the choice can be made at all: not while a connection is
    /// being made, nor, for one made from the values shown, while those of
    /// the profile shown are awaited. Asked before a dialog is opened.
    pub fn usable(&self) -> bool {
        self.eligible
    }

    /// The values the choice was made from are still the ones shown.
    fn values_still(&self, live: &crate::osc::dispatch::Live) -> bool {
        self.values_generation.is_none_or(|generation| {
            generation == live.values_generation && !live.profile_settle.values_awaited()
        })
    }

    /// Keep validation and queuing a session-bound action in one connection
    /// critical section. In particular a DNS worker cannot enqueue Reconnect
    /// between a successful validation and the caller's control message.
    ///
    /// The listener's gate is held as well, as for a draft commit: a
    /// renderer message announcing another profile or session is not
    /// applied between the validation and the caller's last command.
    pub fn with_current<R>(&self, state: &SharedState, work: impl FnOnce() -> R) -> Option<R> {
        let request = state.connection_request.lock().unwrap();
        let _applying = state.stats.apply_gate.lock().unwrap();
        let destination = {
            let live = state.inner.lock().unwrap();
            if !self.eligible
                || live.pending_connection_request.is_some()
                || live.queued_connection_request.is_some()
                // A profile operation asked here and not answered: the
                // renderer would run this after it, on another profile.
                || live.profile_settle.operations_waited()
                || !self.values_still(&live)
                || *request != self.request
                || state
                    .stats
                    .connection_epoch
                    .load(std::sync::atomic::Ordering::Relaxed)
                    != self.epoch
                || live.layout_context_generation != self.context_generation
                || live.app.active_profile != self.profile
            {
                return None;
            }
            live.destination_generation
        };
        let _commit = crate::osc::CommitScope::enter(destination);
        Some(work())
    }

    pub fn with_local_target<R>(&self, state: &SharedState, work: impl FnOnce() -> R) -> Option<R> {
        self.with_current(state, || {
            let local = state
                .stats
                .target
                .lock()
                .unwrap()
                .is_some_and(|target| target.ip().is_loopback());
            if local { Some(work()) } else { None }
        })
        .flatten()
    }

    /// Runs on the application thread after the worker returns. Filesystem
    /// access is already finished; only validation/model/ordered commands remain.
    pub fn apply(self, state: &SharedState, mut layout: Layout) -> Result<(), String> {
        let request = state.connection_request.lock().unwrap();
        let _applying = state.stats.apply_gate.lock().unwrap();
        let mut live = state.inner.lock().unwrap();
        if !self.eligible
            || live.pending_connection_request.is_some()
            || live.queued_connection_request.is_some()
            || live.profile_settle.operations_waited()
            || *request != self.request
            || state
                .stats
                .connection_epoch
                .load(std::sync::atomic::Ordering::Relaxed)
                != self.epoch
            || live.layout_context_generation != self.context_generation
            || live.app.active_profile != self.profile
        {
            return Err("Layout import discarded: renderer session or profile changed".into());
        }
        if live.app.speakers_read_only() {
            return Err(
                "Layout import refused: the speakers are frozen or come from the BRIR set".into(),
            );
        }
        let payload = replace_layout_payload(&layout);
        let base = layout.key.clone();
        let mut suffix = 1usize;
        while live.app.layouts.iter().any(|item| item.key == layout.key) {
            layout.key = format!("{base}-{suffix}");
            suffix += 1;
        }
        live.app.selected_layout_key = Some(layout.key.clone());
        live.app.layouts.push(layout);
        live.app
            .layouts
            .sort_by_cached_key(|item| item.name.to_lowercase());
        let _commit = crate::osc::CommitScope::enter(live.destination_generation);
        drop(live);
        // Keep the connection-intent lock until both commands are queued, so
        // a concurrent reconnect cannot split the replacement and its apply.
        super::speakers::apply_layout_document(state, payload);
        Ok(())
    }
}

pub fn prepare_import(
    state: &std::sync::Arc<SharedState>,
    presets: bool,
) -> std::sync::mpsc::Receiver<Option<std::path::PathBuf>> {
    let host = state.clone();
    crate::host::services::jobs::run(state, move || {
        if presets {
            presets_dir(&host.paths)
        } else {
            import_start_dir(&host.paths, &host)
        }
    })
}

pub fn read_import(
    state: &std::sync::Arc<SharedState>,
    path: std::path::PathBuf,
    remember: bool,
) -> std::sync::mpsc::Receiver<Result<Layout, String>> {
    let host = state.clone();
    crate::host::services::jobs::run(state, move || {
        let layout = layouts::load_layout_file(&path)
            .ok_or_else(|| "failed to parse layout file".to_string())?;
        if remember && let Some(parent) = path.parent() {
            remember_import_dir(&host, parent);
        }
        Ok(layout)
    })
}

pub fn write_export(
    state: &std::sync::Arc<SharedState>,
    path: std::path::PathBuf,
    mut layout: Layout,
) -> std::sync::mpsc::Receiver<Result<(), String>> {
    crate::host::services::jobs::run(state, move || {
        for speaker in &mut layout.speakers {
            layouts::normalize_for_export(speaker);
        }
        layouts::save_layout_file(&path, &layout)
    })
}

pub fn selected_layout(state: &SharedState) -> Option<Layout> {
    let live = state.inner.lock().unwrap();
    live.app
        .layouts
        .iter()
        .find(|layout| Some(&layout.key) == live.app.selected_layout_key.as_ref())
        .cloned()
}

/// Directory the import picker should open in: the user's last import dir if
/// known, otherwise the presets (so a first-time user lands right on them).
pub fn import_start_dir(app: &HostPaths, state: &SharedState) -> Option<std::path::PathBuf> {
    if let Some(dir) = state.config.snapshot().last_layout_import_dir {
        let p = std::path::PathBuf::from(dir);
        if p.is_dir() {
            return Some(p);
        }
    }
    presets_dir(app)
}

/// Where the "Presets" picker always opens: the directory this run read its
/// preset layouts from, else the shipped `layouts/` when only the resources
/// are known. A checkout build has no resources, only the checkout's copy;
/// looking for the shipped one alone sent its picker to the desktop. `None`
/// when neither exists, and the picker opens wherever the platform puts it.
///
/// Absolute: a `--layouts-dir` given relative to the working directory is
/// read fine, but the picker may run in another process (the XDG portal)
/// that does not share that directory.
pub fn presets_dir(app: &HostPaths) -> Option<std::path::PathBuf> {
    app.layouts_dir
        .iter()
        .cloned()
        .chain(app.resource_dir.iter().map(|dir| dir.join("layouts")))
        .find(|dir| dir.is_dir())
        .map(|dir| std::path::absolute(&dir).unwrap_or(dir))
}

/// Remember where the user imported from, for the next import.
pub fn remember_import_dir(state: &SharedState, dir: &Path) {
    if let Err(error) = state
        .config
        .update(|cfg| cfg.last_layout_import_dir = Some(dir.to_string_lossy().to_string()))
    {
        log::warn!("[osc] {error}");
    }
}

/// The file name a layout export dialog proposes: the suggestion with a
/// layout extension, `.yaml` when it has none, or `layout.yaml`.
pub fn layout_export_file_name(suggested_name: Option<String>) -> String {
    suggested_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let lowered = s.to_ascii_lowercase();
            if lowered.ends_with(".yaml") || lowered.ends_with(".yml") || lowered.ends_with(".json")
            {
                s.to_string()
            } else {
                format!("{s}.yaml")
            }
        })
        .unwrap_or_else(|| "layout.yaml".to_string())
}

/// The file name an evaluation-artifact export dialog proposes.
pub fn evaluation_export_file_name(suggested_name: Option<String>) -> String {
    suggested_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let lowered = s.to_ascii_lowercase();
            if lowered.ends_with(".oevl") {
                s.to_string()
            } else {
                format!("{s}.oevl")
            }
        })
        .unwrap_or_else(|| "evaluation.oevl".to_string())
}

pub fn export_layout_to_path(path: String, layout: Layout) -> Result<(), String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("empty export path".to_string());
    }

    // Normalize here rather than trusting the caller. The frontend used to
    // clamp and derive the missing coordinate representation on its way in,
    // which put the rules for a valid stored speaker in two places — and left
    // export following different ones from import.
    let mut layout = layout;
    for speaker in &mut layout.speakers {
        layouts::normalize_for_export(speaker);
    }

    layouts::save_layout_file(Path::new(trimmed), &layout)
}

/// Default file name offered for a layout export, e.g. `7.1.4`.
///
/// Both the convention and the file-name sanitizing live in `layouts.rs`, next
/// to the writer that consumes the result.
pub fn default_layout_export_name(layout: Layout) -> String {
    layouts::sanitize_export_name(&layouts::default_export_name(&layout.speakers))
}

/// `buildReplaceLayoutPayload`: the whole layout as one patch, with the
/// frontend's clamps — which are the ones that matter, since the web never uses
/// the host's single-field helpers.
fn replace_layout_payload(layout: &Layout) -> serde_json::Value {
    let speakers: Vec<serde_json::Value> = layout
        .speakers
        .iter()
        .enumerate()
        .map(|(index, speaker)| {
            let name = if speaker.id.is_empty() {
                format!("spk-{index}")
            } else {
                speaker.id.clone()
            };
            serde_json::json!({
                "name": name,
                "coordMode": speaker.coord_mode,
                "x": speaker.x.clamp(-1.0, 1.0),
                "y": speaker.y.clamp(-1.0, 1.0),
                "z": speaker.z.clamp(-1.0, 1.0),
                "azimuth": finite_or(speaker.azimuth_deg, 0.0),
                "elevation": finite_or(speaker.elevation_deg, 0.0),
                "distance": number_or(speaker.distance_m, 1.0).max(0.01),
                "spatialize": speaker.spatialize != 0,
                "delayMs": speaker.delay_ms.max(0.0),
                // A band edge of zero means "no edge", which is null on the
                // wire and not a 0 Hz corner.
                "freqLow": positive(speaker.freq_low),
                "freqHigh": positive(speaker.freq_high),
                "correctionFilter": speaker.correction_filter,
            })
        })
        .collect();
    serde_json::json!({ "replaceLayout": {
        "radiusM": number_or(layout.radius_m, 1.0).max(0.01),
        "speakers": speakers,
    }})
}

/// The web's `Number.isFinite(v) ? v : fallback`: an honest zero survives.
fn finite_or(value: f64, fallback: f64) -> f64 {
    if value.is_finite() { value } else { fallback }
}

/// The web's `Number(v) || fallback`: a zero is not a radius or a distance, so
/// it falls back rather than collapsing the room.
fn number_or(value: f64, fallback: f64) -> f64 {
    if value.is_finite() && value != 0.0 {
        value
    } else {
        fallback
    }
}

fn positive(value: Option<f32>) -> Option<f32> {
    value.filter(|v| v.is_finite() && *v > 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::layouts::Speaker;

    fn speaker(id: &str) -> Speaker {
        Speaker {
            id: id.to_owned(),
            x: 2.0,
            y: -3.0,
            z: 0.5,
            azimuth_deg: 30.0,
            elevation_deg: 0.0,
            distance_m: 0.0,
            coord_mode: "cartesian".to_owned(),
            spatialize: 0,
            delay_ms: -5.0,
            freq_low: Some(0.0),
            freq_high: Some(120.0),
            correction_filter: None,
        }
    }

    /// The file was chosen for the speaker shown at a place: it is not set
    /// on another one found there, whichever list is the one shown.
    #[test]
    fn a_filter_is_set_on_the_speaker_it_was_chosen_for_in_the_list_shown() {
        use crate::host::commands::speakers::speaker_correction_filter_for;
        let (state, rx) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        state.inner.lock().unwrap().app.brir_speakers = Some(vec![speaker("L"), speaker("R")]);
        assert!(!speaker_correction_filter_for(
            &state,
            1,
            "L",
            "/f.wav".into()
        ));
        assert!(!speaker_correction_filter_for(
            &state,
            2,
            "R",
            "/f.wav".into()
        ));
        assert_eq!(rx.try_iter().count(), 0);
        assert!(speaker_correction_filter_for(
            &state,
            1,
            "R",
            "/f.wav".into()
        ));
        assert!(rx.try_iter().count() > 0);
    }

    /// A name typed over a speaker is not given to another one found at
    /// its place.
    #[test]
    fn a_name_is_given_to_the_speaker_it_was_typed_over() {
        use crate::host::commands::speakers::rename_speaker_shown;
        let (state, rx) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        state.inner.lock().unwrap().app.brir_speakers = Some(vec![speaker("Sub")]);
        assert!(!rename_speaker_shown(&state, 0, "Left", "Leftx".into()));
        assert_eq!(rx.try_iter().count(), 0);
        assert!(rename_speaker_shown(&state, 0, "Sub", "Subx".into()));
        assert!(rx.try_iter().count() > 0);
    }

    fn fixture_layout() -> Layout {
        Layout {
            key: "test".into(),
            name: "Test".into(),
            speakers: vec![speaker("L")],
            radius_m: 1.0,
        }
    }
    #[test]
    fn delayed_import_revalidates_session_profile_and_freeze() {
        for change in 0..6 {
            let state = super::super::tests::state();
            let request = SessionToken::new(&state);
            match change {
                0 => {
                    super::super::app::begin_connection(&state);
                }
                1 => {
                    state
                        .stats
                        .connection_epoch
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                2 => {
                    state.inner.lock().unwrap().app.active_profile = Some("another".into());
                }
                3 => {
                    state
                        .inner
                        .lock()
                        .unwrap()
                        .app
                        .render_backend_state
                        .frozen_speakers = true;
                }
                4 => {
                    state.inner.lock().unwrap().layout_context_generation += 1;
                }
                _ => {
                    super::super::profiles::control_profile_switch(&state, "another".into(), false);
                }
            }
            assert!(!request.is_current(&state) || change == 3);
            assert!(request.apply(&state, fixture_layout()).is_err());
            assert!(state.read().app.layouts.is_empty());
        }
    }
    #[test]
    fn a_file_choice_kept_through_confirmation_is_revalidated_at_send_time() {
        let state = super::super::tests::state();
        *state.stats.target.lock().unwrap() = Some("127.0.0.1:9000".parse().unwrap());
        let token = SessionToken::new(&state);
        assert_eq!(token.with_local_target(&state, || 42), Some(42));
        super::super::app::begin_connection(&state);
        assert_eq!(
            token.with_local_target(&state, || panic!("stale file GET must not be sent")),
            None::<()>
        );
        let token = SessionToken::new(&state);
        *state.stats.target.lock().unwrap() = Some("192.0.2.1:9000".parse().unwrap());
        assert_eq!(
            token.with_local_target(&state, || panic!("local path must not be sent remotely")),
            None::<()>
        );
    }
    #[test]
    fn changed_profile_or_pending_connection_refuses_a_typed_path_at_commit() {
        let state = super::super::tests::state();
        state.inner.lock().unwrap().app.active_profile = Some("A".into());
        let token = SessionToken::new(&state);
        assert_eq!(
            token.with_current(&state, || "remote paths may be typed"),
            Some("remote paths may be typed")
        );
        state.inner.lock().unwrap().app.active_profile = Some("B".into());
        assert!(
            token
                .with_current(&state, || panic!("A draft must not modify B"))
                .is_none()
        );
        let token = SessionToken::new(&state);
        super::super::app::begin_connection(&state);
        assert!(
            token
                .with_current(&state, || panic!(
                    "connection transition must not accept an old draft"
                ))
                .is_none()
        );
    }
    /// Every way the session or the profile shown changes ends a draft's
    /// context; what leaves them as they are does not.
    #[test]
    fn a_draft_context_ends_with_its_session_or_profile_only() {
        type Change = fn(&SharedState);
        let ends: [(&str, Change); 5] = [
            ("another profile, by whoever switched", |s| {
                s.inner.lock().unwrap().app.active_profile = Some("B".into())
            }),
            ("a switch asked here, before its echo", |s| {
                super::super::profiles::control_profile_switch(s, "B".into(), false)
            }),
            ("the same profile loaded again", |s| {
                super::super::profiles::control_profile_switch(s, "A".into(), false)
            }),
            ("another connection asked for", |s| {
                super::super::app::begin_connection(s);
            }),
            ("another session", |s| {
                let epoch = &s.stats.connection_epoch;
                epoch.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }),
        ];
        for (what, change) in ends {
            let state = super::super::tests::state();
            state.inner.lock().unwrap().app.active_profile = Some("A".into());
            let context = DraftContext::of(&state);
            assert!(context.is_current(&state));
            change(&state);
            assert!(!context.is_current(&state), "{what}");
            assert_ne!(DraftContext::of(&state), context, "{what}");
        }

        let state = super::super::tests::state();
        state.inner.lock().unwrap().app.active_profile = Some("A".into());
        let context = DraftContext::of(&state);
        state.inner.lock().unwrap().snapshot_epoch += 1;
        assert!(context.is_current(&state), "an echo");
        // A connection asked for ends it; one taken while it pends holds.
        super::super::app::begin_connection(&state);
        assert!(!context.is_current(&state));
        let pending = DraftContext::of(&state);
        state.inner.lock().unwrap().snapshot_epoch += 1;
        assert!(
            pending.is_current(&state),
            "typing while a connection pends"
        );
        assert!(
            !SessionToken::new(&state).is_current(&state),
            "where a token for an action is refused"
        );
    }
    /// A commit is validated when it writes, not when the frame began:
    /// whatever ended the context in between refuses it, and so does a
    /// connection being made (a context taken while it pends is one to type
    /// under, not to commit to: the destination is changing).
    #[test]
    fn a_commit_is_refused_once_its_context_ended_or_while_the_destination_changes() {
        type Change = fn(&SharedState);
        let ends: [(&str, Change); 7] = [
            ("another profile announced", |s| announce(s, "B")),
            ("B then A again, between two frames", |s| {
                announce(s, "B");
                announce(s, "A");
            }),
            ("a switch asked here", |s| {
                super::super::profiles::control_profile_switch(s, "B".into(), false)
            }),
            ("another connection asked for", |s| {
                super::super::app::begin_connection(s);
            }),
            ("a reconnect queued by a lookup that finished", |s| {
                s.inner.lock().unwrap().queued_connection_request = Some(1)
            }),
            ("another session", |s| {
                let epoch = &s.stats.connection_epoch;
                epoch.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }),
            ("the model of another producer", |s| {
                let mut live = s.inner.lock().unwrap();
                live.layout_context_generation += 1;
            }),
        ];
        for (what, change) in ends {
            let state = super::super::tests::state();
            shown(&state, "A");
            let context = DraftContext::of(&state);
            assert_eq!(context.commit(&state, || 7), Some(7));
            change(&state);
            let mut ran = false;
            assert_eq!(context.commit(&state, || ran = true), None, "{what}");
            assert!(!ran, "{what}");
        }
        // The same profile announced again is the same context.
        let state = super::super::tests::state();
        shown(&state, "A");
        let context = DraftContext::of(&state);
        announce(&state, "A");
        assert!(context.is_current(&state));
        assert!(context.commit(&state, || ()).is_some());
        // Typed while a connection pends: kept, and not committed.
        super::super::app::begin_connection(&state);
        let pending = DraftContext::of(&state);
        assert!(pending.is_current(&state));
        assert!(pending.commit(&state, || ()).is_none());
    }

    /// From the validation to the end of the commit, neither a lookup's
    /// reconnect nor a renderer message can get in: the locks they need are
    /// held.
    #[test]
    fn nothing_changes_the_context_while_a_commit_runs() {
        let state = super::super::tests::state();
        let context = DraftContext::of(&state);
        let held = context.commit(&state, || {
            (
                state.connection_request.try_lock().is_err(),
                state.stats.apply_gate.try_lock().is_err(),
                // The model itself is free: the commands lock it.
                state.inner.try_lock().is_ok(),
            )
        });
        assert_eq!(held, Some((true, true, true)));
        assert!(state.stats.apply_gate.try_lock().is_ok());
    }

    /// Between a profile's announcement and the snapshot of its values the
    /// fields show the profile of before: nothing typed is committed then,
    /// and what was typed over those values ends with their arrival. The
    /// same between a profile operation asked here and its answer. An
    /// action on the profiles themselves is not held back.
    #[test]
    fn no_draft_is_committed_until_the_values_of_the_profile_announced_are_shown() {
        let state = super::super::tests::state();
        shown(&state, "A");
        announce(&state, "B");
        let typed_early = DraftContext::of(&state);
        assert!(typed_early.is_current(&state));
        assert!(typed_early.commit(&state, || ()).is_none());
        assert!(typed_early.commit_action(&state, || ()).is_some());
        snapshot_complete(&state);
        assert!(!typed_early.is_current(&state), "typed over A's values");
        assert!(typed_early.commit(&state, || ()).is_none());
        let context = DraftContext::of(&state);
        assert!(context.commit(&state, || ()).is_some());
        // An ordinary snapshot (a refresh) ends nothing.
        snapshot_complete(&state);
        assert!(context.is_current(&state));

        // Asked here: held from the request to the renderer's answer. The
        // profile of before announced again (the snapshot of something
        // else) is no answer; the one asked for is.
        super::super::profiles::control_profile_switch(&state, "A".into(), false);
        let context = DraftContext::of(&state);
        assert!(context.commit(&state, || ()).is_none());
        shown(&state, "B");
        assert!(context.commit(&state, || ()).is_none(), "not answered");
        assert!(context.commit_action(&state, || ()).is_none());
        shown(&state, "A");
        assert!(DraftContext::of(&state).commit(&state, || ()).is_some());

        // A refusal is the renderer's error, then the profiles unchanged.
        super::super::profiles::control_profile_switch(&state, "B".into(), false);
        let context = DraftContext::of(&state);
        assert!(context.commit(&state, || ()).is_none());
        crate::osc::dispatch::apply_event(
            &mut state.inner.lock().unwrap(),
            crate::osc::parser::OscEvent::StateConfigSaveError {
                message: "profile switch 'B' refused: layout unavailable".into(),
            },
        );
        announce(&state, "A");
        assert!(context.is_current(&state));
        assert!(context.commit(&state, || ()).is_some());

        // A refusal is said in the log, once per refused commit.
        let logged = || {
            let live = state.inner.lock().unwrap();
            live.log
                .iter()
                .filter(|entry| entry.message.contains("Edit not applied"))
                .count()
        };
        let before = logged();
        announce(&state, "B");
        assert!(DraftContext::of(&state).commit(&state, || ()).is_none());
        assert_eq!(logged(), before + 1);
    }

    /// Time releases nothing. A wait that lasts (the wait of the operation
    /// behind the one answered starting when that one is) is taken back to
    /// the renderer, and the whole snapshot it answers with ends it.
    #[test]
    fn a_wait_that_lasts_is_settled_by_the_renderers_state_not_by_time() {
        use crate::osc::dispatch::{ProfileOp, ProfileSettle, Settle};
        let names = |list: &[&str]| list.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let start = std::time::Instant::now();
        let secs = std::time::Duration::from_secs;
        // Create and switch, sent together; the create is answered late and
        // the switch, which loads a layout, only starts then.
        let mut settle = ProfileSettle::default();
        assert_eq!(settle.tick(start), (Settle::Nothing, None));
        settle.asked(ProfileOp::Create("C".into()), start);
        settle.asked(ProfileOp::Switch("C".into()), start);
        settle.announced(Some("A"), &names(&["A", "C"]), false, start + secs(2));
        assert_eq!(
            settle.tick(start + secs(4)),
            (Settle::Nothing, Some(start + secs(5)))
        );
        // No answer: the state is asked again, once, and the switch is
        // still held back however long that takes.
        assert_eq!(settle.tick(start + secs(5)), (Settle::Refresh, None));
        assert_eq!(settle.tick(start + secs(60)), (Settle::Nothing, None));
        assert!(settle.operations_waited());
        // Another operation asked meanwhile: a state asked for before it
        // was sent says nothing of it, and its own wait starts.
        let mut again = ProfileSettle::default();
        again.asked(ProfileOp::Switch("B".into()), start);
        assert_eq!(again.tick(start + secs(3)), (Settle::Refresh, None));
        again.asked(ProfileOp::Create("C".into()), start + secs(4));
        assert!(!again.whole_snapshot());
        assert!(again.operations_waited());
        assert_eq!(again.tick(start + secs(7)), (Settle::Refresh, None));
        again.whole_snapshot();
        assert!(!again.waited());
        // The snapshot sent after the request shows what the switch came to.
        assert!(!settle.whole_snapshot());
        assert!(!settle.waited());

        // The values of a profile announced: waited for, asked again when
        // they do not come, and in only with a whole snapshot.
        let mut settle = ProfileSettle::default();
        settle.asked(ProfileOp::Switch("B".into()), start);
        settle.announced(Some("B"), &names(&["A", "B"]), true, start);
        assert!(!settle.operations_waited());
        assert!(settle.values_awaited());
        assert_eq!(settle.tick(start + secs(3)), (Settle::Refresh, None));
        assert!(settle.values_awaited());
        assert!(settle.whole_snapshot());
        assert!(!settle.waited());
        assert!(!settle.whole_snapshot());

        // A snapshot that is not the answer to a request clears no
        // operation: only the announcement that shows it done does.
        let mut settle = ProfileSettle::default();
        settle.asked(ProfileOp::Switch("B".into()), start);
        assert!(!settle.whole_snapshot());
        assert!(settle.operations_waited());
    }

    /// A refusal answers the operation it names, and only the oldest. One
    /// that names another of ours, or none, says an answer went missing:
    /// the state is asked again. Another client's is not ours to act on.
    #[test]
    fn a_refusal_answers_the_operation_it_names() {
        use crate::osc::dispatch::{ProfileOp, ProfileSettle, Settle};
        let now = std::time::Instant::now();
        let asked = || {
            let mut settle = ProfileSettle::default();
            settle.asked(ProfileOp::Switch("B".into()), now);
            settle.asked(ProfileOp::Create("C".into()), now);
            settle
        };
        type Case = (&'static str, Settle, usize);
        let cases: [Case; 9] = [
            // The oldest, by each of the ways a switch is refused.
            (
                "profile switch 'B' refused: layout unavailable",
                Settle::Nothing,
                1,
            ),
            (
                "profile switch 'B' not done: save failed: read-only",
                Settle::Nothing,
                1,
            ),
            (
                "profile operation 'B' refused: config does not parse",
                Settle::Nothing,
                1,
            ),
            // Another client's switch, to another profile: not ours.
            (
                "profile switch 'D' refused: layout unavailable",
                Settle::Nothing,
                2,
            ),
            (
                "profile operation 'D' refused: no such profile",
                Settle::Nothing,
                2,
            ),
            // Ours, but not the oldest: the answer to the oldest is missing.
            ("profile operation 'C' refused: exists", Settle::Refresh, 2),
            // Names none: whose it is cannot be told.
            (
                "profile operation failed to save config: read-only",
                Settle::Refresh,
                2,
            ),
            // Not about a profile operation at all.
            ("config save failed: read-only", Settle::Nothing, 2),
            ("profile", Settle::Nothing, 2),
        ];
        let with_c: Vec<String> = ["A", "B", "C"].into_iter().map(String::from).collect();
        for (message, owed, left) in cases {
            let mut settle = asked();
            assert_eq!(settle.refused(message, now), owed, "{message}");
            // What is left: the create alone is ended by its announcement,
            // the switch in front of it is not.
            settle.announced(Some("A"), &with_c, false, now);
            assert_eq!(settle.operations_waited(), left == 2, "{message}");
        }
        // Counted exactly: a refusal of the oldest leaves the one behind it.
        let mut settle = asked();
        settle.refused("profile switch 'B' refused: layout unavailable", now);
        assert!(settle.operations_waited());
        settle.announced(Some("A"), &with_c, false, now);
        assert!(!settle.operations_waited());
        // Another client's refusal leaves both: the create's announcement
        // alone does not end the wait, the switch being the oldest.
        let mut settle = asked();
        settle.refused("profile switch 'D' refused: layout unavailable", now);
        settle.announced(Some("A"), &with_c, false, now);
        assert!(settle.operations_waited());
        // A switch refused as a switch is not the refusal of a create of
        // that name.
        let mut settle = ProfileSettle::default();
        settle.asked(ProfileOp::Create("B".into()), now);
        assert_eq!(
            settle.refused("profile switch 'B' refused: layout unavailable", now),
            Settle::Nothing
        );
        assert!(settle.operations_waited());
        // Nothing asked: nothing owed, whatever is reported.
        let mut settle = ProfileSettle::default();
        assert_eq!(
            settle.refused("profile operation failed to save config: x", now),
            Settle::Nothing
        );
    }

    /// Each operation is answered by the announcement that shows it done,
    /// in the order asked: the renderer announces a successful operation
    /// twice (alone, then in its snapshot), and neither that repeat nor a
    /// snapshot of something else answers the operation that follows.
    #[test]
    fn a_profile_reply_answers_the_operation_it_shows_done() {
        use crate::osc::dispatch::{ProfileOp, ProfileSettle};
        let names = |list: &[&str]| list.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let now = std::time::Instant::now();
        // Create C from A, then switch to it.
        let mut settle = ProfileSettle::default();
        settle.asked(ProfileOp::Create("C".into()), now);
        settle.asked(ProfileOp::Switch("C".into()), now);
        let with_c = names(&["A", "B", "C"]);
        settle.announced(Some("A"), &names(&["A", "B"]), false, now);
        assert!(settle.operations_waited(), "a snapshot of before");
        settle.announced(Some("A"), &with_c, false, now);
        settle.announced(Some("A"), &with_c, false, now);
        assert!(settle.operations_waited(), "the switch is not done");
        assert!(!settle.values_awaited());
        settle.announced(Some("C"), &with_c, true, now);
        assert!(!settle.operations_waited());
        assert!(settle.values_awaited());

        // Each kind, by what it asked for.
        let cases: [(ProfileOp, Option<&str>, Vec<String>, bool); 8] = [
            (
                ProfileOp::Switch("B".into()),
                Some("A"),
                names(&["A", "B"]),
                false,
            ),
            (
                ProfileOp::Switch("B".into()),
                Some("B"),
                names(&["A", "B"]),
                true,
            ),
            (
                ProfileOp::Create("C".into()),
                Some("A"),
                names(&["A", "B"]),
                false,
            ),
            (
                ProfileOp::Create("C".into()),
                Some("A"),
                with_c.clone(),
                true,
            ),
            (
                ProfileOp::Delete("B".into()),
                Some("A"),
                names(&["A", "B"]),
                false,
            ),
            (
                ProfileOp::Delete("B".into()),
                Some("A"),
                names(&["A"]),
                true,
            ),
            (
                ProfileOp::Rename {
                    old: "A".into(),
                    new: "D".into(),
                },
                Some("A"),
                names(&["A", "B"]),
                false,
            ),
            (
                ProfileOp::Rename {
                    old: "A".into(),
                    new: "D".into(),
                },
                Some("D"),
                names(&["D", "B"]),
                true,
            ),
        ];
        for (i, (op, active, list, answered)) in cases.into_iter().enumerate() {
            let mut settle = ProfileSettle::default();
            settle.asked(op, now);
            settle.announced(active, &list, false, now);
            assert_eq!(!settle.operations_waited(), answered, "case {i}");
        }
    }

    /// While an operation asked here is unanswered, nothing that would run
    /// after it on the renderer is sent: a field's text, an action on the
    /// profiles (a copy of "the current one"), a file chosen. What was
    /// chosen for the profile announced, before its values came, outlives
    /// their arrival; only text typed over the old values ends there.
    #[test]
    fn a_pending_switch_holds_actions_and_arriving_values_end_only_typed_text() {
        let state = super::super::tests::state();
        shown(&state, "A");
        super::super::profiles::control_profile_switch(&state, "B".into(), false);
        let context = DraftContext::of(&state);
        let token = SessionToken::new(&state);
        assert!(context.commit(&state, || ()).is_none());
        assert!(context.commit_action(&state, || ()).is_none());
        assert!(token.with_current(&state, || ()).is_none());
        assert!(!DraftContext::fields_settled(&state));

        // B is announced: the rename and the file choice opened from here
        // are B's.
        announce(&state, "B");
        let chosen = DraftContext::of(&state);
        let picked = SessionToken::new(&state);
        assert!(!DraftContext::fields_settled(&state));
        assert!(chosen.commit(&state, || ()).is_none(), "A's values shown");
        assert!(chosen.commit_action(&state, || ()).is_some());
        snapshot_complete(&state);
        assert!(DraftContext::fields_settled(&state));
        assert!(!chosen.is_current(&state));
        assert!(chosen.identity_is_current(&state));
        assert!(chosen.commit(&state, || ()).is_none());
        assert!(chosen.commit_action(&state, || ()).is_some());
        assert!(picked.is_current(&state));
        assert!(picked.with_current(&state, || ()).is_some());
        // What was taken under A is over.
        assert!(!context.identity_is_current(&state));
        assert!(context.commit_action(&state, || ()).is_none());
        assert!(token.with_current(&state, || ()).is_none());
    }

    /// A document of the renderer's is saved to the session and profile it
    /// was opened from, or not at all: the same profile name on another
    /// renderer, another profile, a switch not answered yet. The arrival of
    /// the profile's own values is not a change of destination.
    #[test]
    fn a_document_is_saved_only_to_the_renderer_and_profile_it_was_opened_from() {
        type Change = fn(&SharedState);
        let put = |state: &SharedState, owner: &DraftContext| {
            commit_for_profile(state, owner, || {
                super::super::render::backend_file_put(
                    state,
                    "script".into(),
                    "file".into(),
                    "mine.lua".into(),
                    "text".into(),
                )
            })
        };
        let elsewhere: [(&str, Change); 5] = [
            ("another session, same profile name", |s| {
                let epoch = &s.stats.connection_epoch;
                epoch.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }),
            ("another connection asked for", |s| {
                super::super::app::begin_connection(s);
            }),
            ("another profile", |s| shown(s, "B")),
            ("B then A again", |s| {
                shown(s, "B");
                shown(s, "A");
            }),
            ("a switch not answered", |s| {
                super::super::profiles::control_profile_switch(s, "B".into(), false)
            }),
        ];
        for (what, change) in elsewhere {
            let (state, rx) =
                crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
            shown(&state, "A");
            let owner = DraftContext::of(&state);
            change(&state);
            let _ = rx.try_iter().count();
            assert!(!put(&state, &owner), "{what}");
            assert_eq!(rx.try_iter().count(), 0, "{what}");
        }
        let (state, rx) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        announce(&state, "A");
        let owner = DraftContext::of(&state);
        snapshot_complete(&state);
        assert!(put(&state, &owner));
        assert_eq!(rx.try_iter().count(), 1);
    }

    /// A profile announced, and its values received.
    fn shown(state: &SharedState, active: &str) {
        announce(state, active);
        snapshot_complete(state);
    }

    fn snapshot_complete(state: &SharedState) {
        crate::osc::dispatch::apply_event(
            &mut state.inner.lock().unwrap(),
            crate::osc::parser::OscEvent::StateSnapshotComplete,
        );
    }

    fn announce(state: &SharedState, active: &str) {
        let value = format!(r#"{{"active":"{active}","names":["A","B"]}}"#);
        crate::osc::dispatch::apply_event(
            &mut state.inner.lock().unwrap(),
            crate::osc::parser::OscEvent::StateProfiles { value },
        );
    }

    fn generation(state: &SharedState, generation: i32, full: bool, part: u32, parts: u32) {
        crate::osc::dispatch::apply_event(
            &mut state.inner.lock().unwrap(),
            crate::osc::parser::OscEvent::StateGeneration {
                generation,
                full,
                part,
                parts,
            },
        );
    }

    /// The values of a profile announced are in with a whole snapshot only:
    /// the end marker of one that lost a datagram says nothing of what that
    /// datagram carried, and the fields stay as they were until the
    /// snapshot asked again is whole.
    #[test]
    fn the_end_of_a_snapshot_that_lost_a_part_brings_no_values() {
        let state = super::super::tests::state();
        generation(&state, 1, true, 0, 1);
        shown(&state, "A");
        assert!(DraftContext::fields_settled(&state));
        announce(&state, "B");
        // Part 2 of 2 alone: the first is lost.
        generation(&state, 2, true, 1, 2);
        snapshot_complete(&state);
        assert!(state.read().state_sync.is_stale());
        assert!(!DraftContext::fields_settled(&state));
        assert!(DraftContext::of(&state).commit(&state, || ()).is_none());
        // Asked again, whole this time.
        generation(&state, 2, true, 0, 2);
        generation(&state, 2, true, 1, 2);
        snapshot_complete(&state);
        assert!(DraftContext::fields_settled(&state));
        assert!(DraftContext::of(&state).commit(&state, || ()).is_some());
    }

    /// Time releases nothing: past the patience the renderer is asked for
    /// its state, and the fields, the drafts and the actions stay held
    /// until it answers. No frame and no packet is needed for the asking.
    #[test]
    fn a_wait_that_lasts_asks_the_renderer_and_holds_until_it_answers() {
        use crate::osc::Control;
        let (state, sent) = super::super::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        generation(&state, 1, true, 0, 1);
        shown(&state, "A");
        let tick = |after: u64| {
            crate::host::services::profile_settle::tick(
                &state,
                std::time::Instant::now() + std::time::Duration::from_secs(after),
            )
        };
        let refreshes = || {
            sent.try_iter()
                .filter(|control| matches!(control, Control::RefreshState))
                .count()
        };
        assert!(tick(0).next.is_none());
        super::super::profiles::control_profile_switch(&state, "Gone".into(), false);
        assert!(tick(0).next.is_some());
        assert_eq!(refreshes(), 0);
        assert!(!state.read().state_sync.is_stale());
        let asked = tick(60);
        assert!(asked.next.is_none() && !asked.changed);
        assert_eq!(refreshes(), 1, "asked at once, not at the next packet");
        assert!(
            state.read().state_sync.is_stale(),
            "and again by the listener until a whole snapshot comes"
        );
        assert_eq!(tick(120).next, None);
        assert_eq!(refreshes(), 0, "once per wait");
        let context = DraftContext::of(&state);
        assert!(!DraftContext::fields_settled(&state));
        assert!(!DraftContext::actions_settled(&state));
        assert!(context.commit(&state, || ()).is_none());
        assert!(context.commit_action(&state, || ()).is_none());
        assert!(
            SessionToken::new(&state)
                .with_current(&state, || ())
                .is_none()
        );
        // A's snapshot again, whole: the switch was not done, and nothing
        // waits.
        generation(&state, 1, true, 0, 1);
        shown(&state, "A");
        assert!(DraftContext::fields_settled(&state));
        assert!(DraftContext::actions_settled(&state));
        assert!(DraftContext::of(&state).commit(&state, || ()).is_some());
    }

    /// A renderer older than the state generation has no state to ask
    /// again: there the wait is given up when it has lasted, as the lesser
    /// harm, and the view is told.
    #[test]
    fn a_renderer_without_a_state_to_ask_again_has_the_wait_given_up() {
        let (state, sent) = super::super::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        shown(&state, "A");
        super::super::profiles::control_profile_switch(&state, "Gone".into(), false);
        assert!(!DraftContext::actions_settled(&state));
        let later = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let tick = crate::host::services::profile_settle::tick(&state, later);
        assert!(tick.changed && tick.next.is_none());
        assert!(DraftContext::fields_settled(&state));
        assert!(DraftContext::actions_settled(&state));
        assert!(
            !sent
                .try_iter()
                .any(|control| matches!(control, crate::osc::Control::RefreshState))
        );
    }

    /// A connection made anew shows what the model kept of the renderer of
    /// before until its own snapshot is in: nothing is committed over that.
    #[test]
    fn nothing_is_committed_over_the_values_kept_across_a_connection_reset() {
        let state = super::super::tests::state();
        shown(&state, "A");
        crate::osc::reset_connection_model_for_test(&mut state.inner.lock().unwrap());
        assert!(!DraftContext::fields_settled(&state));
        assert!(DraftContext::of(&state).commit(&state, || ()).is_none());
        assert!(!SessionToken::for_values(&state).is_current(&state));
        shown(&state, "A");
        assert!(DraftContext::of(&state).commit(&state, || ()).is_some());
    }

    /// The commands of a guarded commit carry the destination they were
    /// validated for; what is sent outside one carries none and is not held
    /// (a test tone stopped, a meter subscribed).
    #[test]
    fn the_commands_of_a_commit_carry_the_destination_it_was_validated_for() {
        use crate::osc::Control;
        let (state, sent) = super::super::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        shown(&state, "A");
        let send = |state: &SharedState| {
            super::super::send_control(
                &state.osc_tx,
                super::super::OscControlMsg::SendNoArgs {
                    address: "/test".into(),
                },
            )
        };
        let destination = |sent: &std::sync::mpsc::Receiver<Control>| match sent.try_recv() {
            Ok(Control::Send { destination, .. }) => destination,
            other => panic!("{:?}", other.is_ok()),
        };
        let now = state.read().destination_generation;
        send(&state);
        assert_eq!(destination(&sent), None);
        DraftContext::of(&state).commit(&state, || send(&state));
        assert_eq!(destination(&sent), Some(now));
        DraftContext::of(&state).commit_action(&state, || send(&state));
        assert_eq!(destination(&sent), Some(now));
        SessionToken::new(&state).with_current(&state, || send(&state));
        assert_eq!(destination(&sent), Some(now));
        send(&state);
        assert_eq!(destination(&sent), None, "the scope ends with the commit");
        // Another profile announced is another destination; the same one
        // announced again, or an operation asked here, is not.
        announce(&state, "A");
        assert_eq!(state.read().destination_generation, now);
        super::super::profiles::control_profile_switch(&state, "B".into(), false);
        assert_eq!(state.read().destination_generation, now);
        announce(&state, "B");
        assert_eq!(state.read().destination_generation, now + 1);

        // Both commands of a pair are for the destination the action was
        // validated for: neither is ever sent alone to another renderer.
        snapshot_complete(&state);
        sent.try_iter().for_each(drop);
        use super::super::profiles::{Action, NameEditor, apply_for};
        assert!(apply_for(
            &state,
            &DraftContext::of(&state),
            Action::Submit {
                editor: NameEditor::Create,
                name: "C".into(),
            },
        ));
        let pair: Vec<_> = sent
            .try_iter()
            .filter_map(|control| match control {
                Control::Send { destination, .. } => Some(destination),
                _ => None,
            })
            .collect();
        assert_eq!(pair, [Some(now + 1), Some(now + 1)]);
    }

    /// A choice made from the values shown (a speaker by its place, a row
    /// of a list) is not made while the values of the profile shown are
    /// awaited, and does not outlive their arrival; a choice about the
    /// profile itself does.
    #[test]
    fn a_choice_made_from_the_values_shown_waits_for_them_and_ends_with_them() {
        let state = super::super::tests::state();
        shown(&state, "A");
        announce(&state, "B");
        let early = SessionToken::for_values(&state);
        let about_the_profile = SessionToken::new(&state);
        assert!(!early.is_current(&state));
        assert!(early.with_current(&state, || ()).is_none());
        snapshot_complete(&state);
        assert!(early.with_current(&state, || ()).is_none(), "made from A's");
        assert!(about_the_profile.with_current(&state, || ()).is_some());
        let made_from_b = SessionToken::for_values(&state);
        // An ordinary snapshot is the same values, refreshed.
        snapshot_complete(&state);
        assert!(made_from_b.with_current(&state, || ()).is_some());
    }

    #[test]
    fn ordinary_snapshot_changes_do_not_invalidate_a_native_file_choice() {
        let state = super::super::tests::state();
        let token = SessionToken::new(&state);
        state.inner.lock().unwrap().snapshot_epoch += 1;
        assert!(token.is_current(&state));
    }
    #[test]
    fn accepted_import_preserves_existing_layout_and_marks_recompute() {
        let state = super::super::tests::state();
        for _ in 0..2 {
            SessionToken::new(&state)
                .apply(&state, fixture_layout())
                .unwrap();
        }
        let live = state.read();
        assert_eq!(live.app.layouts.len(), 2);
        assert_eq!(live.app.selected_layout_key.as_deref(), Some("test-1"));
        assert_eq!(live.app.vbap_recomputing, Some(true));
    }
    #[test]
    fn the_presets_picker_opens_where_the_presets_were_read_from() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("checkout").join("layouts");
        std::fs::create_dir_all(&checkout).unwrap();
        let shipped = dir.path().join("shipped");
        std::fs::create_dir_all(shipped.join("layouts")).unwrap();
        // A checkout build: no resources, the checkout's own copy.
        let paths = HostPaths {
            layouts_dir: Some(checkout.clone()),
            ..Default::default()
        };
        assert_eq!(presets_dir(&paths), Some(checkout));
        // A shipped Studio reads the copy it ships with.
        let paths = HostPaths {
            resource_dir: Some(shipped.clone()),
            layouts_dir: Some(shipped.join("layouts")),
            ..Default::default()
        };
        assert_eq!(presets_dir(&paths), Some(shipped.join("layouts")));
        // Only the resources known: the shipped copy.
        let paths = HostPaths {
            resource_dir: Some(shipped.clone()),
            ..Default::default()
        };
        assert_eq!(presets_dir(&paths), Some(shipped.join("layouts")));
        // A directory that is gone is not offered; the shipped copy is next.
        let paths = HostPaths {
            resource_dir: Some(shipped.clone()),
            layouts_dir: Some(dir.path().join("gone")),
            ..Default::default()
        };
        assert_eq!(presets_dir(&paths), Some(shipped.join("layouts")));
        // Nothing known: the picker is left to the platform.
        assert_eq!(presets_dir(&HostPaths::default()), None);
        // A relative `--layouts-dir` is read relative to the working
        // directory; the picker, in another process, gets it absolute.
        let paths = HostPaths {
            resource_dir: Some(shipped.clone()),
            layouts_dir: Some(std::path::PathBuf::from(".")),
            ..Default::default()
        };
        let here = std::env::current_dir().unwrap();
        assert!(here.is_absolute());
        assert_eq!(presets_dir(&paths), Some(here));
    }

    #[test]
    fn an_import_starts_at_the_presets_until_the_user_has_been_elsewhere() {
        let state = super::super::tests::state();
        let dir = tempfile::tempdir().unwrap();
        let presets = dir.path().join("layouts");
        std::fs::create_dir_all(&presets).unwrap();
        let paths = HostPaths {
            layouts_dir: Some(presets.clone()),
            ..Default::default()
        };
        assert_eq!(import_start_dir(&paths, &state), Some(presets.clone()));
        let elsewhere = dir.path().join("mine");
        std::fs::create_dir_all(&elsewhere).unwrap();
        remember_import_dir(&state, &elsewhere);
        assert_eq!(import_start_dir(&paths, &state), Some(elsewhere));
        // A remembered directory that vanished falls back to the presets.
        remember_import_dir(&state, &dir.path().join("gone"));
        assert_eq!(import_start_dir(&paths, &state), Some(presets));
    }

    #[test]
    fn file_jobs_round_trip_without_mutating_the_model() {
        let state = std::sync::Arc::new(super::super::tests::state());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.json");
        let wait = std::time::Duration::from_secs(10);
        write_export(&state, path.clone(), fixture_layout())
            .recv_timeout(wait)
            .unwrap()
            .unwrap();
        let imported = read_import(&state, path, false)
            .recv_timeout(wait)
            .unwrap()
            .unwrap();
        assert_eq!(imported.speakers.len(), 1);
        assert!(state.read().app.layouts.is_empty());
        assert!(
            read_import(&state, dir.path().join("missing.json"), false)
                .recv_timeout(wait)
                .unwrap()
                .is_err()
        );
        state.shutdown_jobs();
    }

    #[test]
    fn the_replace_patch_carries_the_frontends_own_clamps() {
        let layout = Layout {
            key: "k".to_owned(),
            name: "n".to_owned(),
            speakers: vec![
                speaker("L"),
                Speaker {
                    id: String::new(),
                    ..speaker("")
                },
            ],
            radius_m: 0.0,
        };
        let payload = replace_layout_payload(&layout);
        let patch = &payload["replaceLayout"];
        // A zero radius is not a room: it falls back rather than collapsing.
        assert_eq!(patch["radiusM"], 1.0);
        let first = &patch["speakers"][0];
        assert_eq!(first["x"], 1.0, "out-of-cube coordinates are clamped");
        assert_eq!(first["y"], -1.0);
        // A zero distance is not a distance: it falls back to one metre
        // rather than collapsing the speaker onto the listener.
        assert_eq!(first["distance"], 1.0);
        assert_eq!(first["delayMs"], 0.0, "a negative delay is not a delay");
        assert_eq!(first["spatialize"], false);
        // An empty band edge is null, not a 0 Hz corner.
        assert!(first["freqLow"].is_null());
        assert_eq!(first["freqHigh"], 120.0);
        // An unnamed speaker gets its index, so the renderer can address it.
        assert_eq!(patch["speakers"][1]["name"], "spk-1");
    }
}
