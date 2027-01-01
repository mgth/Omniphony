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
    let mut layout = layouts::load_layout_file(Path::new(trimmed))?;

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

/// Identity captured when the user starts choosing a layout. A late file read
/// must not replace a different renderer session or profile. Equal tokens
/// mean the same editing context, so a view can key a field's identity (and
/// its undo history) on one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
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
            eligible: live.pending_connection_request.is_none()
                && live.queued_connection_request.is_none(),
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
            && live.app.active_profile == self.profile
    }

    /// Keep validation and queuing a session-bound action in one connection
    /// critical section. In particular a DNS worker cannot enqueue Reconnect
    /// between a successful validation and the caller's control message.
    ///
    /// What `work` sends is issued for the renderer and profile shown when it
    /// was validated: one that changes in between refuses it.
    pub fn with_current<R>(&self, state: &SharedState, work: impl FnOnce() -> R) -> Option<R> {
        state.pinned(|| self.while_current(state, work))
    }

    fn while_current<R>(&self, state: &SharedState, work: impl FnOnce() -> R) -> Option<R> {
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
            {
                return None;
            }
        }
        Some(work())
    }

    /// `work`, which sends a path picked here, if the session is still the
    /// one the picker was opened for and the engine shares this machine's
    /// file system, as the pickers decide it
    /// ([`super::engine_files::engine_shares_files_now`]).
    pub fn with_local_target<R>(&self, state: &SharedState, work: impl FnOnce() -> R) -> Option<R> {
        self.with_current(state, || {
            let local = super::engine_files::engine_shares_files_now(state);
            if local { Some(work()) } else { None }
        })
        .flatten()
    }

    /// Runs on the application thread after the worker returns. Filesystem
    /// access is already finished; only validation/model/ordered commands remain.
    pub fn apply(self, state: &SharedState, layout: Layout) -> Result<(), String> {
        state.pinned(|| self.apply_current(state, layout))
    }

    fn apply_current(self, state: &SharedState, mut layout: Layout) -> Result<(), String> {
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
        let mut layout = layouts::load_layout_file(&path)?;
        if remember && let Some(parent) = path.parent() {
            remember_import_dir(&host, parent);
        }
        resolve_imported_filters(&host, &path, &mut layout)?;
        Ok(layout)
    })
}

/// Whether `name` is a bare file name, as a store names a file (no folder,
/// no drive): what the engine looks up in its store rather than on its disk.
fn is_bare_name(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', ':'])
}

/// Whether `path` is written for another system than this one: a drive or a
/// backslash on Unix, a Unix root on Windows. A layout exported there.
fn foreign_path(path: &str) -> bool {
    let path = path.trim();
    if cfg!(windows) {
        path.starts_with('/') && !path.starts_with("//")
    } else {
        path.contains('\\') || path.as_bytes().get(1) == Some(&b':')
    }
}

/// How long an import waits for the engine to list its filter store.
const STORE_LISTING_PATIENCE: std::time::Duration = std::time::Duration::from_secs(5);

