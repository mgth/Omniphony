//! Applies parsed `OscEvent`s to the live model.
//!
//! This is the state-mutation half of the Tauri host's `handle_event`
//! (`src-tauri/src/osc_listener.rs`), without the webview emits: the native UI
//! reads the model directly, so there is no payload to build and no
//! camelCase re-modelling layer. Events the host only forwards to the UI
//! (head pose, object sizes, overlay, decoded gain tables, schemas) are kept
//! in [`Live`] next to the reused [`AppState`].

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crate::host::peak_hold::PeakHolds;
use crate::host::timing_stats::{TimeWindow, WindowStats};
use crate::model::app_state::{AppState, Meter};
use crate::model::layouts::Speaker;
use crate::osc::apply::{
    GainTable, apply_audio_domain_state, apply_input_domain_state, apply_layout_domain_state,
    apply_loudness_domain_state, apply_monitoring_domain_state, apply_profiles_domain_state,
    apply_renderer_domain_state, apply_speakers_domain_state, gaintable_on_chunk,
    gaintable_on_meta,
};
use crate::osc::parser::OscEvent;

#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // read by the object-test editor, a later panel
pub struct ObjectTestPosition {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub peak_dbfs: f64,
    pub rms_dbfs: f64,
}

/// What an event changed, so the UI thread can decide whether to repaint and
/// whether derived caches (speaker geometry, room box) must be rebuilt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Change {
    None,
    /// Per-frame data: positions, meters, gains.
    Scene,
    /// Snapshot-level data: layout, speakers, room geometry, renderer state.
    Snapshot,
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

/// One recorded trail sample (`trails.js` point record).
#[derive(Clone, Debug)]
pub struct TrailPoint {
    /// Normalised ADM position.
    pub adm: [f64; 3],
    pub t: Instant,
    pub rms_dbfs: Option<f64>,
    pub gain_db: Option<i32>,
    pub direct_speaker_index: Option<u32>,
}

/// Per-object trail ring (`sourceTrails`): at most 240 points, one every
/// 70 ms at most; the TTL is applied when drawing.
#[derive(Default, Debug)]
pub struct Trail {
    pub points: VecDeque<TrailPoint>,
    pub last_point_at: Option<Instant>,
}

pub const TRAIL_MIN_POINT_INTERVAL: Duration = Duration::from_millis(70);
pub const TRAIL_MAX_POINTS: usize = 240;

/// The whole live model: the host's `AppState` plus the UI-only mirrors.
/// How long the same control refusal stays one log line.
const CONTROL_ERROR_REPEAT: Duration = Duration::from_secs(10);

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
    /// A profile operation asked for, or a profile announced, whose values
    /// the model does not hold yet.
    pub(crate) profile_settle: ProfileSettle,
    /// The OSC contract revision of the renderer registered with, as its
    /// own registration says it: its capabilities, or, for one that sends
    /// none, the end of its snapshot (revision 0). `None` from a
    /// registration's end or a connection made anew until then.
    pub(crate) engine_revision: Option<u32>,
    /// The pair of the last `/state/profiles`, when it carried one: what a
    /// guarded bundle is validated for (`guard`).
    pub(crate) guard_owner: Option<super::guard::Owner>,
    /// What a command issued now is issued under: see [`Self::settle_issue`].
    /// The listener publishes it to `OscStats::issue`.
    pub(crate) issued: super::guard::Issued,
    /// Which model this is, counting the ones made anew
    /// (`reset_connection_model`): see [`super::guard::Issued`].
    pub(crate) session: u32,
    /// Whether what answers has said what it speaks in the registration in
    /// course: nothing is sent before (`guard::route`).
    pub(crate) said: bool,
    /// When an edit refused for a connection or profile change was last
    /// logged.
    pub(crate) edit_refusal_logged: Option<std::time::Instant>,
    /// The rename of a speaker being followed (`commands::speakers`).
    pub(crate) speaker_rename: Option<SpeakerRename>,
    /// A rename stopped being followed since the name field last asked:
    /// the speaker at its place became another one.
    pub(crate) speaker_rename_ended: bool,
    /// Advanced each time the renderer's messages put another speaker at
    /// the place followed: what a choice in progress for it is bound to.
    pub(crate) speaker_row_epoch: u64,
    /// The object test as last sent while on: what is sent again, off, to
    /// the renderer it plays on before another one is connected to.
    pub(crate) object_test_on: Option<Vec<rosc::OscType>>,
    /// What the object test was last told when the profiles showed another
    /// engine instance on the port: for the listener to end it there, as
    /// it does when an acknowledgement shows it. Taken by the listener
    /// under the lock that set it.
    pub(crate) stale_object_test: Option<Vec<rosc::OscType>>,
    /// Advanced each time an object test was ended on a view's behalf (a
    /// connection to another renderer): the view's transport follows it.
    pub(crate) object_test_ended: u64,
    /// The HRTF upload begun on the renderer and not ended, and the count
    /// they are numbered from. One at a time: the renderer holds one.
    pub(crate) hrtf_upload: Option<u64>,
    pub(crate) hrtf_upload_serial: u64,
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
    /// Whether the state held is the engine's, by its state generation.
    pub state_sync: crate::osc::state_sync::StateSync,
    /// The last control refusal logged, so a control re-sent on a timer is
    /// logged once and not once per send.
    last_control_error: Option<(String, String, Instant)>,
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
    pub backend_file_content: Option<BackendFile>,
    pub backend_file_error: Option<BackendFileError>,
}

/// One rendered log line. `src/log.js` keeps the newest 120 and prefixes the
/// target in brackets unless the message already carries one.
#[derive(Clone, Debug)]
pub struct LogLine {
    pub level: LogLevel,
    pub target: String,
    pub message: String,
    pub at: Instant,
}

impl LogLine {
    /// `buildRenderedMessage`: `[target] message`, unless the message already
    /// starts with a bracket or there is no target.
    pub fn rendered(&self) -> String {
        if self.message.starts_with('[') || self.target.is_empty() {
            self.message.clone()
        } else {
            format!("[{}] {}", self.target, self.message)
        }
    }
}

/// The levels `log.js` renders. Anything else it receives becomes `Info`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "error" => LogLevel::Error,
            "warn" => LogLevel::Warn,
            "debug" => LogLevel::Debug,
            "trace" => LogLevel::Trace,
            _ => LogLevel::Info,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LogLevel::Error => "error",
            LogLevel::Warn => "warn",
            LogLevel::Info => "info",
            LogLevel::Debug => "debug",
            LogLevel::Trace => "trace",
        }
    }
}

/// A backend script file fetched for the editor.
#[derive(Clone, Debug)]
#[allow(dead_code)] // read by the script editor, a later panel
pub struct BackendFile {
    pub backend: String,
    pub key: String,
    pub name: String,
    pub content: String,
}

/// Failure returned by the renderer for an editable backend file.
#[derive(Clone, Debug)]
pub struct BackendFileError {
    pub backend: String,
    pub key: String,
    pub failure: BackendFileFailure,
}
#[derive(Clone, Debug)]
pub enum BackendFileFailure {
    Renderer(String),
    TimedOut,
    ConnectionChanged,
}

/// The host's `LATENCY_RAW_WINDOW_MS`.
const LATENCY_RAW_WINDOW_MS: u64 = 4000;
/// The host's `RENDER_TIME_WINDOW_MS`: how far back a stage's worst case is
/// remembered.
pub const RENDER_TIME_WINDOW_MS: u64 = 5000;
/// The host's `RENDER_TIME_AVERAGE_WINDOW_MS`: what the readouts average over.
pub const RENDER_TIME_AVERAGE_WINDOW_MS: u64 = 1000;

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

/// `LOG_ENTRY_LIMIT` of `src/log.js`.
const LOG_ENTRY_LIMIT: usize = 120;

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

