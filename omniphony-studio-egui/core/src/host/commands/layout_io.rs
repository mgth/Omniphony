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
/// session that changed (a reconnection included), a profile operation asked
/// here and another profile announced each end it; echoes and snapshots do
/// not. Unlike a [`SessionToken`], one taken while a connection
/// is pending is usable: text can be typed then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftContext {
    request: u64,
    epoch: u64,
    context_generation: u64,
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
    /// A refusal is said in the log.
    ///
    /// What it cannot see is a change another client asked for that the
    /// renderer has made and not yet announced: the renderer is the one to
    /// refuse a command then, and one that checks guards (contract revision
    /// 12) does: what `work` queues leaves as one group, guarded for the
    /// renderer instance and profile generation shown here
    /// (`ControlTx::grouped`, `osc::guard`).
    ///
    /// It is refused as well while something is waited for
    /// (`ProfileSettle`): a profile operation asked here and not answered
    /// yet, or the values of a profile announced (or of a registration
    /// made anew) before the whole snapshot that brings them. A command
    /// already queued or in flight when the renderer changes profile is not
    /// recalled: the renderer refuses it by its guard, or, older than
    /// revision 12, applies it.
    pub fn commit<R>(&self, state: &SharedState, work: impl FnOnce() -> R) -> Option<R> {
        let _applying = state.stats.apply_gate.lock();
        let request = state.connection_request.lock().unwrap();
        {
            let mut live = state.inner.lock().unwrap();
            let changed = live.pending_connection_request.is_some()
                || live.queued_connection_request.is_some()
                || *request != self.request
                || state
                    .stats
                    .connection_epoch
                    .load(std::sync::atomic::Ordering::Relaxed)
                    != self.epoch
                || live.layout_context_generation != self.context_generation
                || live.app.active_profile != self.profile;
            let busy = !changed && fields_wait(state, &live);
            if changed || busy {
                // The field already went back to the renderer's value: say
                // why what was typed is not there.
                // Once a second at most: a slider dragged meanwhile is
                // refused every frame.
                let now = std::time::Instant::now();
                if live
                    .edit_refusal_logged
                    .is_none_or(|at| now.duration_since(at) >= std::time::Duration::from_secs(1))
                {
                    live.edit_refusal_logged = Some(now);
                    live.push_log(
                        "warn",
                        "studio",
                        if busy {
                            "Edit not applied: the renderer was busy; try again in a moment"
                        } else {
                            "Edit not applied: the renderer connection or profile was changing"
                        },
                    );
                }
                return None;
            }
        }
        Some(state.osc_tx.grouped(work))
    }

    /// Whether drafts typed under it still belong to the session and profile
    /// shown (no allocation: asked every frame).
    pub fn is_current(&self, state: &SharedState) -> bool {
        let request = state.connection_request.lock().unwrap();
        let live = state.inner.lock().unwrap();
        *request == self.request
            && state
                .stats
                .connection_epoch
                .load(std::sync::atomic::Ordering::Relaxed)
                == self.epoch
            && live.layout_context_generation == self.context_generation
            && live.app.active_profile == self.profile
    }

    /// Whether the renderer it was taken on is still the one connected
    /// to, whatever its profile became, and no other is being connected
    /// to: what is sent now reaches the renderer it was taken on.
    pub fn same_renderer(&self, state: &SharedState) -> bool {
        let request = state.connection_request.lock().unwrap();
        let live = state.inner.lock().unwrap();
        live.pending_connection_request.is_none()
            && live.queued_connection_request.is_none()
            && *request == self.request
            && state
                .stats
                .connection_epoch
                .load(std::sync::atomic::Ordering::Relaxed)
                == self.epoch
    }

    /// Whether a field's text could be committed now: no connection being
    /// made, and nothing waited for (a profile operation's answer, a
    /// profile's values while registered: [`fields_wait`]). A field that cannot be committed is not to be
    /// typed into (no allocation and no clock: asked every frame).
    pub fn fields_settled(state: &SharedState) -> bool {
        let live = state.inner.lock().unwrap();
        live.pending_connection_request.is_none()
            && live.queued_connection_request.is_none()
            && !fields_wait(state, &live)
    }
}

