//! The binaural document's choices as the Studio offers them: the output
//! mode read from `outputMode` and the mode that renders, and which HRTF
//! sources that mode can use. The document is the renderer's `binaural`
//! block, passed through as JSON (`AppState::binaural`).
//!
//! The output mode drives the source, not the reverse: a measured room
//! (`brir`) renders through the virtual room only, so it is offered there,
//! and choosing the direct path over one brings the source back to KEMAR
//! (`host::commands::binaural::select_output_mode`).

use serde_json::Value;

/// The HRTF sources, in the select's order, with their label keys.
pub const HRIR_SOURCES: &[(&str, &str)] = &[
    ("saf", "binaural.hrtfSource.kemar"),
    ("synthetic", "binaural.hrtfSource.synthetic"),
    ("pinna", "binaural.hrtfSource.pinna"),
    ("prtf", "binaural.hrtfSource.prtf"),
    ("sofa", "binaural.hrtfSource.sofa"),
    ("brir", "binaural.hrtfSource.brir"),
];

/// The source id of a measured room.
pub const BRIR: &str = "brir";

/// The output-mode choice: the pair `(outputMode, mode)` of the binaural
/// state flattened into one choice.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OutputMode {
    Speaker,
    BinauralDirect,
    BinauralCascaded,
}

impl OutputMode {
    /// The entries offered, in order.
    pub const ALL: [OutputMode; 3] = [
        OutputMode::Speaker,
        OutputMode::BinauralDirect,
        OutputMode::BinauralCascaded,
    ];

    pub fn i18n_key(self) -> &'static str {
        match self {
            OutputMode::Speaker => "outputMode.speakers",
            OutputMode::BinauralDirect => "outputMode.headphones",
            OutputMode::BinauralCascaded => "outputMode.headphonesVirtual",
        }
    }

    /// The flattened value of the binaural document. The mode shown is the
    /// one that renders (`modeEffective`): a measured room forces the
    /// virtual-speaker path whatever `mode` says.
    pub fn from_state(binaural: Option<&Value>) -> Self {
        if text(binaural, "outputMode") != Some("binaural") {
            return OutputMode::Speaker;
        }
        match mode_effective(binaural) {
            Some("cascaded") => OutputMode::BinauralCascaded,
            _ => OutputMode::BinauralDirect,
        }
    }

    /// Whether the virtual-speaker path is the headphone path in force —
    /// rendering now, or the one headphones would take while the output is
    /// the speakers. What decides which sources are offered.
    pub fn virtual_room(binaural: Option<&Value>) -> bool {
        mode_effective(binaural) == Some("cascaded")
    }
}

/// The path the render takes to the output: what the scene depicts, and
/// what the panels stand down for. Resolved from the binaural document and
/// from whether the topology renders on a BRIR set's own loudspeakers
/// (`binaural.brir.layout` present, `AppState::brir_speakers`): a `brir`
/// source whose set is not resident, or does not fit the speaker stage,
/// renders the virtual room on the HRTF stage, which is what the view must
/// show.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RenderPath {
    /// The speaker stage feeds the loudspeakers.
    Speakers,
    /// Each source through its own HRTF pair, read as a direction straight
    /// off its normalized position: no room warp, the unit cube.
    Direct,
    /// The speaker stage on the editable layout, warped by the live room,
    /// then one HRTF pair per virtual speaker.
    VirtualRoom,
    /// The speaker stage on the BRIR set's loudspeakers, each convolved with
    /// its measured pair.
    MeasuredRoom,
}

impl RenderPath {
    pub fn of(binaural: Option<&Value>, brir_layout: bool) -> Self {
        match OutputMode::from_state(binaural) {
            OutputMode::Speaker => RenderPath::Speakers,
            OutputMode::BinauralDirect => RenderPath::Direct,
            OutputMode::BinauralCascaded if brir_layout => RenderPath::MeasuredRoom,
            OutputMode::BinauralCascaded => RenderPath::VirtualRoom,
        }
    }

    /// Headphones, by any path.
    pub fn is_binaural(self) -> bool {
        self != RenderPath::Speakers
    }

    /// Whether a normalized position is warped by a room before it is
    /// rendered: on every path through the speaker stage — the live room,
    /// or the measured room of a BRIR set's loudspeakers — and not on the
    /// direct one, which reads the direction straight off the position
    /// (the renderer's `OutputWarp::for_output`). The scene places things
    /// the same way, in the room `AppState::display_room` resolves.
    pub fn warps_with_room(self) -> bool {
        self != RenderPath::Direct
    }

    /// Whether the speakers drawn are what renders: the loudspeakers, or
    /// the virtual ones of a room. On the direct path nothing feeds them.
    pub fn speakers_render(self) -> bool {
        self != RenderPath::Direct
    }
}

fn text<'a>(binaural: Option<&'a Value>, key: &str) -> Option<&'a str> {
    binaural
        .and_then(|b| b.get(key))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// `modeEffective`, from renderers that publish it, else the chosen `mode`.
fn mode_effective(binaural: Option<&Value>) -> Option<&str> {
    text(binaural, "modeEffective").or_else(|| text(binaural, "mode"))
}

/// The HRTF source the renderer was asked for (`hrirSource`).
pub fn hrir_source(binaural: Option<&Value>) -> Option<&str> {
    text(binaural, "hrirSource")
}