/// A speaker's rename in progress: its place, the name its field was opened
/// on, and the names it may show while the renderer answers.
pub type SpeakerRename = (usize, String, Vec<String>);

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
            profile_settle: Default::default(),
            engine_revision: None,
            guard_owner: None,
            issued: Default::default(),
            session: 0,
            said: false,
            edit_refusal_logged: None,
            speaker_rename: None,
            speaker_rename_ended: false,
            speaker_row_epoch: 0,
            object_test_on: None,
            stale_object_test: None,
            object_test_ended: 0,
            hrtf_upload: None,
            hrtf_upload_serial: 0,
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

    /// Whether the source box leaves `src` out of the render: it is on,
    /// and `src` sits outside it.
    pub fn outside_source_bounds(&self, src: &crate::model::app_state::SourcePosition) -> bool {
        !self
            .app
            .source_bounds
            .admits(self.source_bounds_position(src))
    }

    fn with_selected_speaker(&mut self, id: &str, f: impl FnOnce(&mut Speaker)) {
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

    fn remove_source(&mut self, id: &str) {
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
    fn record_trail_point(&mut self, id: &str, now: Instant) {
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

fn non_empty(value: String) -> Option<String> {
    if value.trim().is_empty() {
        None
    } else {
        Some(value)
    }
}

/// A profile operation sent to the renderer, as its answer is recognised:
/// the renderer names no request in what it sends back, so an operation is
/// answered by the announcement that shows what it asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProfileOp {
    Switch(String),
    Create(String),
    Delete(String),
    Rename { old: String, new: String },
}

impl Live {
    /// Whether the renderer registered with counts its state (contract
    /// revision 1 and later: it can be asked for it again), as its
    /// registration said; `None` until that is known.
    pub(crate) fn engine_counts_state(&self) -> Option<bool> {
        self.engine_revision.map(|revision| revision >= 1)
    }

    /// What a command issued now is issued under, from what the renderer
    /// said of itself: called wherever the revision or the pair changes.
    ///
    /// - A revision below the guard's: plain.
    /// - A pair known: guarded for it. A pair says revision 12 on its own,
    ///   so it counts before the capabilities arrive.
    /// - A revision that checks guards whose pair is not in yet: unknown,
    ///   and what is issued meanwhile is held, never sent plain.
    /// - Neither known: what it was. A registration that ended
    ///   (`end_registration`) leaves the model and the fields showing that
    ///   renderer's values, so what is issued meanwhile is issued for it; a
    ///   model made anew starts unknown.
    pub(crate) fn settle_issue(&mut self) {
        use super::guard::{GUARD_REVISION, Issued};
        let session = self.session;
        self.issued = match (self.engine_revision, self.guard_owner) {
            (Some(revision), _) if revision < GUARD_REVISION => Issued::Plain { session },
            (_, Some(owner)) => Issued::Guarded(owner),
            (Some(_), None) => Issued::Unknown { session },
            (None, None) => self.issued,
        };
    }
}

impl ProfileOp {
    /// Whether an announcement of `active` among `names` shows this
    /// operation done.
    fn done_in(&self, active: Option<&str>, names: &[String]) -> bool {
        let has = |name: &str| names.iter().any(|n| n == name);
        match self {
            Self::Switch(name) => active == Some(name.as_str()),
            Self::Create(name) => has(name),
            Self::Delete(name) => !has(name),
            Self::Rename { old, new } => has(new) && !has(old),
        }
    }
}

/// The stretch during which what is shown is not what a commit would land
/// on, in two parts that hold back different things:
///
/// - operations asked here and not answered yet. The renderer runs them in
///   order before anything sent after them, so until the last is answered
///   neither a field's value nor an action on the profiles (a copy of "the
///   current one") is about the profile shown;
/// - the values of the profile shown, from its announcement (or a
///   registration made anew) to the whole snapshot that brings them. The
///   profile shown is the right one; only the fields are the one of
///   before's. Profile actions are held back too: the save flag a switch
///   checks is the profile's own, and comes with those values.
///
/// While no registration exists, the values' wait holds profile actions
/// but not the fields: there is no renderer for a field to be committed
/// over, and what is typed goes to the next one's session check
/// (`DraftContext`).
///
/// An operation is answered by an announcement that shows it done
/// ([`ProfileOp::done_in`]), or by the error the renderer broadcasts when
/// it refuses that operation, named by its target. An announcement that
/// shows neither (a snapshot repeating the profile of before, the second
/// announcement of the operation before) leaves it outstanding.
///
/// Time releases nothing. What no answer settled within [`PATIENCE`]
/// (a refusal the renderer only logs, a datagram lost), and a refusal that
/// cannot be told to be about the oldest operation, are settled by asking
/// the renderer for its state again: it handles what one client sends in
/// order, so a whole snapshot it sends after that request shows every
/// operation done or not, and ends the wait. The request is queued by the
/// services' clock on the control channel, behind every operation recorded
/// before it (an operation is recorded and queued under one lock): a
/// refresh sent ahead of an operation would answer with a state from
/// before it.
///
/// [`PATIENCE`]: ProfileSettle::PATIENCE
#[derive(Default)]
pub(crate) struct ProfileSettle {
    due: std::collections::VecDeque<ProfileOp>,
    values_due: bool,
    /// When the wait is taken back to the renderer.
    until: Option<std::time::Instant>,
    /// The state was asked again: the next whole snapshot ends the wait.
    reconciling: bool,
    /// The second half of a two-step action (a create then the switch to
    /// it, a switch then a delete), and the operation it follows: sent once
    /// that one is announced done. A renderer that checks guards takes one
    /// profile operation per guard, and each moves the generation.
    then: Option<(ProfileOp, ProfileOp)>,
    /// A second half whose first is announced done, and what the
    /// announcement makes it issued under: the services' clock sends it.
    ready: Option<(ProfileOp, super::guard::Issued)>,
}

/// What the caller of a [`ProfileSettle`] method owes it.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Settle {
    Nothing,
    /// Ask the renderer for its state again (`StateSync::ask`).
    Refresh,
}

impl ProfileSettle {
    /// How long an answer or a snapshot is waited for before the renderer
    /// is asked for its state again.
    pub(crate) const PATIENCE: std::time::Duration = std::time::Duration::from_secs(3);

    /// A profile operation was sent.
    pub(crate) fn asked(&mut self, op: ProfileOp, now: std::time::Instant) {
        self.due.push_back(op);
        // A state asked for before this was sent says nothing of it.
        self.reconciling = false;
        self.until = Some(now + Self::PATIENCE);
    }

    /// [`Self::asked`], for the first half of a two-step action: `then`
    /// is sent when `op` is announced done, and not at all otherwise.
    pub(crate) fn asked_then(&mut self, op: ProfileOp, then: ProfileOp, now: std::time::Instant) {
        self.then = Some((op.clone(), then));
        self.asked(op, now);
    }

    /// The second half now due, once: its first was announced done.
    pub(crate) fn take_ready(&mut self) -> Option<(ProfileOp, super::guard::Issued)> {
        let ready = self.ready.take();
        if ready.is_some() && !self.waited() {
            self.until = None;
        }
        ready
    }

    /// A guarded bundle of this client was refused as stale: an operation
    /// outstanding may be the one, and nothing will announce it. A second
    /// half whose first is not announced yet is given up, and the state is
    /// asked again now. One whose first half was announced stays: the
    /// refusal is then of an edit the first half itself made stale.
    pub(crate) fn guard_refused(&mut self, now: std::time::Instant) {
        if self.operations_waited() {
            self.forget_second_half();
            self.until = Some(now);
        }
    }

    /// The registration ended: the values shown are awaited again, and a
    /// second half is given up. What answers next may be another instance,
    /// whose announcement would show the first half "done" by its names
    /// alone.
    pub(crate) fn registration_ended(&mut self, now: std::time::Instant) {
        self.forget_second_half();
        self.ready = None;
        self.await_values(now);
    }

    /// The first half was refused, or can no longer be told done.
    fn forget_second_half(&mut self) {
        if self.then.take().is_some() {
            log::warn!("[osc] a two-step profile action was left at its first step");
        }
    }

    /// Nothing can settle the wait: the renderer has no state to ask again
    /// (older than the state generation). What it holds back is let go, as
    /// the lesser harm.
    pub(crate) fn give_up(&mut self) {
        *self = Self::default();
    }

    /// The values shown are not known to be the profile's (a connection
    /// made anew, whose snapshot is still to come).
    pub(crate) fn await_values(&mut self, now: std::time::Instant) {
        self.values_due = true;
        self.until = Some(now + Self::PATIENCE);
    }

    /// The renderer announced its profiles: the answer to the oldest
    /// operation outstanding if it shows it done, and, when the active one
    /// `changed`, values to wait for.
    pub(crate) fn announced(
        &mut self,
        active: Option<&str>,
        names: &[String],
        changed: bool,
        issued: super::guard::Issued,
        now: std::time::Instant,
    ) {
        // One announcement can show several done (a create and the switch
        // to it).
        while let Some(done) = self.due.front().filter(|op| op.done_in(active, names)) {
            if self.then.as_ref().is_some_and(|(first, _)| first == done) {
                // Its second half is for the state this announcement
                // shows, and goes with that state's guard.
                self.ready = self.then.take().map(|(_, then)| (then, issued));
            }
            self.answered(now);
        }
        if changed {
            self.await_values(now);
        }
        if self.ready.is_some() {
            // Due now: the services' clock sends it.
            self.until = Some(now);
        }
    }

    /// The oldest operation is answered: those behind it were sent with it
    /// and the renderer only starts on them now (a switch loads a layout
    /// and its filters), so their wait starts again.
    fn answered(&mut self, now: std::time::Instant) {
        self.due.pop_front();
        if !self.due.is_empty() {
            self.until = Some(now + Self::PATIENCE);
        } else if !self.waited() {
            self.until = None;
        }
    }

    /// The renderer reported the error `message`. The refusal of the oldest
    /// operation outstanding, by its kind and target, answers it. One that
    /// names another of ours, or names none (the config could not be
    /// written), says an answer went missing or cannot be attributed: the
    /// state is asked again. Anything else (a failed Save, which is not
    /// held back by an operation; another client's refusal) is not about
    /// what is waited for here.
    ///
    /// A renderer that counts no state (`counts_state` false) cannot be
    /// asked again: there any refusal of one of ours gives up every
    /// operation outstanding, as the lesser harm (the wait would otherwise
    /// have no end).
    pub(crate) fn refused(
        &mut self,
        message: &str,
        counts_state: bool,
        now: std::time::Instant,
    ) -> Settle {
        if self.due.is_empty() {
            return Settle::Nothing;
        }
        let Some(refusal) = Refusal::parse(message) else {
            return Settle::Nothing;
        };
        if self.due.front().is_some_and(|op| refusal.is_of(op)) {
            if self
                .then
                .as_ref()
                .is_some_and(|(first, _)| Some(first) == self.due.front())
            {
                self.forget_second_half();
            }
            self.answered(now);
            return Settle::Nothing;
        }
        if !(refusal.unnamed() || self.due.iter().any(|op| refusal.is_of(op))) {
            return Settle::Nothing;
        }
        if counts_state {
            // Due now: the services' clock asks, on the control channel,
            // behind what was queued before.
            self.until = Some(now);
            return Settle::Refresh;
        }
        self.due.clear();
        self.forget_second_half();
        self.reconciling = false;
        if !self.waited() {
            self.until = None;
        }
        Settle::Nothing
    }

    /// Take the wait back to the renderer.
    fn reconcile(&mut self) -> Settle {
        self.reconciling = true;
        self.until = None;
        Settle::Refresh
    }

    /// The clock of the services: what was waited for long enough is asked
    /// of the renderer again. Returns that, and until when the rest waits.
    pub(crate) fn tick(&mut self, now: std::time::Instant) -> (Settle, Option<std::time::Instant>) {
        if !self.waited() {
            self.until = None;
            return (Settle::Nothing, None);
        }
        match self.until {
            Some(until) if now >= until => (self.reconcile(), None),
            until => (Settle::Nothing, until),
        }
    }

    /// A whole snapshot is in (every part of it, or one from a renderer
    /// that counts none). Returns whether it brought values that were
    /// waited for.
    pub(crate) fn whole_snapshot(&mut self) -> bool {
        if std::mem::take(&mut self.reconciling) {
            // Sent after the request, which the renderer took after every
            // operation before it: what it shows is what they came to.
            self.due.clear();
            self.forget_second_half();
        }
        let arrived = std::mem::take(&mut self.values_due);
        if !self.waited() {
            self.until = None;
        }
        arrived
    }

    /// Something is waited for: nothing typed into a field can be
    /// committed. What draw code asks; no clock is read.
    pub(crate) fn waited(&self) -> bool {
        self.operations_waited() || self.values_due
    }

    /// Operations asked here are not answered yet.
    pub(crate) fn operations_waited(&self) -> bool {
        !self.due.is_empty() || self.then.is_some() || self.ready.is_some()
    }

    /// The fields do not show the values of the profile shown yet.
    pub(crate) fn values_awaited(&self) -> bool {
        self.values_due
    }
}

/// An error of the renderer's that refuses a profile operation
/// (`orender_engine::osc::profiles`): "profile switch '…' refused: …",
/// "profile switch '…' not done: …", "profile operation '…' refused: …",
/// and, naming none, "profile operation failed to save config: …".
struct Refusal<'a> {
    switch: bool,
    /// The first argument of the operation refused: the profile to switch
    /// to, create or delete, or the one to rename.
    target: Option<&'a str>,
}