/// Whether what is typed into a field waits (`ProfileSettle`): for the
/// answer to a profile operation asked here, or for the values of the
/// profile shown while a registration exists. With none there is no
/// renderer to commit over: a field stays usable, as before a renderer was
/// ever reached, and the next registration's session ends what was typed.
fn fields_wait(state: &SharedState, live: &crate::osc::dispatch::Live) -> bool {
    live.profile_settle.operations_waited()
        || (live.profile_settle.values_awaited()
            && state
                .stats
                .registered
                .load(std::sync::atomic::Ordering::Relaxed))
}

/// Run `work` for something bound to the session and profile `owner` was
/// taken under and not to a field's value (a document of the renderer's
/// being saved): refused when either changed and while a connection is being
/// made. The rules
/// of [`DraftContext::commit`] about what `work` may do apply. Returns
/// whether it ran.
pub fn commit_for_profile(state: &SharedState, owner: &DraftContext, work: impl FnOnce()) -> bool {
    owner.commit(state, work).is_some()
}

/// Identity captured when the user starts choosing a layout. A late file read
/// must not replace a different renderer session or profile.
#[derive(Debug)]
pub struct SessionToken {
    eligible: bool,
    request: u64,
    epoch: u64,
    context_generation: u64,
    profile: Option<String>,
}
impl SessionToken {
    pub fn new(state: &SharedState) -> Self {
        let request = *state.connection_request.lock().unwrap();
        let live = state.inner.lock().unwrap();
        Self {
            // As for a field: not while the renderer's answer to a profile
            // operation, or the values of the profile shown, are awaited.
            eligible: live.pending_connection_request.is_none()
                && live.queued_connection_request.is_none()
                && !fields_wait(state, &live),
            request,
            epoch: state
                .stats
                .connection_epoch
                .load(std::sync::atomic::Ordering::Relaxed),
            profile: live.app.active_profile.clone(),
            context_generation: live.layout_context_generation,
        }
    }

