//! The live model: what the renderer has said of itself, and what the Studio
//! keeps beside it. `osc::dispatch` applies the renderer's events to it.

use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use crate::host::peak_hold::PeakHolds;
use crate::host::timing_stats::{TimeWindow, WindowStats};
use crate::model::app_state::{AppState, Meter};
use crate::model::engine_files::{BackendFile, BackendFileError, EngineFile, FileUploadOutcome};
use crate::model::layouts::Speaker;
use crate::model::log_lines::{LOG_ENTRY_LIMIT, LogLevel, LogLine};
use crate::model::trails::{TRAIL_MAX_POINTS, TRAIL_MIN_POINT_INTERVAL, Trail, TrailPoint};
use crate::osc::gain_table::{GainTable, GainTableTransfers};

#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // read by the object-test editor, a later panel
pub struct ObjectTestPosition {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub peak_dbfs: f64,
    pub rms_dbfs: f64,
}

/// Level noise a measurement companion is playing on one speaker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeasurementNoise {
    /// The speaker's index in the layout.
    pub speaker: usize,
    /// The noise skips this speaker's gain: it plays at 0 dB whatever the
    /// gain shows, which then acts on nothing the speaker plays.
    pub gain_bypassed: bool,
}

/// The whole live model: the host's `AppState` plus the UI-only mirrors.
pub struct Live {
    pub diagnostics: crate::host::diagnostics::History,
    pub backend_file_pending: Option<crate::host::services::backend_files::Pending>,
    pub resampling: crate::host::diagnostics::History,
    pub(crate) resample_wanted: bool,
    pub app: AppState,
    /// Whether the renderer has ever published a master level. Until it has,
    /// the host derives one from the speakers.
    pub master_reported: bool,
    /// When each object's / speaker's meter last arrived, for the display
    /// decay (`decayMeters`).
    pub source_level_seen: HashMap<String, Instant>,
    pub speaker_level_seen: HashMap<String, Instant>,
    /// When the display decay last ran (`app.lastMeterDecayAt`): each pass
    /// only takes off the time since the previous one.
    pub meter_decay_at: Option<Instant>,
    pub trails: HashMap<String, Trail>,
    /// Head-tracking quaternion `[w, x, y, z]` from `/omniphony/state/head_pose`.
    pub head_pose: Option<[f32; 4]>,
    /// Object extents `[w, d, h]` from `/omniphony/object/<id>/size`.
    pub object_sizes: HashMap<String, [f32; 3]>,
    /// Per-object band RMS levels, alongside `app.source_levels`.
    pub object_band_rms: HashMap<String, Vec<f64>>,
    /// Decoded speaker gain tables keyed by speaker index; `-1` is the
    /// all-speaker energy field.
    pub gain_tables: HashMap<i64, std::sync::Arc<GainTable>>,
    pub gaintable_unavailable: Option<serde_json::Value>,
    /// The gain tables being received. They outlive a change of renderer.
    pub(crate) gain_table_transfers: GainTableTransfers,
    pub overlay: Option<serde_json::Value>,
    pub object_test_position: Option<ObjectTestPosition>,
    pub options_schema: Option<serde_json::Value>,
    /// The options the standalone renderer's host declares
    /// (`/state/host_options`: `options`, `applied`, `pending`). `None` for
    /// the embedded engine, which declares none.
    pub host_options: Option<serde_json::Value>,
    /// The object generators' listings (`/state/object_generators`): `[{ id,
    /// label, i18nKey?, params: [ParamSpec] }]`, the format of the backends'
    /// `availableBackends`.
    pub object_generator_listings: Option<serde_json::Value>,
    /// The phantom stage's listing (`/state/phantom`), in the same format.
    pub phantom_listing: Option<serde_json::Value>,
    pub drc_gain: Option<f64>,
    pub ear_levels: HashMap<String, Meter>,
    /// Last clip report: speaker index and when it arrived.
    pub clip: Option<(i32, Instant)>,
    /// The speaker a measurement companion plays level noise on, from
    /// `/state/measurement/noise`; `None` once none does.
    pub measurement_noise: Option<MeasurementNoise>,
    pub last_frame_reset: Option<Instant>,
    /// Bumped on every `Change::Snapshot`; the UI compares it to rebuild caches.
    pub snapshot_epoch: u64,
    /// Layout imports must not outlive a transport reset or local profile intent.
    pub(crate) layout_context_generation: u64,
    /// The last profile the renderer said it runs, and how many times that
    /// was another one than before. Both outlive a reconnection, which says
    /// the same profile again: work that goes on across one (an upload) tells
    /// a change of profile from it.
    pub(crate) announced_profile: Option<String>,
    pub(crate) profile_changes: u64,
    /// What a two-step profile action still has to send.
    pub(crate) profile_step: Option<crate::host::services::profile_steps::Pending>,
    /// Latest reserved DNS intent and latest reconnect not yet drained by the
    /// transport. Kept separately: a newer DNS failure must not make an older
    /// queued reconnect look complete to a native file picker.
    pub(crate) pending_connection_request: Option<u64>,
    pub(crate) queued_connection_request: Option<u64>,
    /// Origin of the millisecond clock the rolling windows are keyed on.
    pub started: Instant,
    /// Instant latency over the last four seconds, so the meter can show the
    /// Per-stage timing rings, in the order decode, crossover, render, write.
    /// The host used to compute these and broadcast them as `latency:stats`;
    /// here the panel reads them where they are made.
    pub stage_windows: [TimeWindow; 4],
    /// spread the host used to compute for the web (`LATENCY_RAW_WINDOW_MS`).
    pub latency_window: TimeWindow,
    /// When the last spatial frame arrived. The channel editor's at-rest
    /// markers stand down while a stream owns the scene.
    pub last_spatial_frame_at: Option<Instant>,
    /// How far the scene runs behind the render while it follows the sound
    /// (`osc::playout`): `None` when it does not — switched off, or no heard
    /// position from the renderer.
    pub playout_delay: Option<std::time::Duration>,
    /// The family the channel editor and the at-rest markers show. Follows
    /// the family of a stream when one starts (`followed_family` remembers
    /// which, so a tab picked while it plays is not overridden on the next
    /// snapshot).
    pub editing_family: crate::host::channels::Family,
    pub(crate) followed_family: Option<crate::host::channels::Family>,
    /// Peak-hold cursors of every meter, keyed as the host keys them
    /// (`master`, `spk:<id>`, `src:<id>`, `ear:<id>`).
    pub peaks: PeakHolds,
    /// Held peak in dBFS per meter key, the value the host would have put in
    /// `peakHoldDbfs`.
    pub peak_hold_db: HashMap<String, f64>,
    /// Log ring shown by the log overlay (`src/log.js`, 120 entries).
    pub log: VecDeque<LogLine>,
    /// What the renderer has said it is: what commands are issued under.
    pub(crate) said: crate::osc::issued::Said,
    /// The stops of a test signal, until they are known to have been applied.
    pub(crate) test_stops: crate::host::services::test_stops::TestStops,
    /// Whether the state held is the engine's, by its state generation.
    pub state_sync: crate::osc::state_sync::StateSync,
    /// The last control refusal logged, so a control re-sent on a timer is
    /// logged once and not once per send.
    pub(crate) last_control_error: Option<(String, String, Instant)>,
    /// Set while a config save is in flight (`app.saveRequested`).
    pub save_requested: bool,
    /// Where the release check is up to.
    pub update_check: crate::host::services::updates::UpdateCheck,
    /// What the view is showing, for the mpv overlay to be kept in step with.
    pub overlay_prefs: Option<crate::host::services::overlay::OverlayPrefs>,
    /// Whether the injected test object belongs in the room, and where the
    /// user put it.
    pub object_test_marker: crate::host::services::object_test::ObjectTestMarker,
    /// The renderer's fixed-channel catalogue, digested. Rebuilt by the
    /// virtual-bed service when the published array changes.
    pub channels: crate::host::channels::ChannelCatalog,
    /// What the view has asked the renderer to keep sending.
    pub interests: crate::host::services::interests::Interests,
    /// The per-speaker test signal this side started, with the safety window
    /// the renderer does not keep itself.
    pub speaker_test: crate::host::services::speaker_test::SpeakerTestRun,
    /// When an unanswered recompute becomes an error, and whether it did.
    /// The renderer's own message lands in `app.recompute_error`; this one is
    /// ours, so it is a flag and the view says it in the user's language.
    pub recompute_deadline: Option<Instant>,
    pub recompute_timed_out: bool,
    /// Decoded `state:object_test:clip` document.
    pub object_test_clip: Option<serde_json::Value>,
    /// Script files declared by each backend, and the last one fetched.
    pub backend_files: HashMap<String, Vec<String>>,
    /// The files of the engine's own stores (`hrtf`, `filters`, `clips`), by
    /// store: what a Studio on another machine selects in place of a path.
    pub engine_files: HashMap<String, Vec<EngineFile>>,
    /// How the last uploads into a store ended (every client's: the engine
    /// tells them all), each with its place in [`Self::file_upload_seq`].
    /// Several, so that an uploader polling for its own does not miss it
    /// behind another one received meanwhile.
    pub file_uploads: std::collections::VecDeque<(u64, FileUploadOutcome)>,
    /// Counts the outcomes received, so an uploader tells the ones after its
    /// `begin` from earlier ones.
    pub file_upload_seq: u64,
    /// The engine's refusals of this Studio's upload `begin` (its role may
    /// not send one, say), each with its place in
    /// [`Self::upload_refusal_seq`]: they come as control errors, with no
    /// outcome of the upload, and the uploader stops on them.
    pub upload_refusals: std::collections::VecDeque<(u64, String)>,
    /// Counts the refusals received, as [`Self::file_upload_seq`] does.
    pub upload_refusal_seq: u64,
    /// Whether the engine proved it is on this file system (its `locality`
    /// capability): a path chosen here then means the same file to it. `None`
    /// until its capabilities arrive, or when it gives no proof.
    pub engine_shares_files: Option<bool>,
    /// The probe the engine advertises (`locality`: its path and token),
    /// read off the event loop by `engine_files::engine_shares_files`,
    /// which then fills `engine_shares_files`.
    pub locality_probe: Option<(String, String)>,
    /// The probe being read off the UI thread for
    /// `engine_files::engine_shares_files_now`, while it is.
    pub locality_check: Option<(String, String)>,
    pub backend_file_content: Option<BackendFile>,
    pub backend_file_error: Option<BackendFileError>,
}