impl<'a> Refusal<'a> {
    fn parse(message: &'a str) -> Option<Self> {
        let (switch, rest) = match message.strip_prefix("profile switch ") {
            Some(rest) => (true, rest),
            None => (false, message.strip_prefix("profile operation ")?),
        };
        let target = rest.strip_prefix('\'').and_then(|rest| {
            ["' refused: ", "' not done: "]
                .iter()
                .filter_map(|end| rest.find(end))
                .min()
                .map(|end| &rest[..end])
        });
        Some(Self { switch, target })
    }

    fn unnamed(&self) -> bool {
        self.target.is_none()
    }

    fn is_of(&self, op: &ProfileOp) -> bool {
        let target = match op {
            ProfileOp::Switch(name) | ProfileOp::Create(name) | ProfileOp::Delete(name) => name,
            ProfileOp::Rename { old, .. } => old,
        };
        self.target == Some(target.as_str()) && (!self.switch || matches!(op, ProfileOp::Switch(_)))
    }
}

/// Apply one event and report what changed.
pub fn apply_event(live: &mut Live, ev: OscEvent) -> Change {
    let change = apply_event_inner(live, ev);
    if change == Change::Snapshot {
        live.snapshot_epoch += 1;
    }
    change
}

fn apply_event_inner(live: &mut Live, ev: OscEvent) -> Change {
    match ev {
        OscEvent::SpatialFrame {
            sample_pos,
            generation,
            object_count,
            coordinate_format,
        } => {
            live.last_spatial_frame_at = Some(Instant::now());
            let s = &mut live.app;
            let generation_changed = s
                .current_content_generation
                .is_some_and(|prev| prev != generation);
            let is_reset = generation_changed
                || s.last_spatial_sample_pos
                    .is_some_and(|prev| sample_pos < prev);
            s.last_spatial_sample_pos = Some(sample_pos);
            s.current_content_generation = Some(generation);
            s.current_coordinate_format = coordinate_format;
            // Compatibility with renderers that predate the explicit removal
            // message: infer vanished slots from the frame's object count.
            let stale_ids: Vec<String> = if is_reset {
                s.sources.keys().cloned().collect()
            } else {
                s.sources
                    .keys()
                    .filter(|id| id.parse::<u32>().is_ok_and(|idx| idx >= object_count))
                    .cloned()
                    .collect()
            };
            for id in &stale_ids {
                live.app.sources.remove(id);
                live.app.source_levels.remove(id);
                live.app.object_speaker_gains.remove(id);
                live.app.object_band_gains.remove(id);
                live.object_sizes.remove(id);
                live.object_band_rms.remove(id);
                live.source_level_seen.remove(id);
                live.trails.remove(id);
                // A reset keeps each slot's mute (the renderer does too); a
                // genuine shrink drops it.
                if !is_reset {
                    live.app.object_mutes.remove(id);
                }
            }
            if is_reset {
                live.last_frame_reset = Some(Instant::now());
                for trail in live.trails.values_mut() {
                    trail.points.clear();
                }
            }
            if stale_ids.is_empty() {
                Change::None
            } else {
                Change::Scene
            }
        }
        OscEvent::Update { id, position, name } => {
            let id_for_trail = id.clone();
            let s = &mut live.app;
            let current_generation = s.current_content_generation;
            let entry = s.sources.entry(id).or_default();
            entry.x = position.x;
            entry.y = position.y;
            entry.z = position.z;
            entry.coord_mode = Some(position.coord_mode);
            entry.azimuth_deg = position.azimuth_deg;
            entry.elevation_deg = position.elevation_deg;
            entry.distance_m = position.distance_m;
            entry.gain_db = position.gain_db;
            entry.generation = position.generation.or(current_generation);
            entry.direct_speaker_index = position.direct_speaker_index;
            if let Some(tag) = position.source_tag {
                entry.source_tag = Some(tag);
            }
            if let Some(n) = name {
                entry.name = Some(n);
            }
            let id = id_for_trail;
            live.record_trail_point(&id, Instant::now());
            Change::Scene
        }
        OscEvent::UpdateMeta {
            id,
            fixed,
            label,
            generation,
            kind,
        } => {
            let s = &mut live.app;
            let current_generation = s.current_content_generation;
            let entry = s.sources.entry(id).or_default();
            entry.fixed = Some(fixed);
            entry.label = label;
            entry.kind = kind;
            if entry.generation.is_none() {
                entry.generation = generation.or(current_generation);
            }
            Change::Scene
        }
        OscEvent::UpdateSize { id, size, .. } => {
            live.object_sizes.insert(id, size);
            Change::Scene
        }
        OscEvent::Remove { id } => {
            live.remove_source(&id);
            live.peaks.forget(&format!("src:{id}"));
            live.peak_hold_db.remove(&format!("src:{id}"));
            live.app.object_mutes.remove(&id);
            Change::Scene
        }
        OscEvent::MeterObject {
            id,
            peak_dbfs,
            rms_dbfs,
            band_rms_dbfs,
        } => {
            live.app.source_levels.insert(
                id.clone(),
                Meter {
                    peak_dbfs,
                    rms_dbfs,
                },
            );
            // Sent even when empty: "no crossover" must clear a stale band level.
            live.source_level_seen.insert(id.clone(), Instant::now());
            live.hold(format!("src:{id}"), peak_dbfs);
            live.object_band_rms.insert(id, band_rms_dbfs);
            Change::Scene
        }
        OscEvent::MeterObjectGains { id, gains } => {
            live.app.object_speaker_gains.insert(id, gains);
            Change::Scene
        }
        OscEvent::MeterObjectBandGains { id, band, gains } => {
            let entry = live.app.object_band_gains.entry(id).or_default();
            if entry.len() <= band {
                entry.resize(band + 1, Vec::new());
            }
            entry[band] = gains;
            Change::Scene
        }
        OscEvent::MeterSpeaker {
            id,
            peak_dbfs,
            rms_dbfs,
        } => {
            live.speaker_level_seen.insert(id.clone(), Instant::now());
            live.hold(format!("spk:{id}"), peak_dbfs);
            live.app.speaker_levels.insert(
                id,
                Meter {
                    peak_dbfs,
                    rms_dbfs,
                },
            );
            Change::Scene
        }
        OscEvent::MeterEar {
            id,
            peak_dbfs,
            rms_dbfs,
        } => {
            live.hold(format!("ear:{id}"), peak_dbfs);
            live.ear_levels.insert(
                id,
                Meter {
                    peak_dbfs,
                    rms_dbfs,
                },
            );
            Change::Scene
        }
        OscEvent::MeterMaster {
            peak_dbfs,
            rms_dbfs,
        } => {
            // Once the renderer has published one, the derived meter stands
            // down for good: a reconstruction competing with the real thing
            // would flicker between two answers.
            live.master_reported = true;
            live.hold("master".to_owned(), peak_dbfs);
            live.app.master_level = Some(Meter {
                peak_dbfs,
                rms_dbfs,
            });
            Change::Scene
        }
        OscEvent::MeterDrcGain { value } => {
            live.drc_gain = Some(value);
            Change::Scene
        }
        OscEvent::StateSpeakerGain { id, gain } => {
            live.app.speaker_gains.insert(id, gain);
            Change::Scene
        }
        OscEvent::StateRealtimeSpeakerGain { id, value, .. } => {
            live.app.speaker_gains.insert(id, value);
            Change::Scene
        }
        OscEvent::StateRealtimeMasterGain { value, .. } => {
            live.app.master_gain = Some(value);
            Change::Scene
        }
        OscEvent::StateSpeakerDelay { id, delay_ms } => {
            live.with_selected_speaker(&id, |spk| spk.delay_ms = delay_ms.max(0.0));
            Change::Snapshot
        }
        OscEvent::StateSpeakerSpatialize { id, spatialize } => {
            live.with_selected_speaker(&id, |spk| spk.spatialize = u8::from(spatialize));
            Change::Snapshot
        }
        OscEvent::StateSpeakerName { id, name } => {
            live.with_selected_speaker(&id, |spk| spk.id = name);
            Change::Snapshot
        }
        OscEvent::StateSpeakerFreqLow { id, freq_low } => {
            live.with_selected_speaker(&id, |spk| spk.freq_low = freq_low);
            Change::Snapshot
        }
        OscEvent::StateSpeakerFreqHigh { id, freq_high } => {
            live.with_selected_speaker(&id, |spk| spk.freq_high = freq_high);
            Change::Snapshot
        }
        OscEvent::StateObjectMute { id, muted } => {
            if muted {
                live.app.object_mutes.insert(id, 1);
            } else {
                live.app.object_mutes.remove(&id);
            }
            Change::Scene
        }
        OscEvent::StateSourceBounds { enabled, min, max } => {
            live.app.source_bounds = crate::model::app_state::SourceBounds { enabled, min, max };
            Change::Scene
        }
        OscEvent::StateObjectSourceTag { id, source_tag } => {
            live.app.sources.entry(id).or_default().source_tag = Some(source_tag);
            Change::Scene
        }
        OscEvent::StateSpeakerMute { id, muted } => {
            if muted {
                live.app.speaker_mutes.insert(id, 1);
            } else {
                live.app.speaker_mutes.remove(&id);
            }
            Change::Scene
        }
        OscEvent::StateOscMetering { enabled } => {
            live.app.osc_metering_enabled = Some(u8::from(enabled));
            Change::None
        }
        // The diag plot re-sends its subscription while it is open, so the
        // engine's echo of it has nothing to correct.
        OscEvent::StateOscDiag { .. } => Change::None,
        OscEvent::StateCapabilities { value } => {
            let Ok(caps) = serde_json::from_str(&value) else {
                return Change::None;
            };
            let changed = live.app.producer_capabilities.as_ref() != Some(&caps);
            live.app.producer_capabilities = Some(caps);
            // The registration says what the renderer speaks: an engine
            // that advertises no revision predates them (0).
            live.engine_revision = live.app.engine_contract_revision();
            live.said = true;
            live.settle_issue();
            snapshot_if(changed)
        }
        OscEvent::StateSession { value } => {
            live.app.producer_session = serde_json::from_str(&value).ok();
            Change::None
        }
        OscEvent::StateMeasurementNoise {
            output,
            gain_bypassed,
        } => {
            let noise = usize::try_from(output)
                .ok()
                .map(|speaker| MeasurementNoise {
                    speaker,
                    gain_bypassed,
                });
            let changed = live.measurement_noise != noise;
            live.measurement_noise = noise;
            snapshot_if(changed)
        }
        OscEvent::StateClip { speaker } => {
            live.clip = Some((speaker, Instant::now()));
            Change::Scene
        }
        OscEvent::StateOverlay { json } => {
            let Ok(overlay) = serde_json::from_str(&json) else {
                return Change::None;
            };
            let changed = live.overlay.as_ref() != Some(&overlay);
            live.overlay = Some(overlay);
            snapshot_if(changed)
        }
        OscEvent::StateHeadPose { w, x, y, z } => {
            live.head_pose = Some([w, x, y, z]);
            Change::Scene
        }
        OscEvent::StateRenderer { value } => {
            let changed = apply_renderer_domain_state(&mut live.app, &value);
            if changed {
                // A new stream's family becomes the one being edited, once.
                if let Some(family) = crate::host::channels::playing_family(&live.app) {
                    if live.followed_family != Some(family) {
                        live.followed_family = Some(family);
                        live.editing_family = family;
                    }
                }
            }
            snapshot_if(changed)
        }
        OscEvent::StateAudio { value } => {
            snapshot_if(apply_audio_domain_state(&mut live.app, &value))
        }
        OscEvent::StateLayout { value } => {
            snapshot_if(apply_layout_domain_state(&mut live.app, &value))
        }
        OscEvent::StateSpeakers { value } => {
            snapshot_if(apply_speakers_domain_state(&mut live.app, &value))
        }
        OscEvent::StateInputPipe { value } => {
            let changed = live.app.orender_input_pipe.as_ref() != Some(&value);
            live.app.orender_input_pipe = Some(value);
            snapshot_if(changed)
        }
        OscEvent::StateInput { value } => {
            snapshot_if(apply_input_domain_state(&mut live.app, &value))
        }
        OscEvent::StateLoudness { value } => {
            snapshot_if(apply_loudness_domain_state(&mut live.app, &value))
        }
        OscEvent::StateMonitoring { value } => {
            snapshot_if(apply_monitoring_domain_state(&mut live.app, &value))
        }
        OscEvent::StateProfiles { value } => {
            // The profiles name the instance they are of. One that is not
            // the instance acknowledged before is another engine on the
            // port, which the next acknowledgement would only say later:
            // what is shown is not its picture, and nothing may be stamped
            // with its pair over the picture of the one before.
            let owner = super::guard::Owner::from_profiles_json(&value);
            if let (Some(owner), Some(acknowledged)) = (owner, live.app.producer_epoch)
                && owner.instance_epoch != acknowledged
            {
                // An object test the instance of before was playing: this
                // one may have been told to move it, as when an
                // acknowledgement shows it (`PacketOutcome`).
                let stale = live.object_test_on.clone();
                super::reset_connection_model(live);
                live.stale_object_test = stale;
                live.app.producer_epoch = Some(owner.instance_epoch);
            }
            // Another profile announced is another context for what is being
            // typed or chosen, also when the one of before is announced
            // again before anything looked (A, B, A between two frames). The
            // same profile announced again is not.
            let before = live.app.active_profile.clone();
            let applied = apply_profiles_domain_state(&mut live.app, &value);
            let changed = live.app.active_profile != before;
            if changed {
                live.layout_context_generation = live.layout_context_generation.wrapping_add(1);
                // Whether the profile now active has unsaved edits is its
                // own flag, which its snapshot brings: the one of before's
                // says nothing of it.
                live.app.config_saved = None;
            }
            // The renderer answers a profile operation with this message
            // (a refusal it reports comes with an error, and one it cannot
            // even read, a missing name, with nothing); the values of
            // another profile follow it, in a snapshot.
            if applied {
                // The owner of what is shown from here on: the pair this
                // announcement carries, or none (an engine that checks no
                // guard).
                live.guard_owner = owner;
                live.settle_issue();
                let app = &live.app;
                live.profile_settle.announced(
                    app.active_profile.as_deref(),
                    &app.profile_names,
                    changed,
                    live.issued,
                    std::time::Instant::now(),
                );
            }
            snapshot_if(applied)
        }
        OscEvent::StateDebugSpeakerGaintableMeta { value } => {
            gaintable_on_meta(&value);
            Change::None
        }
        OscEvent::StateDebugSpeakerGaintableChunk { bytes } => match gaintable_on_chunk(&bytes) {
            Some(table) => {
                live.gaintable_unavailable = None;
                live.gain_tables
                    .insert(table.speaker_index(), std::sync::Arc::new(table));
                Change::Scene
            }
            None => Change::None,
        },
        OscEvent::StateDebugSpeakerGaintableUnavailable { value } => {
            live.gaintable_unavailable = serde_json::from_str(&value).ok();
            Change::Scene
        }
        OscEvent::StateSnapshotComplete => {
            // A renderer whose snapshot carried no capabilities, and no
            // state generation either, predates contract revisions. One that
            // counts its state may have lost the part that carried them: its
            // refreshed snapshot says.
            if live.engine_revision.is_none() && !live.state_sync.seen_generation() {
                live.engine_revision = Some(0);
                live.said = true;
                live.settle_issue();
            }
            // Whole only: the last datagram of a snapshot that lost an
            // earlier one says nothing of the values that one carried.
            live.state_sync.on_snapshot_complete();
            if !live.state_sync.is_stale() {
                live.profile_settle.whole_snapshot();
            }
            live.app.osc_snapshot_ready = true;
            Change::Snapshot
        }
        OscEvent::StateGeneration {
            generation,
            full,
            part,
            parts,
        } => {
            if full {
                live.state_sync.on_snapshot_part(generation, part, parts);
            } else {
                live.state_sync.on_update(generation);
            }
            Change::None
        }
        OscEvent::StateControlError {
            address,
            code,
            message,
        } => {
            // In the log rather than a dialog: a control that does nothing is
            // what this replaces, and the log line says which and why.
            let now = Instant::now();
            let repeated = live.last_control_error.as_ref().is_some_and(|(a, c, at)| {
                *a == address && *c == code && now.duration_since(*at) < CONTROL_ERROR_REPEAT
            });
            live.last_control_error = Some((address.clone(), code.clone(), now));
            if code == super::guard::ERROR_STALE_DESTINATION {
                // A guarded bundle arrived after the renderer or its
                // profile changed: none of it was applied. What the fields
                // show since (the edit, applied here ahead of the answer)
                // is not what the renderer has: ask for its state. For
                // every refusal; only the line in the log is said once.
                live.state_sync.ask();
                live.profile_settle.guard_refused(now);
                if !repeated {
                    log::warn!("[osc] edit not applied: {message} ({code})");
                    live.push_log(
                        "warn",
                        "control",
                        format!(
                            "Edit not applied: the renderer or its profile changed before it \
                             arrived ({message})"
                        ),
                    );
                }
                return Change::Snapshot;
            }
            if repeated {
                return Change::None;
            }
            let address = if address.is_empty() {
                "(undecodable)"
            } else {
                address.as_str()
            };
            log::warn!("[osc] control not applied: {address}: {message} ({code})");
            live.push_log(
                "warn",
                "control",
                format!("{address} not applied: {message} ({code})"),
            );
            Change::Snapshot
        }
        OscEvent::StateLatency { value } => {
            live.app.set_latency_value(value);
            Change::None
        }
        OscEvent::StateLatencyInstant { value } => {
            live.app.set_latency_instant_value(value);
            live.record_latency(value);
            // The plot's latency trace: the measurement itself, beside the
            // rate that holds it.
            live.resampling
                .record_value("latency", value, Instant::now());
            if live.resample_wanted {
                Change::Scene
            } else {
                Change::None
            }
        }
        OscEvent::StateLatencyTarget { value } => {
            live.app.set_latency_target_value(value);
            if live.resample_wanted {
                Change::Scene
            } else {
                Change::None
            }
        }
        OscEvent::StateLatencyTargetRequested { value } => {
            live.app.set_latency_requested_value(value);
            Change::None
        }
        OscEvent::StateDiagSchema { value } => {
            live.app.latency.diag_schema = serde_json::from_str(&value).ok();
            Change::Scene
        }
        OscEvent::StateDiagValues { value } => {
            let Ok(values) = serde_json::from_str::<serde_json::Value>(&value) else {
                return Change::None;
            };
            live.diagnostics.record(&values, Instant::now());
            live.app.latency.diag_values = Some(values);
            Change::Scene
        }
        OscEvent::StateObjectGenerators { value } => {
            live.object_generator_listings = serde_json::from_str(&value).ok();
            Change::None
        }
        OscEvent::StatePhantom { value } => {
            live.phantom_listing = serde_json::from_str(&value).ok();
            Change::None
        }
        OscEvent::StateOptionsSchema { value } => {
            live.options_schema = serde_json::from_str(&value).ok();
            Change::None
        }
        OscEvent::StateHostOptions { value } => {
            live.host_options = serde_json::from_str(&value).ok();
            Change::Snapshot
        }
        OscEvent::StateObjectTestPosition {
            x,
            y,
            z,
            peak_dbfs,
            rms_dbfs,
        } => {
            live.object_test_position = Some(ObjectTestPosition {
                x,
                y,
                z,
                peak_dbfs,
                rms_dbfs,
            });
            Change::Scene
        }
        OscEvent::StateDecodeTimeMs { value } => {
            live.app.decode_time_ms = Some(value);
            live.record_stage(Stage::Decode, value);
            Change::None
        }
        OscEvent::StateRenderTimeMs { value } => {
            live.app.render_time_ms = Some(value);
            live.record_stage(Stage::Render, value);
            Change::None
        }
        OscEvent::StateCrossoverTimeMs { value } => {
            live.app.crossover_time_ms = Some(value);
            live.record_stage(Stage::Crossover, value);
            Change::None
        }
        OscEvent::StateWriteTimeMs { value } => {
            live.app.write_time_ms = Some(value);
            live.record_stage(Stage::Write, value);
            Change::None
        }
        OscEvent::StateFrameDurationMs { value } => {
            live.app.frame_duration_ms = Some(value);
            Change::None
        }
        OscEvent::StateResampleRatio { value } => {
            live.app.resample_ratio = Some(value);
            live.resampling
                .record_value("ppm", (value - 1.0) * 1e6, Instant::now());
            if live.resample_wanted {
                Change::Scene
            } else {
                Change::None
            }
        }
        OscEvent::StateRenderBridgePath { value } => {
            live.app.render_bridge_path = non_empty(value);
            Change::None
        }
        OscEvent::StateRenderConfigPath { value } => {
            live.app.render_config_path = non_empty(value);
            Change::None
        }
        OscEvent::StateRenderConfigStatus { value } => {
            live.app.render_config_status = non_empty(value);
            Change::None
        }
        OscEvent::StateRenderVersion { value } => {
            live.app.render_version = non_empty(value);
            Change::None
        }
        OscEvent::StateRenderExecutable { value } => {
            live.app.render_executable = non_empty(value);
            Change::None
        }
        OscEvent::StateRenderAbi { value } => {
            live.app.render_abi = non_empty(value);
            Change::None
        }
        OscEvent::StateRenderBridgeApi { value } => {
            live.app.render_bridge_api = non_empty(value);
            Change::None
        }
        OscEvent::StateRenderBridgeError { value } => {
            live.app.render_bridge_error = non_empty(value);
            Change::None
        }
        OscEvent::StateRenderBridges { value } => {
            live.app.render_bridges = serde_json::from_str(&value).ok();
            // The Input panel draws the list: a change another client made,
            // or the restart's new status, must show without other traffic.
            Change::Snapshot
        }

        // ── panels: renderer evaluation grid ──────────────────────────────
        // `0` means "not set" for every size but `z_neg_size`, where the
        // renderer's zero is a real value (`tauri-bridge.js`).
        OscEvent::StateRenderEvaluationCartesianXSize { value } => {
            live.app.vbap_cartesian.x_size = positive(value);
            Change::Snapshot
        }
        OscEvent::StateRenderEvaluationCartesianYSize { value } => {
            live.app.vbap_cartesian.y_size = positive(value);
            Change::Snapshot
        }
        OscEvent::StateRenderEvaluationCartesianZSize { value } => {
            live.app.vbap_cartesian.z_size = positive(value);
            Change::Snapshot
        }
        OscEvent::StateRenderEvaluationCartesianZNegSize { value } => {
            live.app.vbap_cartesian.z_neg_size = Some(value);
            Change::Snapshot
        }
        OscEvent::StateRenderEvaluationPolarAzimuthResolution { value } => {
            live.app.vbap_polar.azimuth_resolution = positive(value);
            Change::Snapshot
        }
        OscEvent::StateRenderEvaluationPolarElevationResolution { value } => {
            live.app.vbap_polar.elevation_resolution = positive(value);
            Change::Snapshot
        }
        OscEvent::StateRenderEvaluationPolarDistanceRes { value } => {
            live.app.vbap_polar.distance_res = positive(value);
            Change::Snapshot
        }
        OscEvent::StateRenderEvaluationPolarDistanceMax { value } => {
            live.app.vbap_polar.distance_max = (value > 0.0).then_some(value);
            Change::Snapshot
        }
        OscEvent::StateRenderEvaluationObjectSizeIntervals { value } => {
            let changed = live.app.object_size_intervals != value;
            live.app.object_size_intervals = value;
            snapshot_if(changed)
        }
        OscEvent::StateRenderEvaluationPositionInterpolation { enabled } => {
            live.app.vbap_polar.position_interpolation = Some(enabled);
            Change::Snapshot
        }
        OscEvent::StateVbapAllowNegativeZ { enabled } => {
            live.app.vbap_allow_negative_z = Some(enabled);
            Change::Snapshot
        }
        OscEvent::StateSpeakersRecomputing { enabled } => {
            live.app.vbap_recomputing = Some(enabled);
            if enabled {
                live.app.recompute_error = None;
            }
            Change::Snapshot
        }
        OscEvent::StateSpeakersRecomputeError { message } => {
            live.app.recompute_error = non_empty(message);
            if live.app.recompute_error.is_some() {
                live.app.vbap_recomputing = Some(false);
            }
            Change::Snapshot
        }

        // ── panels: configuration save feedback ──────────────────────────
        OscEvent::StateConfigSaved { saved } => {
            live.app.config_saved = Some(u8::from(saved));
            live.app.save_error = None;
            live.save_requested = false;
            Change::Snapshot
        }
        OscEvent::StateConfigSaveError { message } => {
            let message = non_empty(message);
            // An empty error is the renderer clearing the last one as a save
            // *starts*: the answer is the `saved` that follows, so the save
            // stays pending until then.
            if let Some(text) = &message {
                live.push_log("error", "config", text.clone());
                live.save_requested = false;
                // How the renderer refuses a profile operation.
                // A refusal that cannot be attributed makes the wait due: the
                // services' clock asks for the state, behind what was queued.
                let counts_state = live.engine_counts_state() != Some(false);
                live.profile_settle
                    .refused(text, counts_state, std::time::Instant::now());
            }
            live.app.save_error = message;
            Change::Snapshot
        }

        // ── panels: object test, log ─────────────────────────────────────
        OscEvent::StateObjectTestClip { value } => {
            live.object_test_clip = serde_json::from_str(&value).ok();
            Change::Snapshot
        }
        OscEvent::StateLogLevel { value } => {
            live.app.log_level = non_empty(value);
            Change::Snapshot
        }
        OscEvent::Log { entry } => {
            live.push_log(&entry.level, &entry.target, entry.message);
            Change::Snapshot
        }

        // ── panels: backend script files (editor phase) ──────────────────
        OscEvent::StateBackendFileList { backend, json } => {
            let names: Vec<String> = serde_json::from_str(&json).unwrap_or_default();
            live.backend_files.insert(backend, names);
            Change::Snapshot
        }
        OscEvent::StateBackendFileContent {
            backend,
            key,
            name,
            content,
            request_id,
        } => {
            if !crate::host::services::backend_files::finish(
                live,
                &backend,
                &key,
                request_id.as_deref(),
            ) {
                return Change::None;
            }
            live.backend_file_content = Some(BackendFile {
                backend,
                key,
                name,
                content,
            });
            Change::Snapshot
        }
        OscEvent::StateBackendFileError {
            backend,
            key,
            message,
            request_id,
        } => {
            if !crate::host::services::backend_files::finish(
                live,
                &backend,
                &key,
                request_id.as_deref(),
            ) {
                return Change::None;
            }
            live.push_log("error", "backend", format!("{backend}/{key}: {message}"));
            live.backend_file_error = Some(BackendFileError {
                backend,
                key,
                failure: BackendFileFailure::Renderer(message),
            });
            Change::Snapshot
        }

        // Events the viewport does not draw and no panel reads yet.
        _ => Change::None,
    }
}