/// Whether the source `id` is offered under the document's mode: a
/// measured room renders through the virtual room only, so it is listed
/// there, and wherever it is already the source so the select never hides
/// what renders — never under the direct path, where choosing it would
/// only switch the mode under the listener.
pub fn hrir_source_offered(binaural: Option<&Value>, id: &str) -> bool {
    id != BRIR || OutputMode::virtual_room(binaural) || hrir_source(binaural) == Some(BRIR)
}

/// What the viewport's badge says: the path that renders and the set in
/// force, and why that is a fallback when it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathBadge {
    pub path: RenderPath,
    /// "Headphones · KEMAR (measured)", "Measured room · room.sofa, 13
    /// loudspeakers", …
    pub text: String,
    /// What went wrong when what renders is not what was asked for: a SOFA
    /// file that failed to load, a room response still loading, failed, or
    /// wider than the speaker stage.
    pub warning: Option<String>,
}

/// The last component of a path, for a badge.
fn file_name(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or(path).to_owned()
}

/// The badge of the binaural document and the loudspeakers in use.
pub fn path_badge(app: &crate::model::app_state::AppState) -> PathBadge {
    use crate::i18n::{t, tf};
    let binaural = app.binaural.as_ref();
    let path = app.render_path();
    let source = hrir_source(binaural).unwrap_or("saf");
    let label_of = |id: &str| {
        HRIR_SOURCES
            .iter()
            .find(|(s, _)| *s == id)
            .map(|(_, key)| t(key).to_owned())
            .unwrap_or_else(|| id.to_owned())
    };
    // The set in force on headphones, and why it is not what was asked
    // for when it is not. On the speakers none of this renders, so the
    // badge says nothing of it: a headphone setup left behind the output
    // is not a fallback of the sound playing.
    let effective = text(binaural, "hrirEffective").unwrap_or(source);
    let mut hrtf = match effective {
        "sofa" => text(binaural, "hrtfSofaPath")
            .map(file_name)
            .unwrap_or_else(|| label_of("sofa")),
        other => label_of(other),
    };
    let mut warning = None;
    if !path.is_binaural() {
        // Nothing to say.
    } else if source == BRIR {
        // A resident room response is what the stage convolves, on its
        // own loudspeakers (the measured room) or, when they do not fit
        // the stage, on the editable layout's buses mapped to its nearest
        // loudspeakers — the set is still the file, and the badge says so
        // with the layout's error. `hrirEffective` is the HRTF grid's
        // KEMAR meanwhile, which only renders while the file is not
        // resident: loading, or failed.
        let brir = binaural.and_then(|b| b.get("brir"));
        let field = |key: &str| {
            brir.and_then(|b| b.get(key))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        let resident = brir
            .and_then(|b| b.get("loaded"))
            .is_some_and(|l| !l.is_null())
            && field("error").is_none();
        if resident {
            hrtf = text(binaural, "brirSofaPath")
                .map(file_name)
                .unwrap_or_else(|| label_of(BRIR));
            if path != RenderPath::MeasuredRoom {
                warning = Some(match field("layoutError") {
                    Some(error) => format!("{}: {error}", t("binaural.brirLayoutError")),
                    None => t("binaural.brirLoading").to_owned(),
                });
            }
        } else {
            warning = Some(match field("error") {
                Some(error) => format!("{}: {error}", t("binaural.brirError")),
                None => t("binaural.brirLoading").to_owned(),
            });
        }
    } else if effective != source {
        let mut why = tf(
            "binaural.hrtfFallback",
            &[("effective", &label_of(effective))],
        );
        if let Some(error) = text(binaural, "hrirError") {
            why.push_str(": ");
            why.push_str(error);
        }
        warning = Some(why);
    }
    let text = match path {
        RenderPath::Speakers => t("outputMode.speakers").to_owned(),
        RenderPath::Direct => format!("{} · {hrtf}", t("outputMode.headphones")),
        RenderPath::VirtualRoom => format!("{} · {hrtf}", t("outputMode.headphonesVirtual")),
        RenderPath::MeasuredRoom => {
            let file = text(binaural, "brirSofaPath")
                .map(file_name)
                .unwrap_or_else(|| label_of(BRIR));
            let count = binaural
                .and_then(|b| b.get("brir"))
                .and_then(|b| b.get("loaded"))
                .and_then(|l| l.get("emitters"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            format!(
                "{} · {file}, {}",
                t("badge.measuredRoom"),
                tf("badge.loudspeakers", &[("n", &count.to_string())])
            )
        }
    };
    PathBadge {
        path,
        text,
        warning,
    }
}

/// The settings of the parametric HRIR sources as the panel shows them:
/// the pinna model's preset, scale and depth, the PRTF's frequency scale
/// and depth (percent).
#[derive(Clone, Debug, PartialEq)]
pub struct ParametricHrir {
    pub pinna_preset: String,
    pub pinna_d_scale: f32,
    pub pinna_depth: f32,
    pub prtf_freq_scale: f32,
    pub prtf_depth: f32,
}

impl Default for ParametricHrir {
    fn default() -> Self {
        Self {
            pinna_preset: "pbnh".to_owned(),
            pinna_d_scale: 100.0,
            pinna_depth: 100.0,
            prtf_freq_scale: 100.0,
            prtf_depth: 100.0,
        }
    }
}

/// What the renderer's `hrirParams` says of them. It reports the active
/// algorithm's only, or nothing: whatever it does not report is the
/// default, never what an earlier report (another profile's, another
/// algorithm's) left behind.
pub fn parametric_hrir(reported: Option<&Value>) -> ParametricHrir {
    let mut settings = ParametricHrir::default();
    let Some(params) = reported.filter(|p| p.is_object()) else {
        return settings;
    };
    let pct = |key: &str| params.get(key).and_then(Value::as_f64).map(|v| v as f32);
    if let Some(preset) = params.get("preset").and_then(Value::as_str) {
        settings.pinna_preset = preset.to_owned();
        if let Some(v) = pct("dScalePct") {
            settings.pinna_d_scale = v;
        }
        if let Some(v) = pct("depthPct") {
            settings.pinna_depth = v;
        }
    } else {
        if let Some(v) = pct("freqScalePct") {
            settings.prtf_freq_scale = v;
        }
        if let Some(v) = pct("depthPct") {
            settings.prtf_depth = v;
        }
    }
    settings
}

/// The file a bare `sofa` / `brir` choice reopens, by name: the renderer
/// keeps the last file each source named (`hrtfSofaPathLast`,
/// `brirSofaPathLast`). `None` for the other sources, and while none was
/// ever named.
pub fn last_hrir_file(binaural: Option<&Value>, id: &str) -> Option<String> {
    let key = match id {
        "sofa" => "hrtfSofaPathLast",
        BRIR => "brirSofaPathLast",
        _ => return None,
    };
    let path = text(binaural, key)?;
    Some(path.rsplit(['/', '\\']).next().unwrap_or(path).to_owned())
}

/// Where the engine takes head poses from (`tracking.source`). The two
/// hardware sources run the `omniphony-tracker` helper, which the engine
/// launches itself; the OSC address and format are then ignored, and kept.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TrackingSource {
    /// An external program sends orientation to the configured address.
    Osc,
    /// A Waves Nx Head Tracker, over Bluetooth LE.
    Nx,
    /// The Sony Head Tracker app's local UDP feed.
    Sony,
}

/// The Sony Head Tracker app's UDP port when the engine publishes none
/// (`renderer::binaural::DEFAULT_SONY_PORT`).
pub const DEFAULT_SONY_PORT: u16 = 4243;

impl TrackingSource {
    /// The entries offered, in order.
    pub const ALL: [TrackingSource; 3] = [
        TrackingSource::Osc,
        TrackingSource::Nx,
        TrackingSource::Sony,
    ];

    /// The value the control and the state carry.
    pub fn as_str(self) -> &'static str {
        match self {
            TrackingSource::Osc => "osc",
            TrackingSource::Nx => "nx",
            TrackingSource::Sony => "sony",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|s| s.as_str().eq_ignore_ascii_case(code.trim()))
    }

    pub fn i18n_key(self) -> &'static str {
        match self {
            TrackingSource::Osc => "binaural.trackSource.osc",
            TrackingSource::Nx => "binaural.trackSource.nx",
            TrackingSource::Sony => "binaural.trackSource.sony",
        }
    }

    /// The help the helper's status row opens; `None` for OSC, which has no
    /// helper.
    pub fn helper_help_key(self) -> Option<&'static str> {
        match self {
            TrackingSource::Osc => None,
            TrackingSource::Nx => Some("help.binaural.trackerNx"),
            TrackingSource::Sony => Some("help.binaural.trackerSony"),
        }
    }

    /// Whether the engine runs the tracker helper for this source.
    pub fn uses_helper(self) -> bool {
        self != TrackingSource::Osc
    }

    /// Whether the connected engine takes this source: one from before the
    /// helper sources publishes no source at all, and only knows OSC.
    pub fn offered_by(self, binaural: Option<&Value>) -> bool {
        self == TrackingSource::Osc || tracking_text(binaural, "source").is_some()
    }

    /// The source the document reports. An engine from before the helper
    /// sources publishes none, and only knows OSC; a newer engine's source
    /// this build does not know reads as OSC too.
    pub fn from_state(binaural: Option<&Value>) -> Self {
        tracking_text(binaural, "source")
            .and_then(Self::from_code)
            .unwrap_or(TrackingSource::Osc)
    }
}