/// The host's `LATENCY_RAW_WINDOW_MS`.
const LATENCY_RAW_WINDOW_MS: u64 = 4000;
/// The host's `RENDER_TIME_WINDOW_MS`: how far back a stage's worst case is
/// remembered.
const RENDER_TIME_WINDOW_MS: u64 = 5000;
/// The host's `RENDER_TIME_AVERAGE_WINDOW_MS`: what the readouts average over.
const RENDER_TIME_AVERAGE_WINDOW_MS: u64 = 1000;

/// The four stages of the renderer's frame, in the order they are drawn.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Decode,
    Crossover,
    Render,
    Write,
}

impl Stage {
    fn index(self) -> usize {
        match self {
            Stage::Decode => 0,
            Stage::Crossover => 1,
            Stage::Render => 2,
            Stage::Write => 3,
        }
    }
}

impl std::ops::Deref for Live {
    type Target = AppState;
    fn deref(&self) -> &AppState {
        &self.app
    }
}

impl std::ops::DerefMut for Live {
    fn deref_mut(&mut self) -> &mut AppState {
        &mut self.app
    }
}

/// A `staged` group of declared options (`/state/options_schema`): its
/// writes wait for an apply. What a generic Apply button needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedGroup {
    /// The group key (`/control/options/apply` takes it).
    pub key: String,
    /// The i18n key of its title.
    pub i18n_key: String,
    /// Whether it holds staged values not applied yet (`pending` in
    /// `/state/host_options`).
    pub pending: bool,
}