/// `0` means "unset" for the evaluation-grid sizes (`tauri-bridge.js`).
fn positive(value: u32) -> Option<u32> {
    (value > 0).then_some(value)
}

fn snapshot_if(changed: bool) -> Change {
    if changed {
        Change::Snapshot
    } else {
        Change::None
    }
}

#[cfg(test)]
mod panel_event_tests {
    use super::*;
    use crate::osc::parser::LogEntry;

    fn live() -> Live {
        Live::new(AppState::new(Vec::new()))
    }

    /// The source box judges a direct channel by its speaker's place and
    /// any other source by its own, as the renderer does; off, or open to the
    /// whole room, it leaves nothing out.
    #[test]
    fn the_source_box_judges_a_direct_channel_by_its_speaker() {
        use crate::model::app_state::{SourceBounds, SourcePosition};
        let mut live = live();
        // One speaker, up at the front left.
        live.app.brir_speakers = Some(vec![Speaker {
            id: "TFL".into(),
            x: -1.0,
            y: 1.0,
            z: 1.0,
            azimuth_deg: -45.0,
            elevation_deg: 35.0,
            distance_m: 1.0,
            coord_mode: "cartesian".into(),
            spatialize: 1,
            delay_ms: 0.0,
            freq_low: None,
            freq_high: None,
            correction_filter: None,
        }]);
        // A channel routed to it, whose own position says floor.
        let direct = SourcePosition {
            direct_speaker_index: Some(0),
            ..SourcePosition::default()
        };
        // An object on the floor at the back.
        let object = SourcePosition {
            y: -1.0,
            ..SourcePosition::default()
        };
        assert!(!live.outside_source_bounds(&direct));
        assert!(!live.outside_source_bounds(&object));
        live.app.source_bounds = SourceBounds {
            enabled: true,
            min: [-1.0, -1.0, 0.5],
            max: [1.0; 3],
        };
        assert!(!live.outside_source_bounds(&direct), "its speaker is up");
        assert!(live.outside_source_bounds(&object), "the floor is out");
        live.app.source_bounds.enabled = false;
        assert!(
            !live.outside_source_bounds(&object),
            "off leaves nothing out"
        );
    }