/// The helper's progress (`tracking.helper.state`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HelperState {
    /// No helper runs (the OSC source, or the output is the speakers).
    Off,
    /// The helper executable was not found.
    Missing,
    Starting,
    Scanning,
    Connecting,
    /// Connected, no pose yet.
    Waiting,
    Receiving,
    /// Connected, but the poses stopped.
    Stale,
    Error,
    /// A state a newer engine reports and this build does not know.
    Unknown,
}

impl HelperState {
    pub fn from_code(code: &str) -> Self {
        match code {
            "off" => HelperState::Off,
            "missing" => HelperState::Missing,
            "starting" => HelperState::Starting,
            "scanning" => HelperState::Scanning,
            "connecting" => HelperState::Connecting,
            "waiting" => HelperState::Waiting,
            "receiving" => HelperState::Receiving,
            "stale" => HelperState::Stale,
            "error" => HelperState::Error,
            _ => HelperState::Unknown,
        }
    }

    /// The label key; `None` for an unknown state, which shows its code.
    pub fn i18n_key(self) -> Option<&'static str> {
        Some(match self {
            HelperState::Off => "binaural.trackerState.off",
            HelperState::Missing => "binaural.trackerState.missing",
            HelperState::Starting => "binaural.trackerState.starting",
            HelperState::Scanning => "binaural.trackerState.scanning",
            HelperState::Connecting => "binaural.trackerState.connecting",
            HelperState::Waiting => "binaural.trackerState.waiting",
            HelperState::Receiving => "binaural.trackerState.receiving",
            HelperState::Stale => "binaural.trackerState.stale",
            HelperState::Error => "binaural.trackerState.error",
            HelperState::Unknown => return None,
        })
    }

    /// A state the user has to act on: its message is a warning.
    pub fn is_problem(self) -> bool {
        matches!(self, HelperState::Missing | HelperState::Error)
    }
}