impl Live {
    /// The `staged` groups the schema declares, in schema order, each with
    /// its pending flag. Read from the schema, not from a list in Studio: a
    /// group a newer renderer stages gets its Apply button without a Studio
    /// change.
    pub fn staged_groups(&self) -> Vec<StagedGroup> {
        let mut groups: Vec<StagedGroup> = Vec::new();
        let specs = self
            .options_schema
            .as_ref()
            .and_then(|s| s.as_array())
            .map(Vec::as_slice)
            .unwrap_or_default();
        for group in specs.iter().filter_map(|spec| spec.get("group")) {
            if group.get("mode").and_then(|m| m.as_str()) != Some("staged") {
                continue;
            }
            let Some(key) = group.get("key").and_then(|k| k.as_str()) else {
                continue;
            };
            if groups.iter().any(|g| g.key == key) {
                continue;
            }
            let pending = self
                .host_options
                .as_ref()
                .and_then(|h| h.get("pending"))
                .and_then(|p| p.get(key))
                .and_then(|p| p.as_bool())
                .unwrap_or(false);
            groups.push(StagedGroup {
                key: key.to_owned(),
                i18n_key: group
                    .get("i18nKey")
                    .and_then(|k| k.as_str())
                    .unwrap_or_default()
                    .to_owned(),
                pending,
            });
        }
        groups
    }