    /// A renderer that does not declare an option refuses a write to it, so
    /// the schema decides whether its control is offered: a value in the
    /// snapshot is not enough (an older standalone renderer publishes
    /// `decode_thread` there and still refuses it).
    /// A measurement companion's level noise names its speaker and whether it
    /// skips that speaker's gain; `-1` clears it.
    #[test]
    fn measurement_noise_follows_the_renderer() {
        use crate::osc::parser::{CoordinateFormat, parse_osc_message};
        use rosc::OscType;
        let mut live = live();
        let noise = |output: i32, bypassed: i32| {
            parse_osc_message(
                crate::osc_contract::STATE_MEASUREMENT_NOISE,
                &[OscType::Int(output), OscType::Int(bypassed)],
                CoordinateFormat::Cartesian,
            )
            .expect("parsed")
        };
        assert!(matches!(
            apply_event(&mut live, noise(3, 1)),
            Change::Snapshot
        ));
        assert_eq!(
            live.measurement_noise,
            Some(MeasurementNoise {
                speaker: 3,
                gain_bypassed: true
            })
        );
        assert!(matches!(apply_event(&mut live, noise(3, 1)), Change::None));
        apply_event(&mut live, noise(3, 0));
        assert_eq!(
            live.measurement_noise,
            Some(MeasurementNoise {
                speaker: 3,
                gain_bypassed: false
            })
        );
        apply_event(&mut live, noise(-1, 0));
        assert_eq!(live.measurement_noise, None);
    }