    /// A token for a choice started from a picture drawn under `owner` (a
    /// row's button): the session and profile are the ones that picture was
    /// of, not the ones current when the choice starts, which can already
    /// be another's.
    pub fn of_owner(state: &SharedState, owner: &DraftContext) -> Self {
        Self {
            // Not one whose owner already ended: the choice would be
            // refused once made, and is not to be started.
            eligible: owner.is_current(state) && DraftContext::fields_settled(state),
            request: owner.request,
            epoch: owner.epoch,
            context_generation: owner.context_generation,
            profile: owner.profile.clone(),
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
            && live.app.active_profile == self.profile
            && !fields_wait(state, &live)
    }

    /// Keep validation and queuing a session-bound action in one connection
    /// critical section. In particular a DNS worker cannot enqueue Reconnect
    /// between a successful validation and the caller's control message.
    ///
    /// The listener's gate is held as well, as for a draft commit: a
    /// renderer message announcing another profile or session is not
    /// applied between the validation and the caller's last command.
    pub fn with_current<R>(&self, state: &SharedState, work: impl FnOnce() -> R) -> Option<R> {
        let _applying = state.stats.apply_gate.lock();
        let request = state.connection_request.lock().unwrap();
        {
            let live = state.inner.lock().unwrap();
            if !self.eligible
                || live.pending_connection_request.is_some()
                || live.queued_connection_request.is_some()
                || *request != self.request
                || state
                    .stats
                    .connection_epoch
                    .load(std::sync::atomic::Ordering::Relaxed)
                    != self.epoch
                || live.layout_context_generation != self.context_generation
                || live.app.active_profile != self.profile
                // Completed while a profile operation's answer is awaited:
                // the renderer may already run another profile.
                || fields_wait(state, &live)
            {
                return None;
            }
        }
        Some(state.osc_tx.grouped(work))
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
        let _applying = state.stats.apply_gate.lock();
        let request = state.connection_request.lock().unwrap();
        let mut live = state.inner.lock().unwrap();
        if !self.eligible
            || live.pending_connection_request.is_some()
            || live.queued_connection_request.is_some()
            || *request != self.request
            || state
                .stats
                .connection_epoch
                .load(std::sync::atomic::Ordering::Relaxed)
                != self.epoch
            || live.layout_context_generation != self.context_generation
            || live.app.active_profile != self.profile
            || fields_wait(state, &live)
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
        drop(live);
        // Keep the connection-intent lock until both commands are queued, so
        // a concurrent reconnect cannot split the replacement and its apply.
        state
            .osc_tx
            .grouped(|| super::speakers::apply_layout_document(state, payload));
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

    fn shown_speakers(state: &SharedState, speakers: Vec<Speaker>) {
        let mut live = state.inner.lock().unwrap();
        live.app.layouts = vec![Layout {
            key: "shown".into(),
            name: "Shown".into(),
            speakers,
            radius_m: 1.0,
        }];
        live.app.selected_layout_key = Some("shown".into());
    }

    /// A rename is followed message by message: its answer, then a layout
    /// replaced with its own speaker of the first name at the same place,
    /// both applied between two frames, end it. The field drawn next is
    /// another speaker's, though it shows a name of the sequence.
    #[test]
    fn a_layout_replaced_between_two_frames_ends_the_rename() {
        use crate::host::commands::speakers::{name_field, rename_speaker_shown};
        let (state, _rx) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        let message = |name: &str| {
            shown_speakers(&state, vec![speaker(name)]);
            state.inner.lock().unwrap().follow_speaker_rename();
        };
        shown_speakers(&state, vec![speaker("Left")]);
        assert_eq!(name_field(&state, 0, "Left"), ("Left".into(), false));
        assert!(rename_speaker_shown(&state, 0, "Left", "Leftx".into()));
        // Drawn before any answer, then after the answer: the same field.
        assert_eq!(name_field(&state, 0, "Left"), ("Left".into(), false));
        message("Leftx");
        assert_eq!(name_field(&state, 0, "Leftx"), ("Left".into(), false));
        // The answer and the replacement, no frame between them.
        assert!(rename_speaker_shown(&state, 0, "Leftx", "Leftz".into()));
        message("Leftz");
        message("Leftx");
        assert_eq!(name_field(&state, 0, "Leftx"), ("Leftx".into(), true));
        assert_eq!(name_field(&state, 0, "Leftx"), ("Leftx".into(), false));
    }

    /// The speaker shown is followed from the moment its field is drawn:
    /// one that left the place between two frames, before anything was
    /// submitted, takes the text being typed with it, and a file being
    /// chosen for it is not given to the speaker of the same name that
    /// took the place.
    #[test]
    fn a_speaker_that_left_its_place_takes_its_draft_and_its_choice_with_it() {
        use crate::host::commands::speakers::{
            name_field, speaker_correction_filter_chosen, speaker_row,
        };
        let (state, rx) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        let message = |name: &str| {
            shown_speakers(&state, vec![speaker(name)]);
            state.inner.lock().unwrap().follow_speaker_rename();
        };
        let file = || "/f.wav".to_owned();
        shown_speakers(&state, vec![speaker("Left")]);
        assert_eq!(name_field(&state, 0, "Left"), ("Left".into(), false));
        let row = speaker_row(&state);
        // The same layout said again changes nothing.
        message("Left");
        assert_eq!(name_field(&state, 0, "Left"), ("Left".into(), false));
        assert!(speaker_correction_filter_chosen(
            &state,
            0,
            "Left",
            row,
            file()
        ));
        assert_eq!(rx.try_iter().count(), 1);
        // Another speaker, then one of the same name, no frame between.
        message("Sub");
        message("Left");
        assert_eq!(name_field(&state, 0, "Left"), ("Left".into(), true));
        assert!(!speaker_correction_filter_chosen(
            &state,
            0,
            "Left",
            row,
            file()
        ));
        assert_eq!(rx.try_iter().count(), 0);
    }

    /// The names followed for a speaker are bounded, whatever is asked
    /// and never answered.
    #[test]
    fn the_names_followed_for_a_speaker_are_bounded() {
        use crate::host::commands::speakers::rename_speaker_shown;
        let (state, _rx) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        shown_speakers(&state, vec![speaker("Left")]);
        for n in 0..32 {
            assert!(rename_speaker_shown(&state, 0, "Left", format!("L{n}")));
        }
        let live = state.inner.lock().unwrap();
        assert_eq!(live.speaker_rename.as_ref().map(|r| r.2.len()), Some(8));
    }

    /// An edit addressed by a place is for the speaker that was shown
    /// there: a file chosen or removed, a name typed, are not given to
    /// another one found at that place, nor to a list become read-only.
    #[test]
    fn an_edit_by_place_is_for_the_speaker_that_was_shown_there() {
        use crate::host::commands::speakers::{
            rename_speaker_shown, speaker_correction_filter_for,
        };
        let (state, rx) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        shown_speakers(&state, vec![speaker("Sub"), speaker("R")]);
        let file = || Some("/f.wav".to_owned());
        assert!(!speaker_correction_filter_for(&state, 0, "Left", file()));
        assert!(!speaker_correction_filter_for(&state, 0, "Left", None));
        assert!(!speaker_correction_filter_for(&state, 2, "R", file()));
        assert!(!rename_speaker_shown(&state, 0, "Left", "Leftx".into()));
        assert_eq!(rx.try_iter().count(), 0);

        assert!(speaker_correction_filter_for(&state, 1, "R", file()));
        assert!(speaker_correction_filter_for(&state, 1, "R", None));
        assert!(rename_speaker_shown(&state, 0, "Sub", "Subx".into()));
        assert!(rx.try_iter().count() > 0);

        // The same speaker at the same place, in a list that is no longer
        // to be edited (a BRIR's own layout is shown).
        state.inner.lock().unwrap().app.brir_speakers = Some(vec![speaker("Sub"), speaker("R")]);
        assert!(!speaker_correction_filter_for(&state, 1, "R", file()));
        assert!(!speaker_correction_filter_for(&state, 1, "R", None));
        assert!(!rename_speaker_shown(&state, 0, "Sub", "Subx".into()));
        assert_eq!(rx.try_iter().count(), 0);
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

    /// A choice started from a row is for the session and profile the row
    /// was drawn under: with another profile announced before the choice
    /// starts, a token taken then would be that other profile's.
    #[test]
    fn a_choice_started_from_a_picture_is_for_the_picture_s_owner() {
        let state = super::super::tests::state();
        shown(&state, "A");
        let drawn_under = DraftContext::of(&state);
        assert_eq!(
            SessionToken::of_owner(&state, &drawn_under).with_current(&state, || 7),
            Some(7)
        );
        announce(&state, "B");
        let token = SessionToken::of_owner(&state, &drawn_under);
        assert!(!token.is_current(&state));
        assert_eq!(token.with_current(&state, || 7), None);
        // Nor is one started while a connection is being made, also when
        // the connection ends where it began.
        let state = super::super::tests::state();
        shown(&state, "A");
        let drawn_under = DraftContext::of(&state);
        state.inner.lock().unwrap().queued_connection_request = Some(1);
        let token = SessionToken::of_owner(&state, &drawn_under);
        state.inner.lock().unwrap().queued_connection_request = None;
        assert_eq!(token.with_current(&state, || 7), None);
    }

    /// A file choice made while a profile operation's answer is awaited is
    /// refused, as a field's commit is, also when nothing bumped the context
    /// generation; and none is started in that window.
    #[test]
    fn a_file_choice_waits_for_a_profile_operation_s_answer() {
        let state = super::super::tests::state();
        shown(&state, "A");
        let token = SessionToken::new(&state);
        assert!(token.is_current(&state));
        state.inner.lock().unwrap().profile_settle.asked(
            crate::osc::dispatch::ProfileOp::Switch("B".into()),
            std::time::Instant::now(),
        );
        assert!(!token.is_current(&state));
        assert_eq!(token.with_current(&state, || 7), None);
        assert!(!SessionToken::new(&state).is_current(&state));
        let drawn_under = DraftContext::of(&state);
        assert!(!SessionToken::of_owner(&state, &drawn_under).is_current(&state));
    }

    /// A refusal says which it was: a wait under the same session and
    /// profile is the renderer being busy, a change of either is not; and
    /// a slider refused every frame is logged once a second at most.
    #[test]
    fn a_refusal_says_busy_for_a_wait_and_changing_for_a_change() {
        let refusals = |state: &SharedState| {
            state
                .inner
                .lock()
                .unwrap()
                .log
                .iter()
                .filter(|line| line.message.starts_with("Edit not applied"))
                .map(|line| line.message.clone())
                .collect::<Vec<_>>()
        };
        let state = super::super::tests::state();
        shown(&state, "A");
        let context = DraftContext::of(&state);
        state.inner.lock().unwrap().profile_settle.asked(
            crate::osc::dispatch::ProfileOp::Switch("B".into()),
            std::time::Instant::now(),
        );
        for _ in 0..5 {
            assert_eq!(context.commit(&state, || ()), None);
        }
        let said = refusals(&state);
        assert_eq!(said.len(), 1, "once a second at most: {said:?}");
        assert!(said[0].contains("busy"), "{said:?}");

        let state = super::super::tests::state();
        shown(&state, "A");
        let context = DraftContext::of(&state);
        shown(&state, "B");
        assert_eq!(context.commit(&state, || ()), None);
        let said = refusals(&state);
        assert_eq!(said.len(), 1);
        assert!(said[0].contains("changing"), "{said:?}");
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
                // The listener is another thread, and waits; the commit's
                // own thread may take the gate again.
                std::thread::scope(|scope| {
                    scope
                        .spawn(|| state.stats.apply_gate.try_lock().is_none())
                        .join()
                        .unwrap()
                }),
                // The model itself is free: the commands lock it.
                state.inner.try_lock().is_ok(),
            )
        });
        assert_eq!(held, Some((true, true, true)));
        std::thread::scope(|scope| {
            scope
                .spawn(|| assert!(state.stats.apply_gate.try_lock().is_some()))
                .join()
                .unwrap()
        });
    }