    /// One `staged` group by key, if the schema declares it.
    pub fn staged_group(&self, key: &str) -> Option<StagedGroup> {
        self.staged_groups().into_iter().find(|g| g.key == key)
    }

    /// Clear a group's pending flag the moment its apply goes out, so the
    /// button does not offer a second click before the renderer's echo.
    pub fn clear_group_pending(&mut self, key: &str) {
        if let Some(pending) = self
            .host_options
            .as_mut()
            .and_then(|h| h.get_mut("pending"))
            .and_then(|p| p.as_object_mut())
        {
            pending.insert(key.to_owned(), serde_json::Value::Bool(false));
        }
    }

    /// One declared live option, falling back to the published schema's
    /// default when the renderer has not sent a snapshot yet
    /// (`getLiveOption`).
    pub fn option(&self, key: &str) -> Option<serde_json::Value> {
        if let Some(value) = self
            .app
            .options
            .as_ref()
            .and_then(|o| o.get(key))
            .filter(|v| !v.is_null())
        {
            return Some(value.clone());
        }
        self.options_schema
            .as_ref()
            .and_then(|s| s.as_array())
            .and_then(|specs| {
                specs
                    .iter()
                    .find(|spec| spec.get("key").and_then(|k| k.as_str()) == Some(key))
            })
            .and_then(|spec| spec.get("default").cloned())
    }

    pub fn option_str(&self, key: &str) -> Option<String> {
        self.option(key)
            .and_then(|v| v.as_str().map(|s| s.to_owned()))
    }

    pub fn option_f64(&self, key: &str) -> Option<f64> {
        self.option(key).and_then(|v| v.as_f64())
    }

    #[allow(dead_code)] // used by the bool options of panels not ported yet
    /// Whether the connected renderer declares `key` in its options schema,
    /// so a write to it is taken. `false` before the schema arrives and for
    /// an option the renderer does not know.
    pub fn declares_option(&self, key: &str) -> bool {
        self.options_schema
            .as_ref()
            .and_then(|s| s.as_array())
            .is_some_and(|specs| {
                specs
                    .iter()
                    .any(|spec| spec.get("key").and_then(|k| k.as_str()) == Some(key))
            })
    }