/// The helper's status as the engine publishes it (`tracking.helper`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct HelperStatus {
    pub state: HelperState,
    /// The state's code as received, shown when it is `Unknown`.
    pub code: String,
    /// The tracker's name, once connected.
    pub device: Option<String>,
    /// Battery level, in percent.
    pub battery: Option<u8>,
    /// The engine's or the helper's explanation, untranslated.
    pub message: Option<String>,
}

impl HelperStatus {
    /// An absent block (an engine from before the helper) reads as `off`.
    pub fn from_state(binaural: Option<&Value>) -> Self {
        let helper = binaural
            .and_then(|b| b.get("tracking"))
            .and_then(|t| t.get("helper"));
        let field = |key: &str| {
            helper
                .and_then(|h| h.get(key))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let code = field("state").unwrap_or_else(|| "off".to_owned());
        let battery = helper
            .and_then(|h| h.get("battery"))
            .and_then(Value::as_f64)
            .filter(|b| b.is_finite())
            .map(|b| b.round().clamp(0.0, 100.0) as u8);
        HelperStatus {
            state: HelperState::from_code(&code),
            code,
            device: field("device"),
            battery,
            message: field("message"),
        }
    }
}

/// The Sony app's port the engine listens to (`tracking.sonyPort`).
pub fn sony_port(binaural: Option<&Value>) -> u16 {
    binaural
        .and_then(|b| b.get("tracking"))
        .and_then(|t| t.get("sonyPort"))
        .and_then(Value::as_u64)
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p != 0)
        .unwrap_or(DEFAULT_SONY_PORT)
}