    #[test]
    fn an_option_is_declared_by_the_schema_not_by_the_snapshot() {
        let mut live = live();
        live.app.options = Some(serde_json::json!({"decode_thread": false}));
        assert!(!live.declares_option("decode_thread"));
        live.options_schema = Some(serde_json::json!([{"key": "auto_gain"}]));
        assert!(!live.declares_option("decode_thread"));
        live.options_schema = Some(serde_json::json!([
            {"key": "auto_gain"},
            {"key": "decode_thread", "flags": ["embedded_only"]}
        ]));
        assert!(live.declares_option("decode_thread"));
    }

    /// The renderer refuses to write a file it could not parse or a newer
    /// build wrote; a Reload of the fixed file publishes `loaded` and lifts
    /// the refusal (and the Studio banner that shows it).
    #[test]
    fn the_config_refusal_follows_the_published_status() {
        use crate::model::app_state::ConfigRefusal;
        let mut l = live();
        let status = |value: &str| OscEvent::StateRenderConfigStatus {
            value: value.to_owned(),
        };
        assert_eq!(l.app.config_refusal(), None);
        apply_event(&mut l, status("parse_error"));
        assert_eq!(l.app.config_refusal(), Some(ConfigRefusal::ParseError));
        apply_event(&mut l, status("loaded"));
        assert_eq!(l.app.config_refusal(), None);
        apply_event(&mut l, status("newer_schema"));
        assert_eq!(l.app.config_refusal(), Some(ConfigRefusal::NewerSchema));
        // A missing file runs on defaults too, but there is nothing to refuse:
        // the first Save creates it.
        apply_event(&mut l, status("missing"));
        assert_eq!(l.app.config_refusal(), None);
        apply_event(&mut l, status(""));
        assert_eq!(l.app.config_refusal(), None);
    }