    pub fn option_bool(&self, key: &str) -> Option<bool> {
        self.option(key).and_then(|v| v.as_bool())
    }

    /// One of the host's declared options (`/state/host_options`), as a
    /// number: the output's and the input's, which the renderer's own
    /// options ([`option`](Self::option)) do not hold.
    pub fn host_option_f64(&self, key: &str) -> Option<f64> {
        self.host_options
            .as_ref()
            .and_then(|h| h.get("options"))
            .and_then(|o| o.get(key))
            .and_then(|v| v.as_f64())
    }

    /// A host option that is a name (one of an enum's values).
    pub fn host_option_str(&self, key: &str) -> Option<String> {
        self.host_options
            .as_ref()
            .and_then(|h| h.get("options"))
            .and_then(|o| o.get(key))
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    }

    /// Optimistic write of a host option, as [`set_option`](Self::set_option)
    /// is for the renderer's.
    pub fn set_host_option(&mut self, key: &str, value: serde_json::Value) {
        let host = self
            .host_options
            .get_or_insert_with(|| serde_json::json!({}));
        if let Some(map) = host.as_object_mut() {
            let options = map
                .entry("options")
                .or_insert_with(|| serde_json::json!({}));
            if let Some(options) = options.as_object_mut() {
                options.insert(key.to_owned(), value);
            }
        }
    }

    /// Optimistic write into the option store, so a control does not lag the
    /// click while the renderer echoes the canonical value.
    pub fn set_option(&mut self, key: &str, value: serde_json::Value) {
        let options = self
            .app
            .options
            .get_or_insert_with(|| serde_json::Value::Object(Default::default()));
        if let Some(map) = options.as_object_mut() {
            map.insert(key.to_owned(), value);
        }
    }

    /// Feed one meter to its peak-hold cursor, the way the host does before
    /// emitting `peakHoldDbfs`.
    pub fn hold(&mut self, key: String, peak_dbfs: f64) {
        let held = self.peaks.update(&key, peak_dbfs, Instant::now());
        self.peak_hold_db.insert(key, held);
    }

    /// Held peak of one meter key, if it has ever had a sample.
    pub fn peak_hold(&self, key: &str) -> Option<f64> {
        self.peak_hold_db.get(key).copied()
    }

    /// Record one instant-latency sample in the rolling window.
    pub fn record_latency(&mut self, value: f64) {
        if !value.is_finite() {
            return;
        }
        let now_ms = self.started.elapsed().as_millis() as u64;
        self.latency_window.record(now_ms, value);
    }

    /// Spread of the instant latency over the window, if it has samples.
    /// Feed one stage sample. Non-finite values are dropped rather than
    /// poisoning the window's mean.
    pub fn record_stage(&mut self, stage: Stage, value: f64) {
        if !value.is_finite() {
            return;
        }
        let now_ms = self.started.elapsed().as_millis() as u64;
        self.stage_windows[stage.index()].record(now_ms, value);
    }

    /// A stage's one-second mean and five-second worst case.
    pub fn stage_stats(&self, stage: Stage) -> (Option<WindowStats>, Option<WindowStats>) {
        let now_ms = self.started.elapsed().as_millis() as u64;
        let window = &self.stage_windows[stage.index()];
        (
            window.stats(now_ms, RENDER_TIME_AVERAGE_WINDOW_MS),
            window.stats(now_ms, RENDER_TIME_WINDOW_MS),
        )
    }

    pub fn latency_stats(&self) -> Option<WindowStats> {
        let now_ms = self.started.elapsed().as_millis() as u64;
        self.latency_window.stats(now_ms, LATENCY_RAW_WINDOW_MS)
    }