/// The files of the engine's `store` as it lists them now: asked for, then
/// awaited on this worker for up to `patience`. `None` when no list came.
fn fresh_store_listing(
    state: &SharedState,
    store: &str,
    patience: std::time::Duration,
) -> Option<std::collections::HashSet<String>> {
    // What an earlier list said may be another engine's, or out of date:
    // not taken for an answer, but put back if none comes (what the panels
    // show of the store).
    let earlier = state.inner.lock().unwrap().engine_files.remove(store);
    super::engine_files::request_list(state, store);
    let deadline = std::time::Instant::now() + patience;
    loop {
        {
            let mut inner = state.inner.lock().unwrap();
            if let Some(files) = inner.engine_files.get(store) {
                return Some(files.iter().map(|file| file.name.clone()).collect());
            }
            if std::time::Instant::now() >= deadline {
                if let Some(earlier) = earlier {
                    inner.engine_files.insert(store.to_owned(), earlier);
                }
                return None;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Check the correction filters an imported layout names against what the
/// engine can read, before anything is submitted or selected: on a worker,
/// as it waits for the engine. Nothing is read or sent from this machine on
/// the layout's say: a layout is a document someone else may have written,
/// and only a file the user picks is ever uploaded.
///
/// - Sharing this machine's file system, the engine reads them where they
///   are: a relative path is made absolute against the layout file's folder
///   (the engine would take it against its own working directory); a path
///   written for another system is left as it is.
/// - An engine with no stores (before contract revision 13), or none
///   connected, gets the layout as it is, as before.
/// - Otherwise it takes only names its `filters` store holds (also an
///   engine on this machine that cannot read this Studio's files, in a
///   container say, though it would take a path from here). Every
///   reference is checked against the store as the engine lists it now, all
///   at once, and the import is refused before anything changes, naming each
///   speaker and file, when any is a path or a name the store lacks: the
///   engine would refuse the whole layout after Studio selected it. Names
///   are compared exactly: a name differing only in case, which an engine
///   on Windows would find, is refused too (the safe side). Only an admin
///   sets filters from another machine; anyone else is refused at once.
fn resolve_imported_filters(
    state: &std::sync::Arc<SharedState>,
    layout_file: &Path,
    layout: &mut Layout,
) -> Result<(), String> {
    resolve_imported_filters_within(state, layout_file, layout, STORE_LISTING_PATIENCE)
}

fn resolve_imported_filters_within(
    state: &SharedState,
    layout_file: &Path,
    layout: &mut Layout,
    patience: std::time::Duration,
) -> Result<(), String> {
    use super::engine_files::{self, STORE_FILTERS};
    let folder = layout_file.parent().unwrap_or(Path::new("."));
    let filters: Vec<(usize, String)> = layout
        .speakers
        .iter()
        .enumerate()
        .filter_map(|(index, speaker)| {
            speaker
                .correction_filter
                .as_deref()
                .map(str::trim)
                .filter(|filter| !filter.is_empty())
                .map(|filter| (index, filter.to_owned()))
        })
        .collect();
    if filters.is_empty() {
        return Ok(());
    }
    if engine_files::engine_shares_files(state) {
        for (index, filter) in filters {
            if Path::new(&filter).is_relative() && !is_bare_name(&filter) && !foreign_path(&filter)
            {
                layout.speakers[index].correction_filter =
                    Some(folder.join(&filter).to_string_lossy().into_owned());
            }
        }
        return Ok(());
    }
    if !engine_files::can_use_picked_files(state) {
        return Ok(());
    }
    // Only an admin sets correction filters from another machine (the
    // engine's remote policy), and only an admin is given the store's list:
    // anyone else is told so now, not after waiting for a list.
    let role = state.stats.remote.session().role;
    let on_this_machine = state
        .stats
        .target
        .lock()
        .unwrap()
        .is_some_and(|target| super::remote::target_on_this_machine(state, target));
    match role.as_deref() {
        Some("admin") => {}
        None if on_this_machine => {}
        other => {
            return Err(format!(
                "Layout import refused: it names correction filters, which only an admin can \
                 set from another machine; this Studio is {}",
                match other {
                    Some(role) => format!("paired with the engine as {role}"),
                    None => "not paired with the engine".to_owned(),
                }
            ));
        }
    }
    let Some(stored) = fresh_store_listing(state, STORE_FILTERS, patience) else {
        return Err(
            "Layout import refused: the engine did not list its correction filters, so the \
             layout's could not be checked"
                .into(),
        );
    };
    let missing: Vec<String> = filters
        .iter()
        .filter(|(_, filter)| !(is_bare_name(filter) && stored.contains(filter.as_str())))
        .map(|(index, filter)| format!("speaker {}: {filter}", layout.speakers[*index].id))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(format!(
        "Layout import refused: the engine does not have these correction filters, and Studio \
         sends a file only when you pick it. Remove them from the layout file (or name filters \
         the engine has), import it, then choose those speakers' files with the file picker. {}",
        missing.join("; ")
    ))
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

    fn fixture_layout() -> Layout {
        Layout {
            key: "test".into(),
            name: "Test".into(),
            speakers: vec![speaker("L")],
            radius_m: 1.0,
        }
    }
    /// What is received between the validation and the send does not make a
    /// command newer than what was validated, whichever way in it took.
    #[test]
    fn validated_work_is_issued_for_what_it_was_validated_against() {
        use crate::host::commands::engine_files::{choose, upload_ticket};
        use crate::host::commands::tests::{announce_guarding, state_with_outbox};
        use crate::osc::Setting;
        let (state, rx) = state_with_outbox(std::sync::Arc::new(|| {}));
        let mut generation = 1;
        let mut issued = |validated: &dyn Fn(&SharedState, &dyn Fn())| {
            announce_guarding(&state, 1, generation);
            let before = state.osc_tx.issued();
            generation += 1;
            validated(&state, &|| {
                announce_guarding(&state, 1, generation);
                crate::host::commands::engine::control_restart(&state);
            });
            assert_ne!(state.osc_tx.issued(), before);
            assert_eq!(rx.next().unwrap().issued, before);
        };
        issued(&|state, send| {
            let token = SessionToken::new(state);
            assert!(token.with_current(state, send).is_some());
        });
        issued(&|state, send| {
            let ticket = upload_ticket(state, Setting::Hrir);
            assert!(ticket.select_if_latest(state, send));
        });
        issued(&|state, send| {
            let ticket = choose(state, Setting::Hrir, |ticket| ticket);
            assert!(ticket.enact(state, send));
        });
    }

    /// Another engine with the same profile name, its state heard before its
    /// heartbeat acknowledgement: what was being edited is not its.
    #[test]
    fn another_engine_instance_ends_the_editing_context() {
        use crate::host::commands::tests::announce_guarding;
        let state = crate::host::commands::tests::state();
        announce_guarding(&state, 1, 1);
        let token = SessionToken::new(&state);
        announce_guarding(&state, 1, 1);
        assert!(token.is_current(&state), "a repeated announcement");
        announce_guarding(&state, 2, 1);
        assert!(!token.is_current(&state));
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
                    let session = state.connection_request.lock().unwrap();
                    super::super::profiles::send_switch(&state, &session, "another".into(), false);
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

    /// An imported layout whose correction filters the engine could not
    /// read from here is refused before it is selected or sent: a path to
    /// nothing on this machine, for an engine with stores. A bare name with
    /// no file beside the layout goes as it is (a name of the engine's
    /// store); an engine with no stores gets the layout as it is; one that
    /// shares this file system gets relative paths made absolute against the
    /// layout's folder.
    #[test]
    fn an_imported_layout_names_only_filters_the_engine_can_read() {
        let state = std::sync::Arc::new(super::super::tests::state());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.json");
        let wait = std::time::Duration::from_secs(10);
        let import = |filter: &str| {
            let mut layout = fixture_layout();
            layout.speakers[0].correction_filter = Some(filter.to_owned());
            write_export(&state, path.clone(), layout)
                .recv_timeout(wait)
                .unwrap()
                .unwrap();
            read_import(&state, path.clone(), false)
                .recv_timeout(wait)
                .unwrap()
        };
        let missing = dir.path().join("gone").join("room.wav");
        let missing = missing.to_str().unwrap();
        // No engine, or one without stores: as before.
        assert_eq!(
            import(missing).unwrap().speakers[0]
                .correction_filter
                .as_deref(),
            Some(missing)
        );
        // An engine with stores on another machine: every reference is
        // checked against its store as listed now (see the test below).
        state.inner.lock().unwrap().app.producer_capabilities =
            Some(serde_json::json!({ "contractRevision": 13 }));

        // On this machine: a relative path is the layout folder's.
        *state.stats.target.lock().unwrap() = Some("127.0.0.1:9000".parse().unwrap());
        let shared = import("filters/room.wav").unwrap();
        assert_eq!(
            shared.speakers[0].correction_filter.as_deref(),
            Some(dir.path().join("filters/room.wav").to_str().unwrap())
        );
        assert_eq!(
            import("room.wav").unwrap().speakers[0]
                .correction_filter
                .as_deref(),
            Some("room.wav"),
            "a bare name is the engine's store's"
        );
        if !cfg!(windows) {
            assert_eq!(
                import(r"C:\x\room.wav").unwrap().speakers[0]
                    .correction_filter
                    .as_deref(),
                Some(r"C:\x\room.wav"),
                "another system's path is left alone"
            );
        }
    }

    /// For an engine with stores that does not share this file system, an
    /// imported layout goes through only when every filter it names is in
    /// the engine's store as listed now; otherwise it is refused before
    /// anything changes, naming every speaker and file at once, and nothing
    /// is read or sent from this machine on the layout's say (a file the
    /// layout names that exists here stays unread). No list, no import.
    #[test]
    fn an_imported_layout_is_checked_whole_against_the_engines_store() {
        use crate::model::engine_files::EngineFile;
        let state = std::sync::Arc::new(super::super::tests::state());
        state.inner.lock().unwrap().app.producer_capabilities =
            Some(serde_json::json!({ "contractRevision": 13 }));
        let dir = tempfile::tempdir().unwrap();
        let layout_file = dir.path().join("layout.json");
        let here = dir.path().join("secret.wav");
        std::fs::write(&here, b"RIFF").unwrap();
        let layout_with = |filters: &[Option<&str>]| {
            let mut layout = fixture_layout();
            let template = layout.speakers[0].clone();
            layout.speakers = filters
                .iter()
                .enumerate()
                .map(|(index, filter)| {
                    let mut speaker = template.clone();
                    speaker.id = format!("S{index}");
                    speaker.correction_filter = filter.map(str::to_owned);
                    speaker
                })
                .collect();
            layout
        };
        let short = std::time::Duration::from_millis(50);

        // A pairing other than an admin's: refused at once.
        state.stats.remote.set_session(crate::osc::secure::Session {
            role: Some("operator".into()),
            error: None,
        });
        let mut layout = layout_with(&[Some("room.wav")]);
        let refused =
            resolve_imported_filters_within(&state, &layout_file, &mut layout, short).unwrap_err();
        assert!(refused.contains("only an admin"), "{refused}");
        state.stats.remote.set_session(crate::osc::secure::Session {
            role: Some("admin".into()),
            error: None,
        });

        // No list from the engine: refused, even with an earlier list that
        // had the file (another engine's, or out of date), which is kept for
        // the panels.
        state.inner.lock().unwrap().engine_files.insert(
            crate::host::commands::engine_files::STORE_FILTERS.to_owned(),
            vec![EngineFile {
                name: "room.wav".into(),
                bytes: 4,
            }],
        );
        let mut layout = layout_with(&[Some("room.wav")]);
        let refused =
            resolve_imported_filters_within(&state, &layout_file, &mut layout, short).unwrap_err();
        assert!(refused.contains("did not list"), "{refused}");
        assert!(
            state
                .read()
                .engine_files
                .contains_key(crate::host::commands::engine_files::STORE_FILTERS)
        );

        // The engine lists `room.wav` while the import waits.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let lister = {
            let state = state.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    state.inner.lock().unwrap().engine_files.insert(
                        crate::host::commands::engine_files::STORE_FILTERS.to_owned(),
                        vec![EngineFile {
                            name: "room.wav".into(),
                            bytes: 4,
                        }],
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            })
        };
        let patience = std::time::Duration::from_secs(5);
        let mut layout = layout_with(&[Some("room.wav"), None, Some("room.wav")]);
        let before = layout.clone();
        resolve_imported_filters_within(&state, &layout_file, &mut layout, patience).unwrap();
        let filters = |layout: &Layout| {
            layout
                .speakers
                .iter()
                .map(|speaker| speaker.correction_filter.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            filters(&layout),
            filters(&before),
            "held names go as they are"
        );

        let mut layout = layout_with(&[
            Some("room.wav"),
            Some(here.to_str().unwrap()),
            Some("secret.wav"),
            Some("other.wav"),
        ]);
        let before = layout.clone();
        let refused = resolve_imported_filters_within(&state, &layout_file, &mut layout, patience)
            .unwrap_err();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        lister.join().unwrap();
        assert!(refused.starts_with("Layout import refused"), "{refused}");
        for named in ["S1", "S2: secret.wav", "S3: other.wav"] {
            assert!(refused.contains(named), "{named}: {refused}");
        }
        assert!(!refused.contains("S0"), "{refused}");
        assert_eq!(filters(&layout), filters(&before), "nothing rewritten");
    }

    /// A path written for the other system is told apart from this one's.
    #[test]
    fn a_path_from_another_system_is_recognised() {
        assert!(!foreign_path("room.wav"));
        assert!(!foreign_path("filters/room.wav"));
        if cfg!(windows) {
            assert!(foreign_path("/home/u/room.wav"));
            assert!(!foreign_path(r"C:\x\room.wav"));
            assert!(!foreign_path(r"\\server\share\room.wav"));
        } else {
            assert!(foreign_path(r"C:\x\room.wav"));
            assert!(foreign_path(r"\\server\share\room.wav"));
            assert!(!foreign_path("/home/u/room.wav"));
        }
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