    /// A frame that holds the gate commits without waiting for itself, and
    /// the listener still waits until the frame gives the gate back: no
    /// renderer message is applied between a frame's input and its last
    /// command.
    #[test]
    fn a_frame_holds_the_gate_through_its_commits() {
        let state = super::super::tests::state();
        let free = |state: &SharedState| {
            std::thread::scope(|scope| {
                scope
                    .spawn(|| state.stats.apply_gate.try_lock().is_some())
                    .join()
                    .unwrap()
            })
        };
        state.hold_picture();
        state.hold_picture();
        let context = DraftContext::of(&state);
        assert_eq!(context.commit(&state, || free(&state)), Some(false));
        let token = SessionToken::of_owner(&state, &context);
        assert_eq!(token.with_current(&state, || ()), Some(()));
        assert!(!free(&state), "a commit's end is not the frame's");
        state.release_picture();
        assert!(free(&state), "asked twice, the frame held it once");
        state.release_picture();
        assert!(free(&state));
    }

    /// What the listener applies waits for the frame, and goes through
    /// once it ended.
    #[test]
    fn the_listener_waits_for_the_frame_to_end() {
        let state = super::super::tests::state();
        state.hold_picture();
        let applied = std::sync::atomic::AtomicBool::new(false);
        let reached = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                reached.store(true, std::sync::atomic::Ordering::SeqCst);
                let _applying = state.stats.apply_gate.lock();
                state.inner.lock().unwrap().app.active_profile = Some("B".into());
                applied.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            let during = DraftContext::of(&state);
            while !reached.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::yield_now();
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(!applied.load(std::sync::atomic::Ordering::SeqCst));
            assert!(during.is_current(&state));
            state.release_picture();
        });
        assert!(applied.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// A document of the renderer's is saved to the session and profile it
    /// was opened from, or not at all: the same profile name on another
    /// renderer, another profile, a switch asked here.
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
            ("a switch asked here", |s| {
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
        shown(&state, "A");
        let owner = DraftContext::of(&state);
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

    /// The renderer's registration says the revision it speaks.
    fn speaks(state: &SharedState, revision: Option<u32>) {
        let value = match revision {
            Some(revision) => format!(r#"{{"contractRevision":{revision}}}"#),
            None => "{}".to_owned(),
        };
        crate::osc::dispatch::apply_event(
            &mut state.inner.lock().unwrap(),
            crate::osc::parser::OscEvent::StateCapabilities { value },
        );
    }

    fn registered(state: &SharedState, registered: bool) {
        state
            .stats
            .registered
            .store(registered, std::sync::atomic::Ordering::Relaxed);
    }

    fn refusal(state: &SharedState, message: &str) {
        crate::osc::dispatch::apply_event(
            &mut state.inner.lock().unwrap(),
            crate::osc::parser::OscEvent::StateConfigSaveError {
                message: message.to_owned(),
            },
        );
    }

    fn held(state: &SharedState) -> bool {
        let held = !DraftContext::fields_settled(state);
        assert_eq!(
            held,
            DraftContext::of(state).commit(state, || ()).is_none(),
            "a field disabled is a commit refused, and back"
        );
        assert_eq!(
            held,
            crate::host::commands::profiles::Snapshot::read(state).busy
        );
        held
    }

    /// What a commit queues leaves as one group, issued under what the
    /// commit validated: one guarded bundle, applied whole or not at all.
    /// A session-bound action ([`SessionToken::with_current`]) is the same.
    #[test]
    fn a_commit_queues_one_group_under_the_owner_it_validated() {
        use crate::osc::{Control, Issued, Owner};
        let (state, sent) = super::super::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        registered(&state, true);
        speaks(&state, Some(crate::osc_contract::CONTRACT_REVISION));
        generation(&state, 1, true, 0, 1);
        shown(&state, "A");
        let a = Issued::Guarded(Owner {
            instance_epoch: 7,
            profile_generation: 3,
        });
        state.stats.issue.set(a, 0);
        let send = |value: f32| {
            crate::host::commands::send_control(
                &state.osc_tx,
                crate::host::commands::OscControlMsg::SendFloat {
                    address: crate::osc_contract::CONTROL_ROOM_RATIO_REAR.to_string(),
                    value,
                },
            )
        };
        let context = DraftContext::of(&state);
        assert!(
            context
                .commit(&state, || {
                    send(1.0);
                    send(2.0);
                })
                .is_some()
        );
        let queued = sent.try_recv_queued().unwrap();
        assert_eq!(queued.issued, a);
        let Control::SendGroup { messages } = queued.control else {
            panic!("one group: {:?}", queued.control);
        };
        assert_eq!(messages.len(), 2);
        assert!(sent.try_recv_queued().is_err());

        let token = SessionToken::new(&state);
        assert!(
            token
                .with_current(&state, || {
                    send(3.0);
                    send(4.0);
                })
                .is_some()
        );
        assert!(matches!(
            sent.try_recv_queued().unwrap().control,
            Control::SendGroup { .. }
        ));
    }

    /// Time releases nothing from a renderer that counts its state: past the
    /// patience it is asked for its state, at once and once per wait, and
    /// fields, commits and profile actions stay held until a whole snapshot
    /// answers.
    #[test]
    fn a_wait_that_lasts_asks_the_renderer_and_holds_until_it_answers() {
        use crate::osc::Control;
        let (state, sent) = super::super::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        registered(&state, true);
        speaks(&state, Some(crate::osc_contract::CONTRACT_REVISION));
        generation(&state, 1, true, 0, 1);
        shown(&state, "A");
        assert!(!held(&state));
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
        assert!(held(&state));
        assert!(tick(0).next.is_some());
        assert_eq!(refreshes(), 0);
        let asked = tick(60);
        assert!(asked.next.is_none() && !asked.changed);
        assert_eq!(refreshes(), 1, "asked at once, not at the next packet");
        assert!(state.read().state_sync.is_stale());
        assert_eq!(tick(120).next, None);
        assert_eq!(refreshes(), 0, "once per wait");
        assert!(held(&state));
        // The end marker of a snapshot that lost a part ends nothing.
        generation(&state, 2, true, 1, 2);
        snapshot_complete(&state);
        assert!(held(&state));
        // A's snapshot again, whole: the switch was not done, nothing waits.
        generation(&state, 2, true, 0, 1);
        shown(&state, "A");
        assert!(!held(&state));

        // A refusal that cannot be attributed asks for the state behind
        // what was queued before it, never ahead: on the control channel,
        // by the services' clock, not by the listener at once.
        super::super::profiles::control_profile_switch(&state, "B".into(), false);
        super::super::profiles::control_profile_create(&state, "C".into());
        refusal(&state, "profile operation failed to save config: read-only");
        assert!(
            !state.read().state_sync.is_stale(),
            "the listener does not ask ahead of the queue"
        );
        assert!(held(&state));
        assert!(tick(0).next.is_none());
        let order: Vec<String> = sent
            .try_iter()
            .map(|control| match control {
                Control::Send { address, .. } => address,
                Control::RefreshState => "refresh".into(),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            order,
            [
                crate::osc_contract::CONTROL_PROFILE_SWITCH,
                crate::osc_contract::CONTROL_PROFILE_CREATE,
                "refresh"
            ]
        );
        generation(&state, 3, true, 0, 1);
        snapshot_complete(&state);
        assert!(!held(&state));
    }

    /// With no registration there is no renderer to commit a field over:
    /// the wait for values made by a connection or a registration that
    /// ended leaves fields usable, as before a renderer was ever reached,
    /// and holds profile actions only. Registered again, the fields wait
    /// for that renderer's snapshot.
    #[test]
    fn without_a_registration_fields_stay_usable_and_profile_actions_wait() {
        let state = super::super::tests::state();
        crate::osc::reset_connection_model_for_test(&mut state.inner.lock().unwrap());
        assert!(DraftContext::fields_settled(&state));
        assert!(DraftContext::of(&state).commit(&state, || ()).is_some());
        assert!(crate::host::commands::profiles::Snapshot::read(&state).busy);
        let owner = DraftContext::of(&state);
        assert!(!crate::host::commands::profiles::apply_for(
            &state,
            &owner,
            crate::host::commands::profiles::Action::Switch("B".into())
        ));
        registered(&state, true);
        assert!(held(&state));
        shown(&state, "A");
        assert!(!held(&state));
    }

    /// A renderer that predates the state generation, as its registration
    /// said (no revision in its capabilities, or none sent before its
    /// snapshot ended), cannot be asked again: the wait is given up when it
    /// has lasted, and at once on any refusal of one of ours.
    #[test]
    fn a_legacy_renderer_has_the_wait_given_up_on_time_or_on_any_refusal() {
        for capabilities in [Some(None), None] {
            let (state, sent) = super::super::tests::state_with_outbox(std::sync::Arc::new(|| {}));
            registered(&state, true);
            if let Some(revision) = capabilities {
                speaks(&state, revision);
            }
            shown(&state, "A");
            assert_eq!(state.read().engine_counts_state(), Some(false));
            super::super::profiles::control_profile_switch(&state, "Gone".into(), false);
            assert!(held(&state));
            let later = std::time::Instant::now() + std::time::Duration::from_secs(60);
            let tick = crate::host::services::profile_settle::tick(&state, later);
            assert!(tick.changed && tick.next.is_none());
            assert!(!held(&state));
            assert!(
                !sent
                    .try_iter()
                    .any(|control| matches!(control, crate::osc::Control::RefreshState))
            );
            // A refusal that names none, or another operation of ours, is
            // all a legacy renderer will say: the wait ends with it.
            for message in [
                "profile operation failed to save config: read-only",
                "profile operation 'C' refused: exists",
            ] {
                super::super::profiles::control_profile_switch(&state, "B".into(), false);
                super::super::profiles::control_profile_create(&state, "C".into());
                assert!(held(&state));
                refusal(&state, message);
                assert!(!held(&state), "{message}");
            }
            // Another client's refusal is not ours: it ends nothing.
            super::super::profiles::control_profile_switch(&state, "B".into(), false);
            refusal(&state, "profile switch 'D' refused: layout unavailable");
            refusal(&state, "config save failed: read-only");
            assert!(held(&state));
        }
    }

    /// The revision is the registration's, not inferred from what the model
    /// holds: after a registration ends or a connection is made anew it is
    /// not known, a renderer not known yet is asked like a recent one (its
    /// wait is not given up), and the next registration says it again.
    #[test]
    fn the_engine_revision_is_known_from_its_registration() {
        let (state, sent) = super::super::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        registered(&state, true);
        speaks(&state, Some(1));
        assert_eq!(state.read().engine_counts_state(), Some(true));
        crate::osc::reset_connection_model_for_test(&mut state.inner.lock().unwrap());
        assert_eq!(state.read().engine_counts_state(), None);
        assert!(
            held(&state),
            "nothing is committed over what the model kept"
        );
        let later = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let tick = crate::host::services::profile_settle::tick(&state, later);
        assert!(!tick.changed, "not given up");
        assert!(
            sent.try_iter()
                .any(|control| matches!(control, crate::osc::Control::RefreshState))
        );
        assert!(held(&state));
        speaks(&state, Some(1));
        generation(&state, 1, true, 0, 1);
        shown(&state, "A");
        assert_eq!(state.read().engine_counts_state(), Some(true));
        assert!(!held(&state));
        // Revision 0 said, or nothing said before the snapshot's end.
        speaks(&state, Some(0));
        assert_eq!(state.read().engine_counts_state(), Some(false));
        crate::osc::reset_connection_model_for_test(&mut state.inner.lock().unwrap());
        snapshot_complete(&state);
        assert_eq!(state.read().engine_counts_state(), Some(false));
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