    /// What is shown may not be the renderer's: before its next state, forget
    /// what that would not correct. A layout equal to the last one received is
    /// skipped, an object's mute is announced only while it is on, and what an
    /// edit is waited for is not the renderer's to say.
    pub(crate) fn distrust(&mut self) {
        self.nothing_awaited();
        // A list that was sent differs from the one loaded, which shows by
        // itself that a restart is due.
        self.app.render_bridges_edited = false;
        self.app.last_layout_state_hash = None;
        // The test source is Studio's own.
        let own = crate::host::services::object_test::SOURCE_ID;
        self.app.object_mutes.retain(|id, _| id == own);
    }

    /// No recompute is to be expected of a renderer that was sent nothing.
    pub(crate) fn nothing_awaited(&mut self) {
        self.recompute_deadline = None;
        self.recompute_timed_out = false;
        if self.app.vbap_recomputing == Some(true) {
            self.app.vbap_recomputing = Some(false);
        }
    }

    /// [`StateSync::refresh_due`], for an edit that was not applied too.
    ///
    /// [`StateSync::refresh_due`]: crate::osc::state_sync::StateSync::refresh_due
    pub(crate) fn refresh_due(&mut self, now: Instant) -> bool {
        let not_applied = self.state_sync.refetch_due();
        let due = self.state_sync.refresh_due(now);
        if due && not_applied {
            self.distrust();
        }
        due
    }

    /// `pushLog`: drop empty messages, coerce the level, keep the newest 120.
    pub fn push_log(&mut self, level: &str, target: &str, message: impl Into<String>) {
        let message: String = message.into();
        let message = message.trim().to_owned();
        if message.is_empty() {
            return;
        }
        self.log.push_back(LogLine {
            level: LogLevel::parse(level),
            target: target.trim().to_owned(),
            message,
            at: Instant::now(),
        });
        while self.log.len() > LOG_ENTRY_LIMIT {
            self.log.pop_front();
        }
    }

    pub fn new(app: AppState) -> Self {
        Self {
            app,
            said: Default::default(),
            test_stops: Default::default(),
            state_sync: Default::default(),
            last_control_error: None,
            master_reported: false,
            source_level_seen: HashMap::new(),
            speaker_level_seen: HashMap::new(),
            meter_decay_at: None,
            trails: HashMap::new(),
            head_pose: None,
            object_sizes: HashMap::new(),
            object_band_rms: HashMap::new(),
            gain_tables: HashMap::new(),
            gaintable_unavailable: None,
            gain_table_transfers: Default::default(),
            overlay: None,
            object_test_position: None,
            last_spatial_frame_at: None,
            playout_delay: None,
            editing_family: Default::default(),
            followed_family: None,
            stage_windows: std::array::from_fn(|_| TimeWindow::new(RENDER_TIME_WINDOW_MS)),
            latency_window: TimeWindow::new(LATENCY_RAW_WINDOW_MS),
            peaks: PeakHolds::new(),
            peak_hold_db: HashMap::new(),
            log: VecDeque::new(),
            save_requested: false,
            update_check: Default::default(),
            overlay_prefs: None,
            object_test_marker: Default::default(),
            channels: Default::default(),
            interests: Default::default(),
            diagnostics: Default::default(),
            resampling: Default::default(),
            resample_wanted: false,
            speaker_test: Default::default(),
            recompute_deadline: None,
            recompute_timed_out: false,
            object_test_clip: None,
            backend_files: HashMap::new(),
            engine_files: HashMap::new(),
            file_uploads: std::collections::VecDeque::new(),
            file_upload_seq: 0,
            upload_refusals: std::collections::VecDeque::new(),
            upload_refusal_seq: 0,
            engine_shares_files: None,
            locality_check: None,
            locality_probe: None,
            backend_file_content: None,
            backend_file_pending: None,
            backend_file_error: None,
            options_schema: None,
            host_options: None,
            object_generator_listings: None,
            phantom_listing: None,
            drc_gain: None,
            ear_levels: HashMap::new(),
            clip: None,
            measurement_noise: None,
            last_frame_reset: None,
            snapshot_epoch: 0,
            layout_context_generation: 0,
            announced_profile: None,
            profile_changes: 0,
            profile_step: None,
            pending_connection_request: None,
            queued_connection_request: None,
            started: Instant::now(),
        }
    }