    /// The engine's bridge list: a loaded entry carries its families, a
    /// failed one its error and no families; anything unreadable is no list.
    #[test]
    fn the_bridge_list_is_read_from_its_json() {
        use crate::model::app_state::{RenderBridge, RenderBridges};
        let mut l = live();
        let change = apply_event(
            &mut l,
            OscEvent::StateRenderBridges {
                value: r#"{"requested":["/a.so","/b.so"],"bridges":[
                    {"path":"/a.so","families":["dts"]},
                    {"path":"/b.so","error":"does not exist"}]}"#
                    .to_owned(),
            },
        );
        assert_eq!(change, Change::Snapshot);
        assert_eq!(
            l.app.render_bridges,
            Some(RenderBridges {
                requested: vec!["/a.so".into(), "/b.so".into()],
                bridges: vec![
                    RenderBridge {
                        path: "/a.so".into(),
                        families: vec!["dts".into()],
                        error: None,
                    },
                    RenderBridge {
                        path: "/b.so".into(),
                        families: Vec::new(),
                        error: Some("does not exist".into()),
                    },
                ],
            })
        );
        apply_event(
            &mut l,
            OscEvent::StateRenderBridges {
                value: "not json".to_owned(),
            },
        );
        assert_eq!(l.app.render_bridges, None);
    }

    /// The Input panel marks the bridge decoding the stream from the
    /// playing family and the bridge list: a change of either repaints.
    #[test]
    fn the_decoding_bridge_inputs_repaint() {
        let mut l = live();
        let renderer = |stream: &str, family: &str| OscEvent::StateRenderer {
            value: serde_json::json!({
                "fixedChannelProcessing": { "stream": stream, "family": family }
            })
            .to_string(),
        };
        assert_eq!(
            apply_event(&mut l, renderer("fixed", "dts")),
            Change::Snapshot
        );
        assert_eq!(
            crate::host::channels::playing_family(&l.app),
            Some(crate::host::channels::Family::named("dts"))
        );
        assert_eq!(
            apply_event(&mut l, renderer("idle", "dts")),
            Change::Snapshot
        );
        assert_eq!(crate::host::channels::playing_family(&l.app), None);
        let bridges = OscEvent::StateRenderBridges {
            value: r#"{"requested":[],"bridges":[{"path":"/a.so","families":["dts"]}]}"#.to_owned(),
        };
        assert_eq!(apply_event(&mut l, bridges), Change::Snapshot);
    }

    #[test]
    fn evaluation_sizes_treat_zero_as_unset_except_the_negative_z_one() {
        let mut l = live();
        apply_event(
            &mut l,
            OscEvent::StateRenderEvaluationCartesianXSize { value: 0 },
        );
        apply_event(
            &mut l,
            OscEvent::StateRenderEvaluationCartesianYSize { value: 9 },
        );
        apply_event(
            &mut l,
            OscEvent::StateRenderEvaluationCartesianZNegSize { value: 0 },
        );
        assert_eq!(l.app.vbap_cartesian.x_size, None);
        assert_eq!(l.app.vbap_cartesian.y_size, Some(9));
        assert_eq!(l.app.vbap_cartesian.z_neg_size, Some(0));
    }

    #[test]
    fn a_recompute_error_stops_the_recomputing_flag_and_the_reverse() {
        let mut l = live();
        apply_event(&mut l, OscEvent::StateSpeakersRecomputing { enabled: true });
        assert_eq!(l.app.vbap_recomputing, Some(true));
        apply_event(
            &mut l,
            OscEvent::StateSpeakersRecomputeError {
                message: "no hull".to_owned(),
            },
        );
        assert_eq!(l.app.recompute_error.as_deref(), Some("no hull"));
        assert_eq!(l.app.vbap_recomputing, Some(false));
        apply_event(&mut l, OscEvent::StateSpeakersRecomputing { enabled: true });
        assert_eq!(l.app.recompute_error, None);
    }

    #[test]
    fn a_save_error_is_logged_and_clears_the_pending_save() {
        let mut l = live();
        l.save_requested = true;
        apply_event(
            &mut l,
            OscEvent::StateConfigSaveError {
                message: "read-only".to_owned(),
            },
        );
        assert!(!l.save_requested);
        assert_eq!(l.app.save_error.as_deref(), Some("read-only"));
        assert_eq!(l.log.len(), 1);
        assert_eq!(l.log[0].level, LogLevel::Error);
    }

    /// The renderer clears the last error as a save starts, before it writes
    /// the file: that is not the answer, and taking it for one sent "save and
    /// quit" back to its prompt.
    #[test]
    fn the_error_cleared_as_a_save_starts_keeps_it_pending() {
        let mut l = live();
        l.save_requested = true;
        l.app.save_error = Some("read-only".to_owned());
        apply_event(
            &mut l,
            OscEvent::StateConfigSaveError {
                message: String::new(),
            },
        );
        assert!(l.save_requested);
        assert_eq!(l.app.save_error, None);
        assert!(l.log.is_empty());
    }

    #[test]
    fn the_log_ring_keeps_the_newest_entries_and_renders_the_target() {
        let mut l = live();
        for i in 0..LOG_ENTRY_LIMIT + 5 {
            apply_event(
                &mut l,
                OscEvent::Log {
                    entry: LogEntry {
                        seq: i as u64,
                        level: "warn".to_owned(),
                        target: "render".to_owned(),
                        message: format!("line {i}"),
                    },
                },
            );
        }
        assert_eq!(l.log.len(), LOG_ENTRY_LIMIT);
        assert_eq!(l.log.back().unwrap().rendered(), "[render] line 124");
        assert_eq!(l.log.front().unwrap().message, "line 5");
    }

    #[test]
    fn an_empty_log_message_is_dropped_and_a_bracketed_one_is_kept_verbatim() {
        let mut l = live();
        l.push_log("info", "render", "   ");
        assert!(l.log.is_empty());
        l.push_log("nonsense", "render", "[osc] already tagged");
        assert_eq!(l.log[0].level, LogLevel::Info);
        assert_eq!(l.log[0].rendered(), "[osc] already tagged");
    }

    /// A registry option switched off by another client arrives as the
    /// renderer's full state, with the option `false` in its `options` block.
    /// The model must follow the way back, not only the way up, and an
    /// explicit `false` must win over a schema default of `true`.
    #[test]
    fn a_registry_option_follows_the_renderer_back_to_false() {
        let mut l = live();
        l.options_schema = Some(serde_json::json!([
            { "key": "synthetic_objects_enabled", "kind": "bool", "default": false },
            { "key": "decode_thread", "kind": "bool", "default": true },
        ]));
        let state = |synthetic: bool, decode_thread: bool| OscEvent::StateRenderer {
            value: serde_json::json!({
                "syntheticObjectsEnabled": synthetic,
                "options": {
                    "synthetic_objects_enabled": synthetic,
                    "decode_thread": decode_thread,
                },
            })
            .to_string(),
        };

        assert_eq!(l.option_bool("synthetic_objects_enabled"), Some(false));
        assert_eq!(apply_event(&mut l, state(true, true)), Change::Snapshot);
        assert_eq!(l.option_bool("synthetic_objects_enabled"), Some(true));
        assert_eq!(l.option_bool("decode_thread"), Some(true));
        assert_eq!(apply_event(&mut l, state(false, false)), Change::Snapshot);
        assert_eq!(l.option_bool("synthetic_objects_enabled"), Some(false));
        assert_eq!(l.option_bool("decode_thread"), Some(false));
    }
}