fn tracking_text<'a>(binaural: Option<&'a Value>, key: &str) -> Option<&'a str> {
    text(binaural.and_then(|b| b.get("tracking")), key)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `hrirParams` does not report is the default, whatever was
    /// reported before: a profile with no parametric source, or with the
    /// other algorithm, leaves nothing of the previous one to be sent.
    #[test]
    fn unreported_parametric_settings_are_the_defaults() {
        let defaults = ParametricHrir::default();
        assert_eq!(parametric_hrir(None), defaults);
        assert_eq!(parametric_hrir(Some(&Value::Null)), defaults);
        let pinna = serde_json::json!({"preset": "rd", "dScalePct": 124, "depthPct": 67});
        assert_eq!(
            parametric_hrir(Some(&pinna)),
            ParametricHrir {
                pinna_preset: "rd".into(),
                pinna_d_scale: 124.0,
                pinna_depth: 67.0,
                ..defaults.clone()
            }
        );
        let prtf = serde_json::json!({"freqScalePct": 90, "depthPct": 40});
        assert_eq!(
            parametric_hrir(Some(&prtf)),
            ParametricHrir {
                prtf_freq_scale: 90.0,
                prtf_depth: 40.0,
                ..defaults
            }
        );
    }
    use serde_json::json;

    fn doc(output: &str, mode: &str, effective: Option<&str>, source: &str) -> Value {
        let mut d = json!({ "outputMode": output, "mode": mode, "hrirSource": source });
        if let Some(effective) = effective {
            d["modeEffective"] = json!(effective);
        }
        d
    }

    /// The select shows the path that renders: a measured room is the
    /// virtual room whatever `mode` says, and a renderer without
    /// `modeEffective` is read from `mode`.
    #[test]
    fn the_output_mode_is_the_path_that_renders() {
        assert_eq!(OutputMode::from_state(None), OutputMode::Speaker);
        let speakers = doc("speaker", "cascaded", Some("cascaded"), "saf");
        assert_eq!(OutputMode::from_state(Some(&speakers)), OutputMode::Speaker);
        let direct = doc("binaural", "direct", Some("direct"), "saf");
        assert_eq!(
            OutputMode::from_state(Some(&direct)),
            OutputMode::BinauralDirect
        );
        let room = doc("binaural", "direct", Some("cascaded"), "brir");
        assert_eq!(
            OutputMode::from_state(Some(&room)),
            OutputMode::BinauralCascaded
        );
        let older = doc("binaural", "cascaded", None, "saf");
        assert_eq!(
            OutputMode::from_state(Some(&older)),
            OutputMode::BinauralCascaded
        );
    }

    /// A measured room is offered under the virtual room, on either output,
    /// and wherever it already is the source; the other sources always.
    #[test]
    fn a_measured_room_is_offered_under_the_virtual_room_only() {
        let direct = doc("binaural", "direct", Some("direct"), "saf");
        assert!(!hrir_source_offered(Some(&direct), BRIR));
        assert!(hrir_source_offered(Some(&direct), "sofa"));
        assert!(hrir_source_offered(Some(&direct), "saf"));
        let virtual_room = doc("binaural", "cascaded", Some("cascaded"), "sofa");
        assert!(hrir_source_offered(Some(&virtual_room), BRIR));
        // On the speakers, the headphone mode that would apply decides.
        let speakers_cascaded = doc("speaker", "cascaded", Some("cascaded"), "saf");
        assert!(hrir_source_offered(Some(&speakers_cascaded), BRIR));
        let speakers_direct = doc("speaker", "direct", Some("direct"), "saf");
        assert!(!hrir_source_offered(Some(&speakers_direct), BRIR));
        // Already the source: shown, so the select never hides what renders.
        let room_under_direct = doc("binaural", "direct", Some("cascaded"), BRIR);
        assert!(hrir_source_offered(Some(&room_under_direct), BRIR));
        assert!(!hrir_source_offered(None, BRIR));
    }

    /// The path follows the output and the mode that renders, and a
    /// measured room only once the topology is on the set's loudspeakers:
    /// a `brir` source without a resident set is the virtual room.
    #[test]
    fn the_render_path_is_what_the_engine_does() {
        assert_eq!(RenderPath::of(None, false), RenderPath::Speakers);
        let speakers = doc("speaker", "cascaded", Some("cascaded"), BRIR);
        assert_eq!(RenderPath::of(Some(&speakers), true), RenderPath::Speakers);
        let direct = doc("binaural", "direct", Some("direct"), "saf");
        assert_eq!(RenderPath::of(Some(&direct), false), RenderPath::Direct);
        let virtual_room = doc("binaural", "cascaded", Some("cascaded"), "sofa");
        assert_eq!(
            RenderPath::of(Some(&virtual_room), false),
            RenderPath::VirtualRoom
        );
        let room_loading = doc("binaural", "direct", Some("cascaded"), BRIR);
        assert_eq!(
            RenderPath::of(Some(&room_loading), false),
            RenderPath::VirtualRoom
        );
        assert_eq!(
            RenderPath::of(Some(&room_loading), true),
            RenderPath::MeasuredRoom
        );
        assert!(!RenderPath::Speakers.is_binaural() && RenderPath::Direct.is_binaural());
        assert!(!RenderPath::Direct.warps_with_room() && RenderPath::VirtualRoom.warps_with_room());
        assert!(
            !RenderPath::Direct.speakers_render() && RenderPath::MeasuredRoom.speakers_render()
        );
    }

    /// The frame everything is drawn in and converted through: the live
    /// room through the speaker stage, the unit room (at the renderer's
    /// distance scale) on the direct path.
    #[test]
    fn the_display_room_is_the_unit_room_on_the_direct_path_only() {
        use crate::model::app_state::{AppState, RoomRatio};
        let mut app = AppState::new(Vec::new());
        app.room_ratio = RoomRatio {
            length: 2.0,
            scale_m: 1.7,
            ..RoomRatio::default()
        };
        app.binaural = Some(json!({
            "outputMode": "binaural", "mode": "direct", "modeEffective": "direct",
            "hrirSource": "saf", "unitScaleM": 3.0,
        }));
        let direct = app.display_room();
        assert_eq!((direct.length, direct.rear, direct.lower), (1.0, 1.0, 1.0));
        assert_eq!(direct.center_blend, 0.0);
        assert_eq!(direct.scale_m, 3.0);
        app.binaural = Some(json!({
            "outputMode": "binaural", "mode": "cascaded", "modeEffective": "cascaded",
            "hrirSource": "saf", "unitScaleM": 3.0,
        }));
        let cascaded = app.display_room();
        assert_eq!((cascaded.length, cascaded.scale_m), (2.0, 1.7));
        app.binaural = Some(json!({ "outputMode": "speaker", "mode": "direct" }));
        assert_eq!(app.display_room().length, 2.0);
    }

    /// The sphere reading is the direct path's (#773): the display frame
    /// carries it there while the renderer has the option on, and nowhere
    /// else, as the renderer applies it nowhere else. A renderer that
    /// publishes no key reads the cube.
    #[test]
    fn the_display_frame_reads_the_sphere_on_the_direct_path_only() {
        use crate::model::app_state::AppState;
        let mut app = AppState::new(Vec::new());
        let binaural = |output: &str, mode: &str, sphere: bool| {
            json!({
                "outputMode": output, "mode": mode, "modeEffective": mode,
                "hrirSource": "saf", "unitScaleM": 2.0, "sphereCoordinates": sphere,
            })
        };
        app.binaural = Some(binaural("binaural", "direct", true));
        assert!(app.reads_on_sphere());
        let frame = app.display_room();
        assert!(frame.sphere);
        assert_eq!((frame.length, frame.lower, frame.scale_m), (1.0, 1.0, 2.0));

        app.binaural = Some(binaural("binaural", "direct", false));
        assert!(!app.reads_on_sphere() && !app.display_room().sphere);
        app.binaural = Some(binaural("binaural", "cascaded", true));
        assert!(!app.reads_on_sphere() && !app.display_room().sphere);
        app.binaural = Some(binaural("speaker", "direct", true));
        assert!(!app.reads_on_sphere() && !app.display_room().sphere);
        app.binaural = Some(json!({
            "outputMode": "binaural", "mode": "direct", "modeEffective": "direct",
        }));
        assert!(!app.reads_on_sphere());
    }

    /// The listening room is read while the reflections are on: the room in
    /// use when the renderer publishes it, the configured one from an older
    /// renderer, nothing with the reflections off or a malformed room.
    #[test]
    fn the_reflection_room_is_the_one_in_use_while_reflections_are_on() {
        use crate::model::app_state::AppState;
        let mut app = AppState::new(Vec::new());
        app.binaural = Some(json!({ "reflections": {
            "enabled": true, "roomM": [4.0, 5.0, 2.7], "roomEffectiveM": [6.7, 6.7, 6.7],
        }}));
        assert_eq!(app.binaural_reflection_room_m(), Some([6.7, 6.7, 6.7]));
        app.binaural = Some(json!({ "reflections": { "enabled": true, "roomM": [4.0, 5.0, 2.7] }}));
        assert_eq!(app.binaural_reflection_room_m(), Some([4.0, 5.0, 2.7]));
        app.binaural =
            Some(json!({ "reflections": { "enabled": false, "roomM": [4.0, 5.0, 2.7] }}));
        assert_eq!(app.binaural_reflection_room_m(), None);
        app.binaural = Some(json!({ "reflections": { "enabled": true, "roomM": [4.0, 0.0, 2.7] }}));
        assert_eq!(app.binaural_reflection_room_m(), None);
        app.binaural = None;
        assert_eq!(app.binaural_reflection_room_m(), None);
    }

    /// A set's geometry is read while its loudspeakers render: the metres
    /// in the set's order, the file's corners when it has them, else a box
    /// around the loudspeakers with a margin, a floor and headroom; the
    /// reach puts its farthest extent at one unit.
    #[test]
    fn a_resident_set_has_its_loudspeakers_and_a_room_to_draw() {
        use crate::model::app_state::{AppState, BrirGeometry};
        use crate::model::layouts::Speaker;
        let speaker: Speaker =
            serde_json::from_value(json!({ "id": "L", "x": -0.5, "y": 0.866, "z": 0.0 }))
                .expect("a speaker");
        let mut app = AppState::new(Vec::new());
        let loaded = json!({
            "emittersM": [[-1.0, 1.7, 0.0], [1.0, 1.7, 0.0], [0.0, -2.0, 0.6]],
            "roomType": "shoebox",
            "roomCornersM": [[-2.0, -3.0, -1.2], [2.0, 3.0, 1.3]],
        });
        app.binaural = Some(json!({ "brir": { "loaded": loaded } }));
        // Not on the set's loudspeakers: nothing to draw as a measured room.
        assert_eq!(app.brir_geometry(), None);
        app.brir_speakers = Some(vec![speaker]);
        let g = app.brir_geometry().expect("geometry");
        assert_eq!(g.emitters_m.len(), 3);
        assert_eq!(g.room_type.as_deref(), Some("shoebox"));
        assert_eq!(g.room_box_m(), [[-2.0, -3.0, -1.2], [2.0, 3.0, 1.3]]);
        assert_eq!(g.reach_m(), 3.0);
        // No corners: the loudspeakers' box, with the margin, floor and headroom.
        let g = BrirGeometry {
            room_corners_m: None,
            ..g
        };
        let [lo, hi] = g.room_box_m();
        let m = BrirGeometry::BOX_MARGIN_M;
        assert!((lo[0] - (-1.0 - m)).abs() < 1e-9 && (hi[0] - (1.0 + m)).abs() < 1e-9);
        assert!((lo[1] - (-2.0 - m)).abs() < 1e-9 && (hi[1] - (1.7 + m)).abs() < 1e-9);
        assert_eq!(lo[2], -BrirGeometry::FLOOR_M);
        assert_eq!(hi[2], BrirGeometry::HEADROOM_M);
        assert!((g.reach_m() - (2.0 + m)).abs() < 1e-9);
        // A renderer without the metres: nothing.
        app.binaural = Some(json!({ "brir": { "loaded": { "emitters": 3 } } }));
        assert_eq!(app.brir_geometry(), None);
    }

    /// The room the render pans in on a BRIR set's loudspeakers is the
    /// published measured room (#803): the scene's frame and the editors'
    /// conversions use its ratios, the loudspeakers are drawn at its scale
    /// and inside its box, and the room panel learns whether the box is an
    /// estimate. A renderer that publishes none pans in the live room,
    /// which the view then keeps.
    #[test]
    fn the_measured_room_in_force_is_the_published_one() {
        use crate::model::app_state::{AppState, RoomRatio};
        use crate::model::layouts::Speaker;
        let speaker: Speaker =
            serde_json::from_value(json!({ "id": "L", "x": -0.5, "y": 0.866, "z": 0.0 }))
                .expect("a speaker");
        let mut app = AppState::new(Vec::new());
        app.room_ratio = RoomRatio {
            width: 1.0,
            length: 2.0,
            height: 1.0,
            rear: 2.0,
            lower: 0.5,
            center_blend: 0.5,
            scale_m: 1.7,
            sphere: false,
            direct: false,
        };
        let loaded = json!({
            "emittersM": [[-1.0, 1.7, 0.0], [1.0, 1.7, 0.0], [0.0, -2.0, 0.6]],
            "roomCornersM": [[-2.0, -3.0, -1.2], [2.0, 3.0, 1.3]],
        });
        let measured = json!({
            "boxM": [[-2.0, -3.0, -1.2], [2.0, 3.0, 1.3]],
            "estimated": false,
            "ratio": {
                "width": 1.0, "length": 1.5, "height": 0.65, "rear": 1.5, "lower": 0.6,
                "centerBlend": 0.5, "scaleM": 2.0,
            },
        });
        let binaural = |brir: serde_json::Value| {
            json!({
                "outputMode": "binaural", "mode": "cascaded", "modeEffective": "cascaded",
                "hrirSource": "brir", "brir": brir,
            })
        };
        app.brir_speakers = Some(vec![speaker]);
        app.binaural = Some(binaural(json!({ "loaded": loaded, "room": measured })));
        assert_eq!(app.render_path(), RenderPath::MeasuredRoom);
        let room = app.brir_room().expect("the measured room");
        assert!(!room.estimated);
        assert_eq!(room.box_m[1], [2.0, 3.0, 1.3]);
        assert_eq!(room.ratio.length, 1.5);
        assert_eq!(
            app.display_room(),
            room.ratio,
            "the scene's frame is the measured room"
        );
        let g = app.brir_geometry().expect("geometry");
        assert_eq!(g.metres_per_unit(), 2.0, "the room's scale, not its reach");
        assert_eq!(g.room_box_m(), room.box_m);

        // An estimate says so; a renderer without the block pans in the
        // live room.
        let mut estimate = measured.clone();
        estimate["estimated"] = json!(true);
        app.binaural = Some(binaural(json!({ "loaded": loaded, "room": estimate })));
        assert!(app.brir_room().expect("the measured room").estimated);
        app.binaural = Some(binaural(json!({ "loaded": loaded })));
        assert_eq!(app.brir_room(), None);
        assert_eq!(app.display_room(), app.room_ratio);
        let g = app.brir_geometry().expect("geometry");
        assert_eq!(g.metres_per_unit(), g.reach_m());
        // Off the set's loudspeakers, the block is not read.
        app.brir_speakers = None;
        app.binaural = Some(binaural(json!({ "loaded": loaded, "room": measured })));
        assert_eq!(app.brir_room(), None);
    }

    /// The badge names the path and the set in force, and says when that
    /// is a fallback: a SOFA file that failed, a room response not yet a
    /// measured room.
    #[test]
    fn the_badge_names_the_path_and_the_set_and_flags_a_fallback() {
        use crate::model::app_state::AppState;
        use crate::model::layouts::Speaker;
        let mut app = AppState::new(Vec::new());
        app.binaural = Some(json!({ "outputMode": "speaker", "mode": "direct" }));
        let badge = path_badge(&app);
        assert_eq!(badge.path, RenderPath::Speakers);
        assert!(badge.warning.is_none());

        app.binaural = Some(json!({
            "outputMode": "binaural", "mode": "direct", "modeEffective": "direct",
            "hrirSource": "saf", "hrirEffective": "saf",
        }));
        let badge = path_badge(&app);
        assert_eq!(badge.path, RenderPath::Direct);
        assert!(badge.text.contains("KEMAR"), "{}", badge.text);
        assert!(badge.warning.is_none());

        // A SOFA file names itself; one that failed is a fallback to KEMAR.
        app.binaural = Some(json!({
            "outputMode": "binaural", "mode": "cascaded", "modeEffective": "cascaded",
            "hrirSource": "sofa", "hrirEffective": "sofa", "hrtfSofaPath": "/hrtf/pp12.sofa",
        }));
        let badge = path_badge(&app);
        assert_eq!(badge.path, RenderPath::VirtualRoom);
        assert!(badge.text.ends_with("pp12.sofa"), "{}", badge.text);
        assert!(badge.warning.is_none());
        app.binaural = Some(json!({
            "outputMode": "binaural", "mode": "direct", "modeEffective": "direct",
            "hrirSource": "sofa", "hrirEffective": "saf", "hrirError": "no such file",
            "hrtfSofaPath": "/hrtf/pp12.sofa",
        }));
        let badge = path_badge(&app);
        assert!(badge.text.contains("KEMAR"), "{}", badge.text);
        assert!(
            badge
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("no such file"))
        );

        // A room response: loading, then too wide, then measured.
        let room = |extra: Value| {
            let mut b = json!({
                "outputMode": "binaural", "mode": "direct", "modeEffective": "cascaded",
                "hrirSource": "brir", "hrirEffective": "saf",
                "brirSofaPath": "/rooms/g.sofa", "brir": { "path": "/rooms/g.sofa" },
            });
            if let Some(o) = extra.as_object() {
                for (k, v) in o {
                    b["brir"][k] = v.clone();
                }
            }
            b
        };
        app.binaural = Some(room(json!({})));
        let badge = path_badge(&app);
        assert_eq!(badge.path, RenderPath::VirtualRoom);
        assert!(
            badge.text.contains("KEMAR"),
            "not resident: the HRTF stage renders"
        );
        assert!(badge.warning.is_some(), "loading is said");
        app.binaural = Some(room(json!({ "error": "not a SOFA file" })));
        let badge = path_badge(&app);
        assert!(badge.text.contains("KEMAR"));
        assert!(
            badge
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("not a SOFA file"))
        );
        // Resident but wider than the stage: the file is what convolves,
        // on the editable layout's buses, and the badge names it.
        app.binaural = Some(room(
            json!({ "loaded": { "emitters": 13 }, "layoutError": "needs 14" }),
        ));
        let badge = path_badge(&app);
        assert_eq!(badge.path, RenderPath::VirtualRoom);
        assert!(
            badge.text.contains("g.sofa") && !badge.text.contains("KEMAR"),
            "{}",
            badge.text
        );
        assert!(
            badge
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("needs 14"))
        );
        // A headphone setup left behind the speakers is no fallback of
        // the sound playing: nothing is said of it.
        let mut on_speakers = room(json!({}));
        on_speakers["outputMode"] = json!("speaker");
        app.binaural = Some(on_speakers);
        let badge = path_badge(&app);
        assert_eq!(badge.path, RenderPath::Speakers);
        assert!(badge.warning.is_none(), "{:?}", badge.warning);
        app.binaural = Some(json!({
            "outputMode": "speaker", "mode": "direct", "modeEffective": "direct",
            "hrirSource": "sofa", "hrirEffective": "saf", "hrirError": "no such file",
            "hrtfSofaPath": "/hrtf/pp12.sofa",
        }));
        assert!(path_badge(&app).warning.is_none());
        let speaker: Speaker =
            serde_json::from_value(json!({ "id": "L", "x": -0.5, "y": 0.866, "z": 0.0 }))
                .expect("a speaker");
        app.brir_speakers = Some(vec![speaker]);
        app.binaural = Some(room(json!({ "loaded": { "emitters": 13 } })));
        let badge = path_badge(&app);
        assert_eq!(badge.path, RenderPath::MeasuredRoom);
        assert!(
            badge.text.contains("g.sofa") && badge.text.contains("13"),
            "{}",
            badge.text
        );
        assert!(badge.warning.is_none());
    }

    /// The file sources name the file a bare choice reopens; nothing named,
    /// or another source, says nothing.
    #[test]
    fn the_file_sources_name_their_last_file() {
        let d = json!({
            "hrtfSofaPathLast": "/hrtf/pp12.sofa",
            "brirSofaPathLast": "C:\\\\rooms\\\\g.sofa",
        });
        assert_eq!(
            last_hrir_file(Some(&d), "sofa").as_deref(),
            Some("pp12.sofa")
        );
        assert_eq!(last_hrir_file(Some(&d), BRIR).as_deref(), Some("g.sofa"));
        assert_eq!(last_hrir_file(Some(&d), "saf"), None);
        let none = json!({ "hrtfSofaPathLast": "", "brirSofaPathLast": "" });
        assert_eq!(last_hrir_file(Some(&none), "sofa"), None);
        assert_eq!(last_hrir_file(None, BRIR), None);
    }

    /// An engine from before the helper sources publishes neither the source
    /// nor the helper: OSC, helper off, the default port.
    #[test]
    fn an_engine_without_the_helper_reads_as_osc() {
        let old = json!({ "tracking": { "address": "/x", "format": "auto" } });
        for doc in [None, Some(&old)] {
            assert_eq!(TrackingSource::from_state(doc), TrackingSource::Osc);
            for source in TrackingSource::ALL {
                assert_eq!(source.offered_by(doc), source == TrackingSource::Osc);
            }
            let status = HelperStatus::from_state(doc);
            assert_eq!(status.state, HelperState::Off);
            assert_eq!(
                (status.device, status.battery, status.message),
                (None, None, None)
            );
            assert_eq!(sony_port(doc), DEFAULT_SONY_PORT);
        }
        let newer = json!({ "tracking": { "source": "future" } });
        assert_eq!(
            TrackingSource::from_state(Some(&newer)),
            TrackingSource::Osc
        );
        assert!(TrackingSource::Nx.offered_by(Some(&newer)));
    }

    #[test]
    fn the_helper_status_is_read_as_published() {
        let d = json!({ "tracking": {
            "source": "sony", "sonyPort": 5000,
            "helper": {
                "state": "receiving", "device": "WH-1000XM5",
                "battery": 79.6, "message": null,
            },
        }});
        let doc = Some(&d);
        assert_eq!(TrackingSource::from_state(doc), TrackingSource::Sony);
        assert_eq!(sony_port(doc), 5000);
        let status = HelperStatus::from_state(doc);
        assert_eq!(status.state, HelperState::Receiving);
        assert_eq!(status.device.as_deref(), Some("WH-1000XM5"));
        assert_eq!(status.battery, Some(80));
        assert_eq!(status.message, None);

        let missing = json!({ "tracking": { "source": "nx", "helper": {
            "state": "missing", "device": "", "battery": null,
            "message": "omniphony-tracker not found",
        }}});
        let status = HelperStatus::from_state(Some(&missing));
        assert_eq!(status.state, HelperState::Missing);
        assert!(status.state.is_problem());
        assert_eq!(status.device, None);
        assert_eq!(
            status.message.as_deref(),
            Some("omniphony-tracker not found")
        );

        let unknown = json!({ "tracking": { "helper": { "state": "pairing" } } });
        let status = HelperStatus::from_state(Some(&unknown));
        assert_eq!(status.state, HelperState::Unknown);
        assert_eq!(status.state.i18n_key(), None);
        assert_eq!(status.code, "pairing");
    }
}