    /// The speakers of the layout the renderer currently runs: a BRIR set's
    /// own loudspeakers while a headphone render uses one, else the selected
    /// layout's.
    pub fn selected_speakers(&self) -> &[Speaker] {
        if let Some(speakers) = &self.app.brir_speakers {
            return speakers;
        }
        let key = self.app.selected_layout_key.as_deref();
        self.app
            .layouts
            .iter()
            .find(|l| Some(l.key.as_str()) == key)
            .map(|l| l.speakers.as_slice())
            .unwrap_or(&[])
    }

    /// Where the renderer judges a source against the source box: a channel
    /// routed straight to a speaker at that speaker, any other at its own
    /// position.
    pub fn source_bounds_position(
        &self,
        src: &crate::model::app_state::SourcePosition,
    ) -> [f64; 3] {
        src.direct_speaker_index
            .and_then(|i| self.selected_speakers().get(i as usize))
            .map_or([src.x, src.y, src.z], |s| [s.x, s.y, s.z])
    }

    /// Whether "mute static objects" leaves `src` out of the render: it is
    /// on, and `src` is not moving, as the renderer says.
    pub fn muted_as_static(&self, src: &crate::model::app_state::SourcePosition) -> bool {
        self.app.mute_static_objects && src.still
    }

    /// Whether the source box leaves `src` out of the render: it is on,
    /// and `src` sits outside it.
    pub fn outside_source_bounds(&self, src: &crate::model::app_state::SourcePosition) -> bool {
        !self
            .app
            .source_bounds
            .admits(self.source_bounds_position(src))
    }

    pub(crate) fn with_selected_speaker(&mut self, id: &str, f: impl FnOnce(&mut Speaker)) {
        let Ok(index) = id.parse::<usize>() else {
            return;
        };
        let Some(key) = self.app.selected_layout_key.clone() else {
            return;
        };
        if let Some(layout) = self.app.layouts.iter_mut().find(|l| l.key == key)
            && let Some(spk) = layout.speakers.get_mut(index)
        {
            f(spk);
        }
    }

    pub(crate) fn remove_source(&mut self, id: &str) {
        self.app.sources.remove(id);
        self.app.source_levels.remove(id);
        self.app.object_speaker_gains.remove(id);
        self.app.object_band_gains.remove(id);
        self.object_sizes.remove(id);
        self.object_band_rms.remove(id);
        self.source_level_seen.remove(id);
        self.trails.remove(id);
    }

    /// `recordTrailPoint` + `shouldAppendTrailPoint`.
    pub(crate) fn record_trail_point(&mut self, id: &str, now: Instant) {
        let Some(src) = self.app.sources.get(id) else {
            return;
        };
        let point = TrailPoint {
            adm: [src.x, src.y, src.z],
            t: now,
            rms_dbfs: self.app.source_levels.get(id).map(|m| m.rms_dbfs),
            gain_db: src.gain_db,
            direct_speaker_index: src.direct_speaker_index,
        };
        let trail = self.trails.entry(id.to_owned()).or_default();
        if trail
            .last_point_at
            .is_some_and(|t| now.duration_since(t) < TRAIL_MIN_POINT_INTERVAL)
        {
            return;
        }
        trail.last_point_at = Some(now);
        trail.points.push_back(point);
        while trail.points.len() > TRAIL_MAX_POINTS {
            trail.points.pop_front();
        }
    }
}