#[cfg(test)]
mod profile_settle_tests {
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
        settle.announced(
            Some("A"),
            &names(&["A", "C"]),
            false,
            Default::default(),
            start + secs(2),
        );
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
        settle.announced(
            Some("B"),
            &names(&["A", "B"]),
            true,
            Default::default(),
            start,
        );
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
            assert_eq!(settle.refused(message, true, now), owed, "{message}");
            // What is left: the create alone is ended by its announcement,
            // the switch in front of it is not.
            settle.announced(Some("A"), &with_c, false, Default::default(), now);
            assert_eq!(settle.operations_waited(), left == 2, "{message}");
        }
        // Counted exactly: a refusal of the oldest leaves the one behind it.
        let mut settle = asked();
        settle.refused("profile switch 'B' refused: layout unavailable", true, now);
        assert!(settle.operations_waited());
        settle.announced(Some("A"), &with_c, false, Default::default(), now);
        assert!(!settle.operations_waited());
        // Another client's refusal leaves both: the create's announcement
        // alone does not end the wait, the switch being the oldest.
        let mut settle = asked();
        settle.refused("profile switch 'D' refused: layout unavailable", true, now);
        settle.announced(Some("A"), &with_c, false, Default::default(), now);
        assert!(settle.operations_waited());
        // A switch refused as a switch is not the refusal of a create of
        // that name.
        let mut settle = ProfileSettle::default();
        settle.asked(ProfileOp::Create("B".into()), now);
        assert_eq!(
            settle.refused("profile switch 'B' refused: layout unavailable", true, now),
            Settle::Nothing
        );
        assert!(settle.operations_waited());
        // Nothing asked: nothing owed, whatever is reported.
        let mut settle = ProfileSettle::default();
        assert_eq!(
            settle.refused("profile operation failed to save config: x", true, now),
            Settle::Nothing
        );
    }
}
