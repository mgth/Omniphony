use omniphony_geometry::f64 as geometry;
use rosc::OscType;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoordinateFormat {
    Cartesian = 0,
    Polar = 1,
}

// ── helpers ─────────────────────────────────────────────────────────────────

fn unwrap_arg(arg: &OscType) -> f64 {
    match arg {
        OscType::Float(v) => *v as f64,
        OscType::Double(v) => *v,
        OscType::Int(v) => *v as f64,
        OscType::Long(v) => *v as f64,
        _ => f64::NAN,
    }
}

fn unwrap_string(arg: &OscType) -> Option<String> {
    match arg {
        OscType::String(s) => Some(s.clone()),
        _ => None,
    }
}

fn unwrap_blob(arg: &OscType) -> Option<Vec<u8>> {
    match arg {
        OscType::Blob(b) => Some(b.clone()),
        _ => None,
    }
}

fn to_number(v: f64) -> Option<f64> {
    if v.is_finite() { Some(v) } else { None }
}

fn clamp(v: f64, min: f64, max: f64) -> f64 {
    v.max(min).min(max)
}

// Polar -> cartesian comes from `omniphony_geometry`, shared with the renderer.
// The copy that lived here read the angles in the Three.js scene frame while
// labelling the result as ADM, so an object sent at azimuth 90° (hard right)
// was stored at ADM (0, 0, dist) — directly overhead. Objects arriving in polar
// form also carry their angles, and the frontend re-derives cartesian from
// those, which is why this mostly stayed invisible.

/// Classify an object from its name, for renderers that predate the explicit
/// `kind` on `/meta`.
///
/// This is the regular expression the frontend used to run, moved to the
/// backend so the frontend never has to classify. It is a compatibility path,
/// not the rule: a current renderer says what the object is, and this is only
/// consulted when it does not.
///
/// Removable once no renderer older than that field is in use.
fn infer_object_kind(name: Option<&str>) -> Option<String> {
    let name = name?;
    let lower = name.to_ascii_lowercase();
    // Bed->height synthesis: PAD "Ambience_FL", copy-up "Height_Ls_synth",
    // DirAC diffuse "Diffuse_TFL".
    if lower.starts_with("ambience_") || lower.starts_with("diffuse_") {
        return Some("height".to_string());
    }
    if lower.starts_with("height_") && lower.ends_with("_synth") {
        return Some("height".to_string());
    }
    // Phantom extraction and the spectral sector rings.
    if lower.starts_with("phantom_")
        || lower.starts_with("direct_")
        || lower.starts_with("directh_")
    {
        return Some("phantom".to_string());
    }
    None
}

fn find_id_in_address(parts: &[&str]) -> Option<String> {
    let anchors = ["source", "sources", "object", "obj", "track", "channel"];
    let reserved: std::collections::HashSet<&str> = [
        "position",
        "pos",
        "xyz",
        "aed",
        "spherical",
        "polar",
        "angles",
        "remove",
        "delete",
        "off",
        "meta",
    ]
    .iter()
    .copied()
    .collect();

    for i in 0..parts.len().saturating_sub(1) {
        if anchors.contains(&parts[i]) {
            let candidate = parts[i + 1];
            if !reserved.contains(candidate) {
                return Some(candidate.to_string());
            }
        }
    }
    None
}

// ── return types ────────────────────────────────────────────────────────────

#[derive(Debug, Serialize, Clone)]
pub struct Position {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    #[serde(rename = "coordMode")]
    pub coord_mode: String,
    #[serde(rename = "azimuthDeg", skip_serializing_if = "Option::is_none")]
    pub azimuth_deg: Option<f64>,
    #[serde(rename = "elevationDeg", skip_serializing_if = "Option::is_none")]
    pub elevation_deg: Option<f64>,
    #[serde(rename = "distanceM", skip_serializing_if = "Option::is_none")]
    pub distance_m: Option<f64>,
    #[serde(rename = "gainDb", skip_serializing_if = "Option::is_none")]
    pub gain_db: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    #[serde(rename = "directSpeakerIndex", skip_serializing_if = "Option::is_none")]
    pub direct_speaker_index: Option<u32>,
    #[serde(rename = "sourceTag", skip_serializing_if = "Option::is_none")]
    pub source_tag: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
pub struct LogEntry {
    pub seq: u64,
    pub level: String,
    pub target: String,
    pub message: String,
}

#[derive(Debug, Serialize, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OscEvent {
    #[serde(rename = "spatial:frame")]
    SpatialFrame {
        #[serde(rename = "samplePos")]
        sample_pos: i64,
        generation: u64,
        #[serde(rename = "objectCount")]
        object_count: u32,
        #[serde(rename = "coordinateFormat")]
        coordinate_format: u8,
    },

    #[serde(rename = "update")]
    Update {
        id: String,
        position: Position,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    #[serde(rename = "update:meta")]
    UpdateMeta {
        id: String,
        fixed: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        generation: Option<u64>,
        /// `"height"`, `"phantom"`, or absent for an ordinary object.
        #[serde(skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        /// The renderer holds it as static (`false` from a renderer that
        /// predates the field).
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        still: bool,
    },
    #[serde(rename = "update:size")]
    UpdateSize {
        id: String,
        size: [f32; 3],
        #[serde(skip_serializing_if = "Option::is_none")]
        generation: Option<u64>,
    },
    #[serde(rename = "remove")]
    Remove {
        id: String,
    },

    #[serde(rename = "meter:object")]
    MeterObject {
        id: String,
        #[serde(rename = "peakDbfs")]
        peak_dbfs: f64,
        #[serde(rename = "rmsDbfs")]
        rms_dbfs: f64,
        /// Per-crossover-band RMS (extra args after peak/rms), band order
        /// matching the band gain table. Empty when no crossover is active.
        #[serde(rename = "bandRmsDbfs", skip_serializing_if = "Vec::is_empty")]
        band_rms_dbfs: Vec<f64>,
    },

    #[serde(rename = "meter:object:gains")]
    MeterObjectGains {
        id: String,
        gains: Vec<f64>,
    },

    #[serde(rename = "meter:object:band_gains")]
    MeterObjectBandGains {
        id: String,
        band: usize,
        gains: Vec<f64>,
    },

    #[serde(rename = "meter:speaker")]
    MeterSpeaker {
        id: String,
        #[serde(rename = "peakDbfs")]
        peak_dbfs: f64,
        #[serde(rename = "rmsDbfs")]
        rms_dbfs: f64,
    },

    #[serde(rename = "meter:ear")]
    MeterEar {
        id: String,
        #[serde(rename = "peakDbfs")]
        peak_dbfs: f64,
        #[serde(rename = "rmsDbfs")]
        rms_dbfs: f64,
    },

    #[serde(rename = "meter:master")]
    MeterMaster {
        #[serde(rename = "peakDbfs")]
        peak_dbfs: f64,
        #[serde(rename = "rmsDbfs")]
        rms_dbfs: f64,
    },

    #[serde(rename = "meter:drc_gain")]
    MeterDrcGain {
        value: f64,
    },

    #[serde(rename = "state:speaker:gain")]
    StateSpeakerGain {
        id: String,
        gain: f64,
    },
    #[serde(rename = "state:speaker:delay")]
    StateSpeakerDelay {
        id: String,
        delay_ms: f64,
    },
    #[serde(rename = "state:object:mute")]
    StateObjectMute {
        id: String,
        muted: bool,
    },
    #[serde(rename = "state:object:source_tag")]
    StateObjectSourceTag {
        id: String,
        source_tag: String,
    },
    #[serde(rename = "state:speaker:mute")]
    StateSpeakerMute {
        id: String,
        muted: bool,
    },
    #[serde(rename = "state:speaker:spatialize")]
    StateSpeakerSpatialize {
        id: String,
        spatialize: bool,
    },
    #[serde(rename = "state:speaker:name")]
    StateSpeakerName {
        id: String,
        name: String,
    },
    #[serde(rename = "state:speaker:freq_low")]
    StateSpeakerFreqLow {
        id: String,
        freq_low: Option<f32>,
    },
    #[serde(rename = "state:speaker:freq_high")]
    StateSpeakerFreqHigh {
        id: String,
        freq_high: Option<f32>,
    },

    #[serde(rename = "state:capabilities")]
    StateCapabilities {
        value: String,
    },
    #[serde(rename = "state:renderer")]
    StateRenderer {
        value: String,
    },
    #[serde(rename = "state:head_pose")]
    StateHeadPose {
        w: f32,
        x: f32,
        y: f32,
        z: f32,
    },
    #[serde(rename = "state:clip")]
    StateClip {
        speaker: i32,
    },
    /// The output a measurement companion plays level noise on (`-1`: none)
    /// and whether that noise skips the output's gain.
    #[serde(rename = "state:measurement_noise")]
    StateMeasurementNoise {
        output: i32,
        gain_bypassed: bool,
    },
    /// Overlay display preferences (JSON), republished by the engine whenever
    /// they change — including from an mpv keybind, which Studio cannot see.
    StateOverlay {
        json: String,
    },
    #[serde(rename = "state:audio")]
    StateAudio {
        value: String,
    },
    #[serde(rename = "state:layout")]
    StateLayout {
        value: String,
    },
    #[serde(rename = "state:speakers")]
    StateSpeakers {
        value: String,
    },
    #[serde(rename = "state:input")]
    StateInput {
        value: String,
    },
    #[serde(rename = "state:loudness")]
    StateLoudness {
        value: String,
    },
    #[serde(rename = "state:monitoring")]
    StateMonitoring {
        value: String,
    },
    #[serde(rename = "state:profiles")]
    StateProfiles {
        value: String,
    },
    #[serde(rename = "state:session")]
    StateSession {
        value: String,
    },
    #[serde(rename = "state:debug:speaker_gaintable:meta")]
    StateDebugSpeakerGaintableMeta {
        value: String,
    },
    #[serde(rename = "state:debug:speaker_gaintable:chunk")]
    StateDebugSpeakerGaintableChunk {
        bytes: Vec<u8>,
    },
    #[serde(rename = "state:debug:speaker_gaintable:unavailable")]
    StateDebugSpeakerGaintableUnavailable {
        value: String,
    },
    #[serde(rename = "state:debug:speaker_gaintable:uptodate")]
    StateDebugSpeakerGaintableUptodate {
        version: i32,
    },
    #[serde(rename = "state:snapshot_complete")]
    StateSnapshotComplete,
    /// `/state/generation`: where the state the engine sent stands; `full`
    /// in each datagram of a snapshot, with that datagram's index and the
    /// snapshot's count (osc-contract `STATE_GENERATION`).
    #[serde(rename = "state:generation")]
    StateGeneration {
        generation: i32,
        full: bool,
        part: u32,
        parts: u32,
    },
    /// `/state/control_error`: a control this client sent was not applied.
    #[serde(rename = "state:control_error")]
    StateControlError {
        address: String,
        code: String,
        message: String,
    },
    #[serde(rename = "state:realtime:master_gain")]
    StateRealtimeMasterGain {
        value: f64,
        seq: i32,
    },
    #[serde(rename = "state:realtime:speaker_gain")]
    StateRealtimeSpeakerGain {
        id: String,
        value: f64,
        seq: i32,
    },
    #[serde(rename = "state:latency")]
    StateLatency {
        value: f64,
    },
    #[serde(rename = "state:latency:instant")]
    StateLatencyInstant {
        value: f64,
    },
    #[serde(rename = "state:latency:target")]
    StateLatencyTarget {
        value: f64,
    },
    #[serde(rename = "state:latency:target_requested")]
    StateLatencyTargetRequested {
        value: f64,
    },
    #[serde(rename = "state:diag:schema")]
    StateDiagSchema {
        value: String,
    },
    #[serde(rename = "state:diag:values")]
    StateDiagValues {
        value: String,
    },
    #[serde(rename = "state:object_generators")]
    StateObjectGenerators {
        value: String,
    },
    #[serde(rename = "state:phantom")]
    StatePhantom {
        value: String,
    },
    #[serde(rename = "state:options_schema")]
    StateOptionsSchema {
        value: String,
    },
    #[serde(rename = "state:host_options")]
    StateHostOptions {
        value: String,
    },
    #[serde(rename = "state:decode_time_ms")]
    StateDecodeTimeMs {
        value: f64,
    },
    #[serde(rename = "state:render_time_ms")]
    StateRenderTimeMs {
        value: f64,
    },
    /// The box sources must sit in to be heard, as the renderer clamped it.
    #[serde(rename = "state:source_bounds")]
    StateSourceBounds {
        enabled: bool,
        min: [f32; 3],
        max: [f32; 3],
    },
    /// Whether the renderer mutes everything that is not moving, and how long
    /// an object still moves after its last move (absent from a renderer that
    /// predates the hold).
    #[serde(rename = "state:mute_static_objects")]
    StateMuteStaticObjects {
        on: bool,
        #[serde(rename = "holdMs", skip_serializing_if = "Option::is_none")]
        hold_ms: Option<f32>,
    },
    /// Where the object test's source is right now, orbit and clamp applied.
    /// Published by the renderer because it owns the orbit phase — an interface
    /// animating its own copy would drift from what is being heard.
    StateObjectTestPosition {
        x: f64,
        y: f64,
        z: f64,
        peak_dbfs: f64,
        rms_dbfs: f64,
    },
    #[serde(rename = "state:crossover_time_ms")]
    StateCrossoverTimeMs {
        value: f64,
    },
    #[serde(rename = "state:write_time_ms")]
    StateWriteTimeMs {
        value: f64,
    },
    #[serde(rename = "state:frame_duration_ms")]
    StateFrameDurationMs {
        value: f64,
    },
    #[serde(rename = "state:resample_ratio")]
    StateResampleRatio {
        value: f64,
    },
    #[serde(rename = "state:render:bridge_path")]
    StateRenderBridgePath {
        value: String,
    },
    #[serde(rename = "state:render:config_path")]
    StateRenderConfigPath {
        value: String,
    },
    #[serde(rename = "state:render:config_status")]
    StateRenderConfigStatus {
        value: String,
    },
    #[serde(rename = "state:render:version")]
    StateRenderVersion {
        value: String,
    },
    StateRenderExecutable {
        value: String,
    },
    #[serde(rename = "state:render:abi")]
    StateRenderAbi {
        value: String,
    },
    #[serde(rename = "state:render:bridge_api")]
    StateRenderBridgeApi {
        value: String,
    },
    #[serde(rename = "state:render:bridge_error")]
    StateRenderBridgeError {
        value: String,
    },
    /// JSON: the bridges asked for, then each one loaded or failed.
    #[serde(rename = "state:render:bridges")]
    StateRenderBridges {
        value: String,
    },
    #[serde(rename = "state:input_pipe")]
    StateInputPipe {
        value: String,
    },
    /// JSON describing the object test's clip, or its refusal. Passed straight
    /// through: the shape belongs to the renderer, and re-modelling it here
    /// would be one more place to update when a field is added.
    #[serde(rename = "state:object_test:clip")]
    StateObjectTestClip {
        value: String,
    },
    #[serde(rename = "state:osc:metering")]
    StateOscMetering {
        enabled: bool,
    },
    #[serde(rename = "state:osc:diag")]
    StateOscDiag {
        enabled: bool,
    },
    #[serde(rename = "state:render_evaluation:object_size_intervals")]
    StateRenderEvaluationObjectSizeIntervals {
        value: u32,
    },
    #[serde(rename = "state:log_level")]
    StateLogLevel {
        value: String,
    },
    #[serde(rename = "log")]
    Log {
        entry: LogEntry,
    },
    #[serde(rename = "state:render_evaluation:cartesian:x_size")]
    StateRenderEvaluationCartesianXSize {
        value: u32,
    },
    #[serde(rename = "state:render_evaluation:cartesian:y_size")]
    StateRenderEvaluationCartesianYSize {
        value: u32,
    },
    #[serde(rename = "state:render_evaluation:cartesian:z_size")]
    StateRenderEvaluationCartesianZSize {
        value: u32,
    },
    #[serde(rename = "state:render_evaluation:cartesian:z_neg_size")]
    StateRenderEvaluationCartesianZNegSize {
        value: u32,
    },
    #[serde(rename = "state:render_evaluation:polar:azimuth_resolution")]
    StateRenderEvaluationPolarAzimuthResolution {
        value: u32,
    },
    #[serde(rename = "state:render_evaluation:polar:elevation_resolution")]
    StateRenderEvaluationPolarElevationResolution {
        value: u32,
    },
    #[serde(rename = "state:render_evaluation:polar:distance_res")]
    StateRenderEvaluationPolarDistanceRes {
        value: u32,
    },
    #[serde(rename = "state:render_evaluation:polar:distance_max")]
    StateRenderEvaluationPolarDistanceMax {
        value: f64,
    },
    #[serde(rename = "state:render_evaluation:position_interpolation")]
    StateRenderEvaluationPositionInterpolation {
        enabled: bool,
    },
    #[serde(rename = "state:vbap:allow_negative_z")]
    StateVbapAllowNegativeZ {
        enabled: bool,
    },
    #[serde(rename = "state:speakers:recomputing")]
    StateSpeakersRecomputing {
        enabled: bool,
    },
    #[serde(rename = "state:speakers:recompute_error")]
    StateSpeakersRecomputeError {
        message: String,
    },
    #[serde(rename = "state:backend:file:content")]
    StateBackendFileContent {
        backend: String,
        key: String,
        name: String,
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    #[serde(rename = "state:backend:file:list")]
    StateBackendFileList {
        backend: String,
        json: String,
    },
    /// The files of one of the engine's stores (`hrtf`, `filters`, `clips`).
    #[serde(rename = "state:file:list")]
    StateFileList {
        store: String,
        json: String,
    },
    /// How an upload into a store ended: `status` is `stored` or `error`.
    #[serde(rename = "state:file:upload")]
    StateFileUpload {
        store: String,
        name: String,
        status: String,
        message: String,
        /// The id the uploader gave it at `begin`, echoed (empty if none).
        id: String,
    },
    #[serde(rename = "state:backend:file:error")]
    StateBackendFileError {
        backend: String,
        key: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    #[serde(rename = "state:config:save_error")]
    StateConfigSaveError {
        message: String,
    },
    #[serde(rename = "state:config:saved")]
    StateConfigSaved {
        saved: bool,
    },
}

// ── sub-parsers ─────────────────────────────────────────────────────────────

fn parse_omniphony_object_position(
    parts: &[&str],
    args: &[f64],
    raw_args: &[OscType],
    coordinate_format: CoordinateFormat,
) -> Option<OscEvent> {
    if !parts.contains(&"omniphony") || !parts.contains(&"object") {
        return None;
    }
    let explicit_cartesian = parts.contains(&"xyz");
    let explicit_polar =
        parts.contains(&"aed") || parts.contains(&"spherical") || parts.contains(&"polar");
    if !explicit_cartesian && !explicit_polar {
        return None;
    }

    let id = find_id_in_address(parts)?;
    let x = to_number(*args.first()?)?;
    let y = to_number(*args.get(1)?)?;
    let z = to_number(*args.get(2)?)?;

    let direct_speaker_index = args
        .get(3)
        .copied()
        .and_then(to_number)
        .map(|v| v as i64)
        .filter(|&v| v >= 0)
        .map(|v| v as u32);
    let gain_db = args.get(4).copied().and_then(to_number).map(|v| v as i32);

    // Layout after `divergence` removal:
    //   [pos0, pos1, pos2, speaker_idx, gain, priority, ramp, gen, name]  (9 args)
    // Previous payloads carried `divergence` at index 6, shifting the trailing
    // fields by one slot. Probe both layouts for backward compatibility.
    let generation = match raw_args.get(7) {
        Some(OscType::Long(v)) if *v >= 0 => Some(*v as u64),
        Some(OscType::Int(v)) if *v >= 0 => Some(*v as u64),
        _ => match raw_args.get(8) {
            Some(OscType::Long(v)) if *v >= 0 => Some(*v as u64),
            Some(OscType::Int(v)) if *v >= 0 => Some(*v as u64),
            _ => None,
        },
    };

    let name_idx = if raw_args.len() >= 10 {
        9
    } else if raw_args.len() >= 9 {
        8
    } else {
        7
    };
    let name = raw_args
        .get(name_idx)
        .and_then(|a| unwrap_string(a))
        .filter(|s| !s.trim().is_empty());

    let payload_format = if explicit_cartesian {
        CoordinateFormat::Cartesian
    } else if explicit_polar {
        CoordinateFormat::Polar
    } else {
        coordinate_format
    };

    Some(OscEvent::Update {
        id,
        position: Position {
            x: if payload_format == CoordinateFormat::Cartesian {
                x
            } else {
                0.0
            },
            y: if payload_format == CoordinateFormat::Cartesian {
                y
            } else {
                0.0
            },
            z: if payload_format == CoordinateFormat::Cartesian {
                z
            } else {
                0.0
            },
            coord_mode: if payload_format == CoordinateFormat::Cartesian {
                "cartesian".to_string()
            } else {
                "polar".to_string()
            },
            azimuth_deg: if payload_format == CoordinateFormat::Polar {
                Some(x)
            } else {
                None
            },
            elevation_deg: if payload_format == CoordinateFormat::Polar {
                Some(y)
            } else {
                None
            },
            distance_m: if payload_format == CoordinateFormat::Polar {
                Some(z.max(0.0))
            } else {
                None
            },
            gain_db,
            generation,
            direct_speaker_index,
            source_tag: None,
        },
        name,
    })
}

fn parse_omniphony_object_size(
    parts: &[&str],
    args: &[f64],
    raw_args: &[OscType],
) -> Option<OscEvent> {
    if !parts.contains(&"omniphony") || !parts.contains(&"object") || !parts.contains(&"size") {
        return None;
    }
    let id = find_id_in_address(parts)?;
    let w = to_number(args.get(0).copied()?)?.clamp(0.0, 1.0) as f32;
    let d = to_number(args.get(1).copied()?)?.clamp(0.0, 1.0) as f32;
    let h = to_number(args.get(2).copied()?)?.clamp(0.0, 1.0) as f32;
    let generation = match raw_args.get(3) {
        Some(OscType::Long(v)) if *v >= 0 => Some(*v as u64),
        Some(OscType::Int(v)) if *v >= 0 => Some(*v as u64),
        _ => None,
    };
    Some(OscEvent::UpdateSize {
        id,
        size: [w, d, h],
        generation,
    })
}

/// `/omniphony/object/{id}/meta` — fixed-channel flag + canonical label
/// ([Int fixed, String label, Long generation, String kind, Int still]).
/// Additive companion of the positional message
/// (`docs/channel-object-contract.md`, phase 4).
fn parse_omniphony_object_meta(
    parts: &[&str],
    args: &[f64],
    raw_args: &[OscType],
) -> Option<OscEvent> {
    if !parts.contains(&"omniphony") || !parts.contains(&"object") || !parts.contains(&"meta") {
        return None;
    }
    let id = find_id_in_address(parts)?;
    let fixed = to_number(args.first().copied()?)? as i64 != 0;
    let label = raw_args
        .get(1)
        .and_then(|a| unwrap_string(a))
        .filter(|s| !s.trim().is_empty());
    let generation = match raw_args.get(2) {
        Some(OscType::Long(v)) if *v >= 0 => Some(*v as u64),
        Some(OscType::Int(v)) if *v >= 0 => Some(*v as u64),
        _ => None,
    };
    // Appended after `generation`; absent from renderers that predate it, in
    // which case the kind is inferred from the name below.
    let kind = raw_args
        .get(3)
        .and_then(unwrap_string)
        .map(|k| k.trim().to_ascii_lowercase())
        .filter(|k| matches!(k.as_str(), "height" | "phantom"))
        .or_else(|| infer_object_kind(label.as_deref()));
    // Appended after `kind`: 1 while the renderer holds the object as static.
    let still = args
        .get(4)
        .copied()
        .and_then(to_number)
        .is_some_and(|v| v != 0.0);
    Some(OscEvent::UpdateMeta {
        id,
        fixed,
        label,
        generation,
        kind,
        still,
    })
}

fn parse_omniphony_spatial_frame(parts: &[&str], args: &[f64]) -> Option<OscEvent> {
    if parts.len() != 3 || parts[0] != "omniphony" || parts[1] != "spatial" || parts[2] != "frame" {
        return None;
    }
    let sample_pos = to_number(*args.first()?)? as i64;
    let (generation, count_index, format_index) = if args.len() >= 4 {
        (to_number(args[1])? as u64, 2usize, 3usize)
    } else {
        (0u64, 1usize, 2usize)
    };
    let object_count_raw = to_number(*args.get(count_index)?)?;
    let object_count = object_count_raw.max(0.0) as u32;
    let coordinate_format = match args
        .get(format_index)
        .copied()
        .and_then(to_number)
        .unwrap_or(0.0) as i64
    {
        1 => 1u8,
        _ => 0u8,
    };
    Some(OscEvent::SpatialFrame {
        sample_pos,
        generation,
        object_count,
        coordinate_format,
    })
}

fn parse_omniphony_log(parts: &[&str], raw_args: &[OscType]) -> Option<OscEvent> {
    if parts.len() != 2 || parts[0] != "omniphony" || parts[1] != "log" {
        return None;
    }
    let seq = match raw_args.first()? {
        OscType::Long(v) if *v >= 0 => *v as u64,
        OscType::Int(v) if *v >= 0 => *v as u64,
        _ => return None,
    };
    let level = raw_args.get(1).and_then(unwrap_string)?;
    let target = raw_args.get(2).and_then(unwrap_string)?;
    let message = raw_args.get(3).and_then(unwrap_string)?;
    Some(OscEvent::Log {
        entry: LogEntry {
            seq,
            level,
            target,
            message,
        },
    })
}

fn parse_omniphony_state(parts: &[&str], args: &[f64], raw_args: &[OscType]) -> Option<OscEvent> {
    if parts.len() < 3 || parts[0] != "omniphony" || parts[1] != "state" {
        return None;
    }

    match (parts.len(), parts[2]) {
        (3, "latency") => Some(OscEvent::StateLatency {
            value: to_number(*args.first()?)?,
        }),
        (3, "latency_instant") => Some(OscEvent::StateLatencyInstant {
            value: to_number(*args.first()?)?,
        }),
        (3, "latency_target") => Some(OscEvent::StateLatencyTarget {
            value: to_number(*args.first()?)?,
        }),
        (3, "latency_target_requested") => Some(OscEvent::StateLatencyTargetRequested {
            value: to_number(*args.first()?)?,
        }),
        (3, "diag_schema") => Some(OscEvent::StateDiagSchema {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (3, "object_generators") => Some(OscEvent::StateObjectGenerators {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (3, "phantom") => Some(OscEvent::StatePhantom {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (3, "options_schema") => Some(OscEvent::StateOptionsSchema {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (3, "host_options") => Some(OscEvent::StateHostOptions {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (3, "diag_values") => Some(OscEvent::StateDiagValues {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (3, "decode_time_ms") => Some(OscEvent::StateDecodeTimeMs {
            value: to_number(*args.first()?)?,
        }),
        (3, "render_time_ms") => Some(OscEvent::StateRenderTimeMs {
            value: to_number(*args.first()?)?,
        }),
        (3, "crossover_time_ms") => Some(OscEvent::StateCrossoverTimeMs {
            value: to_number(*args.first()?)?,
        }),
        (3, "write_time_ms") => Some(OscEvent::StateWriteTimeMs {
            value: to_number(*args.first()?)?,
        }),
        (3, "frame_duration_ms") => Some(OscEvent::StateFrameDurationMs {
            value: to_number(*args.first()?)?,
        }),
        (3, "resample_ratio") => Some(OscEvent::StateResampleRatio {
            value: to_number(*args.first()?)?,
        }),
        (3, "log_level") => Some(OscEvent::StateLogLevel {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (3, "capabilities") => Some(OscEvent::StateCapabilities {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (3, "renderer") => Some(OscEvent::StateRenderer {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        // Lightweight ~30 Hz head-pose channel (w, x, y, z) for the 3D head;
        // the full renderer state stays at 10 Hz.
        (3, "head_pose") if args.len() >= 4 => Some(OscEvent::StateHeadPose {
            w: to_number(*args.first()?)? as f32,
            x: to_number(args[1])? as f32,
            y: to_number(args[2])? as f32,
            z: to_number(args[3])? as f32,
        }),
        (3, "mute_static_objects") => Some(OscEvent::StateMuteStaticObjects {
            on: to_number(*args.first()?)? != 0.0,
            hold_ms: args.get(1).copied().and_then(to_number).map(|v| v as f32),
        }),
        (3, "source_bounds") => {
            let side = |i: usize| Some(to_number(*args.get(i)?)? as f32);
            Some(OscEvent::StateSourceBounds {
                enabled: to_number(*args.first()?)? != 0.0,
                min: [side(1)?, side(3)?, side(5)?],
                max: [side(2)?, side(4)?, side(6)?],
            })
        }
        (3, "overlay") => Some(OscEvent::StateOverlay {
            json: match raw_args.first() {
                Some(OscType::String(v)) => v.clone(),
                _ => return None,
            },
        }),
        (3, "clip") => Some(OscEvent::StateClip {
            speaker: match raw_args.first() {
                Some(OscType::Int(v)) => *v,
                _ => -1,
            },
        }),
        (3, "audio") => Some(OscEvent::StateAudio {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (3, "layout") => Some(OscEvent::StateLayout {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (3, "speakers") => Some(OscEvent::StateSpeakers {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (3, "input") => Some(OscEvent::StateInput {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (3, "session") => Some(OscEvent::StateSession {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (3, "snapshot_complete") => Some(OscEvent::StateSnapshotComplete),
        (3, "generation") => Some(OscEvent::StateGeneration {
            // The engine's count, compared for equality only: kept as the
            // int it travels as, never through a float.
            generation: match raw_args.first() {
                Some(OscType::Int(generation)) => *generation,
                _ => return None,
            },
            full: args.get(1).copied().and_then(to_number).unwrap_or(0.0) != 0.0,
            part: args
                .get(2)
                .copied()
                .and_then(to_number)
                .unwrap_or(0.0)
                .max(0.0) as u32,
            parts: args
                .get(3)
                .copied()
                .and_then(to_number)
                .unwrap_or(1.0)
                .max(1.0) as u32,
        }),
        (3, "control_error") => Some(OscEvent::StateControlError {
            address: raw_args.first().and_then(unwrap_string)?,
            code: raw_args.get(1).and_then(unwrap_string)?,
            message: raw_args.get(2).and_then(unwrap_string).unwrap_or_default(),
        }),
        (3, "loudness") => Some(OscEvent::StateLoudness {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (3, "monitoring") => Some(OscEvent::StateMonitoring {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (3, "profiles") => Some(OscEvent::StateProfiles {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (4, "object_test") if parts[3] == "position" => {
            Some(OscEvent::StateObjectTestPosition {
                x: to_number(args.first().copied()?)?,
                y: to_number(args.get(1).copied()?)?,
                z: to_number(args.get(2).copied()?)?,
                // Silence if a sender omits them, rather than dropping the
                // position: where the source is matters even unmetered.
                peak_dbfs: args.get(3).copied().and_then(to_number).unwrap_or(-100.0),
                rms_dbfs: args.get(4).copied().and_then(to_number).unwrap_or(-100.0),
            })
        }
        (4, "realtime") => match parts[3] {
            "master_gain" => Some(OscEvent::StateRealtimeMasterGain {
                value: to_number(args.first().copied()?)?,
                seq: to_number(args.get(1).copied()?)? as i32,
            }),
            "speaker_gain" => Some(OscEvent::StateRealtimeSpeakerGain {
                id: to_number(args.first().copied()?)?.round().to_string(),
                value: to_number(args.get(1).copied()?)?,
                seq: to_number(args.get(2).copied()?)? as i32,
            }),
            _ => None,
        },
        (5, "debug") if parts[3] == "speaker_gaintable" => match parts[4] {
            "meta" => Some(OscEvent::StateDebugSpeakerGaintableMeta {
                value: raw_args.first().and_then(unwrap_string)?,
            }),
            "unavailable" => Some(OscEvent::StateDebugSpeakerGaintableUnavailable {
                value: raw_args.first().and_then(unwrap_string)?,
            }),
            "chunk" => Some(OscEvent::StateDebugSpeakerGaintableChunk {
                bytes: raw_args.first().and_then(unwrap_blob)?,
            }),
            "uptodate" => Some(OscEvent::StateDebugSpeakerGaintableUptodate {
                version: to_number(args.first().copied()?)? as i32,
            }),
            _ => None,
        },
        (5, "render_evaluation") if parts[3] == "cartesian" => {
            let value = to_number(*args.first()?)?.max(0.0) as u32;
            match parts[4] {
                "x_size" => Some(OscEvent::StateRenderEvaluationCartesianXSize { value }),
                "y_size" => Some(OscEvent::StateRenderEvaluationCartesianYSize { value }),
                "z_size" => Some(OscEvent::StateRenderEvaluationCartesianZSize { value }),
                "z_neg_size" => Some(OscEvent::StateRenderEvaluationCartesianZNegSize { value }),
                _ => None,
            }
        }
        (4, "render_evaluation") if parts[3] == "object_size_intervals" => {
            Some(OscEvent::StateRenderEvaluationObjectSizeIntervals {
                value: to_number(*args.first()?)?.max(0.0) as u32,
            })
        }
        (4, "render_evaluation") if parts[3] == "position_interpolation" => {
            Some(OscEvent::StateRenderEvaluationPositionInterpolation {
                enabled: to_number(*args.first()?)? != 0.0,
            })
        }
        (5, "render_evaluation") if parts[3] == "polar" => match parts[4] {
            "azimuth_resolution" => {
                let value = to_number(*args.first()?)?.max(0.0) as u32;
                Some(OscEvent::StateRenderEvaluationPolarAzimuthResolution { value })
            }
            "elevation_resolution" => {
                let value = to_number(*args.first()?)?.max(0.0) as u32;
                Some(OscEvent::StateRenderEvaluationPolarElevationResolution { value })
            }
            "distance_res" => Some(OscEvent::StateRenderEvaluationPolarDistanceRes {
                value: to_number(*args.first()?)?.max(0.0) as u32,
            }),
            "distance_max" => Some(OscEvent::StateRenderEvaluationPolarDistanceMax {
                value: to_number(*args.first()?)?.max(0.0),
            }),
            _ => None,
        },
        (4, "vbap") if parts[3] == "allow_negative_z" => Some(OscEvent::StateVbapAllowNegativeZ {
            enabled: to_number(*args.first()?)? != 0.0,
        }),
        (4, "measurement") if parts[3] == "noise" => Some(OscEvent::StateMeasurementNoise {
            output: to_number(*args.first()?)? as i32,
            gain_bypassed: to_number(*args.get(1)?)? != 0.0,
        }),
        (4, "speakers") if parts[3] == "recomputing" => Some(OscEvent::StateSpeakersRecomputing {
            enabled: to_number(*args.first()?)? != 0.0,
        }),
        (4, "speakers") if parts[3] == "recompute_error" => {
            Some(OscEvent::StateSpeakersRecomputeError {
                message: raw_args.first().and_then(unwrap_string).unwrap_or_default(),
            })
        }
        (4, "config") if parts[3] == "save_error" => Some(OscEvent::StateConfigSaveError {
            message: raw_args.first().and_then(unwrap_string).unwrap_or_default(),
        }),
        // [store, json array of {name, bytes}]
        (4, "file") if parts[3] == "list" => Some(OscEvent::StateFileList {
            store: raw_args.first().and_then(unwrap_string)?,
            json: raw_args.get(1).and_then(unwrap_string).unwrap_or_default(),
        }),
        // [store, name, status, message, id?]
        (4, "file") if parts[3] == "upload" => Some(OscEvent::StateFileUpload {
            store: raw_args.first().and_then(unwrap_string)?,
            name: raw_args.get(1).and_then(unwrap_string).unwrap_or_default(),
            status: raw_args.get(2).and_then(unwrap_string).unwrap_or_default(),
            message: raw_args.get(3).and_then(unwrap_string).unwrap_or_default(),
            id: raw_args.get(4).and_then(unwrap_string).unwrap_or_default(),
        }),
        (5, "backend") if parts[3] == "file" => match parts[4] {
            // [backend_id, key, name, content]
            "content" => Some(OscEvent::StateBackendFileContent {
                backend: raw_args.first().and_then(unwrap_string)?,
                key: raw_args.get(1).and_then(unwrap_string)?,
                name: raw_args.get(2).and_then(unwrap_string).unwrap_or_default(),
                content: raw_args.get(3).and_then(unwrap_string).unwrap_or_default(),
                request_id: raw_args.get(4).and_then(unwrap_string),
            }),
            // [backend_id, json_names]
            "list" => Some(OscEvent::StateBackendFileList {
                backend: raw_args.first().and_then(unwrap_string)?,
                json: raw_args.get(1).and_then(unwrap_string).unwrap_or_default(),
            }),
            // [backend_id, key, message]
            "error" => Some(OscEvent::StateBackendFileError {
                backend: raw_args.first().and_then(unwrap_string)?,
                key: raw_args.get(1).and_then(unwrap_string)?,
                message: raw_args.get(2).and_then(unwrap_string).unwrap_or_default(),
                request_id: raw_args.get(3).and_then(unwrap_string),
            }),
            _ => None,
        },
        (4, "config") if parts[3] == "saved" => Some(OscEvent::StateConfigSaved {
            saved: to_number(*args.first()?)? != 0.0,
        }),
        (4, "render") if parts[3] == "bridge_path" => Some(OscEvent::StateRenderBridgePath {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (4, "render") if parts[3] == "config_path" => Some(OscEvent::StateRenderConfigPath {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (4, "render") if parts[3] == "config_status" => Some(OscEvent::StateRenderConfigStatus {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (4, "render") if parts[3] == "version" => Some(OscEvent::StateRenderVersion {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        // Path of the process serving the engine. Two checkouts of the same
        // commit share a build fingerprint, so only this tells Studio whether
        // the renderer answering is the one it would have launched.
        (4, "render") if parts[3] == "executable" => Some(OscEvent::StateRenderExecutable {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        // C-ABI version of the liborender shim hosting the engine
        // ("major.minor"); empty when the engine is linked as a Rust crate.
        (4, "render") if parts[3] == "abi" => Some(OscEvent::StateRenderAbi {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        // The bridge_api version the engine was built against: a decoder
        // bridge loads only if it was built against the same minor.
        (4, "render") if parts[3] == "bridge_api" => Some(OscEvent::StateRenderBridgeApi {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (4, "render") if parts[3] == "bridge_error" => Some(OscEvent::StateRenderBridgeError {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (4, "render") if parts[3] == "bridges" => Some(OscEvent::StateRenderBridges {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (4, "object_test") if parts[3] == "clip" => Some(OscEvent::StateObjectTestClip {
            value: raw_args.first().and_then(unwrap_string)?,
        }),
        (3, "input_pipe") => {
            let value = raw_args.first().and_then(unwrap_string)?;
            Some(OscEvent::StateInputPipe { value })
        }
        (4, "osc") if parts[3] == "metering" => Some(OscEvent::StateOscMetering {
            enabled: to_number(*args.first()?)? != 0.0,
        }),
        (4, "osc") if parts[3] == "diag" => Some(OscEvent::StateOscDiag {
            enabled: to_number(*args.first()?)? != 0.0,
        }),
        (5, kind) if kind == "object" || kind == "speaker" => match parts[4] {
            "gain" if kind == "speaker" => {
                let id = parts[3].parse::<u32>().ok()?.to_string();
                let gain = clamp(to_number(*args.first()?)?, 0.0, 2.0);
                Some(OscEvent::StateSpeakerGain { id, gain })
            }
            "delay" if kind == "speaker" => {
                let id = parts[3].parse::<u32>().ok()?.to_string();
                let delay_ms = clamp(to_number(*args.first()?)?, 0.0, 10_000.0);
                Some(OscEvent::StateSpeakerDelay { id, delay_ms })
            }
            "mute" => {
                let id = if kind == "speaker" {
                    parts[3].parse::<u32>().ok()?.to_string()
                } else {
                    parts[3].to_string()
                };
                let muted = to_number(*args.first()?)? != 0.0;
                if kind == "speaker" {
                    Some(OscEvent::StateSpeakerMute { id, muted })
                } else {
                    Some(OscEvent::StateObjectMute { id, muted })
                }
            }
            "source_tag" if kind == "object" => Some(OscEvent::StateObjectSourceTag {
                id: parts[3].to_string(),
                source_tag: raw_args.first().and_then(unwrap_string)?,
            }),
            "spatialize" if kind == "speaker" => {
                let id = parts[3].parse::<u32>().ok()?.to_string();
                let spatialize = to_number(*args.first()?)? != 0.0;
                Some(OscEvent::StateSpeakerSpatialize { id, spatialize })
            }
            "name" if kind == "speaker" => {
                let id = parts[3].parse::<u32>().ok()?.to_string();
                let name = raw_args.first().and_then(unwrap_string)?;
                Some(OscEvent::StateSpeakerName { id, name })
            }
            "freq_low" if kind == "speaker" => {
                let id = parts[3].parse::<u32>().ok()?.to_string();
                let freq_low = args
                    .first()
                    .copied()
                    .and_then(to_number)
                    .and_then(|v| if v > 0.0 { Some(v as f32) } else { None });
                Some(OscEvent::StateSpeakerFreqLow { id, freq_low })
            }
            "freq_high" if kind == "speaker" => {
                let id = parts[3].parse::<u32>().ok()?.to_string();
                let freq_high = args
                    .first()
                    .copied()
                    .and_then(to_number)
                    .and_then(|v| if v > 0.0 { Some(v as f32) } else { None });
                Some(OscEvent::StateSpeakerFreqHigh { id, freq_high })
            }
            _ => None,
        },
        _ => None,
    }
}

/// The most crossover bands a meter message may name. The renderer splits a
/// speaker into a handful; the bound is what keeps a datagram from sizing
/// the per-object band list (`apply` resizes it to the band named), which
/// an address naming band 2^64 - 1 turned into an allocation failure, and a
/// crash of the listener while it held the live state's lock.
pub const MAX_METER_BANDS: usize = 64;

fn parse_meter(parts: &[&str], args: &[f64]) -> Option<OscEvent> {
    let meter_idx = parts.iter().position(|&p| p == "meter")?;
    let after = &parts[meter_idx..];

    // band gains: meter / object / {id} / band / {b} / gains
    if after.len() >= 6 && after[1] == "object" && after[3] == "band" && after[5] == "gains" {
        let id = after[2].to_string();
        let band: usize = after[4].parse().ok().filter(|&b| b < MAX_METER_BANDS)?;
        let gains: Vec<f64> = args.iter().map(|&v| v.max(0.0)).collect();
        return Some(OscEvent::MeterObjectBandGains { id, band, gains });
    }

    // gains sub-message: meter / object / {id} / gains. The stage sums its
    // bands' gains here, so a loudspeaker carrying every band reads above 1;
    // the readers that need a fraction take their own.
    if after.len() >= 4 && after[1] == "object" && after[3] == "gains" {
        let id = after[2].to_string();
        let gains: Vec<f64> = args.iter().map(|&v| v.max(0.0)).collect();
        return Some(OscEvent::MeterObjectGains { id, gains });
    }

    if after.len() >= 3 {
        let kind = after[1];
        let id = after[2].to_string();
        // Peak ceiling is left high (+24 dBFS) so true over-0 dBFS peaks
        // (clipping) reach the UI instead of being flattened to 0; the RMS that
        // drives the bar stays bounded for a clean fill.
        let peak = clamp(
            args.first().copied().and_then(to_number).unwrap_or(-100.0),
            -100.0,
            24.0,
        );
        let rms = clamp(
            args.get(1).copied().and_then(to_number).unwrap_or(-100.0),
            -100.0,
            0.0,
        );
        match kind {
            "object" => {
                // Any args past (peak, rms) are per-crossover-band RMS values.
                let band_rms_dbfs = args
                    .get(2..)
                    .unwrap_or_default()
                    .iter()
                    .map(|&v| clamp(to_number(v).unwrap_or(-100.0), -100.0, 0.0))
                    .collect();
                return Some(OscEvent::MeterObject {
                    id,
                    peak_dbfs: peak,
                    rms_dbfs: rms,
                    band_rms_dbfs,
                });
            }
            "speaker" => {
                return Some(OscEvent::MeterSpeaker {
                    id,
                    peak_dbfs: peak,
                    rms_dbfs: rms,
                });
            }
            "ear" => {
                return Some(OscEvent::MeterEar {
                    id,
                    peak_dbfs: peak,
                    rms_dbfs: rms,
                });
            }
            _ => {}
        }
    }

    if after.len() == 2 && after[1] == "master" {
        let peak = clamp(
            args.get(0).copied().and_then(to_number).unwrap_or(-100.0),
            -100.0,
            24.0,
        );
        let rms = clamp(
            args.get(1).copied().and_then(to_number).unwrap_or(-100.0),
            -100.0,
            0.0,
        );
        return Some(OscEvent::MeterMaster {
            peak_dbfs: peak,
            rms_dbfs: rms,
        });
    }

    if after.len() == 2 && after[1] == "drc_gain" {
        return Some(OscEvent::MeterDrcGain {
            value: args.get(0).copied().unwrap_or(1.0),
        });
    }

    None
}

#[cfg(test)]
mod tests {
    use super::{CoordinateFormat, OscEvent, parse_osc_message};
    use crate::osc_contract;
    use rosc::OscType;

    #[test]
    fn the_name_fallback_classifies_what_the_regex_used_to() {
        for name in [
            "Ambience_FL",
            "Diffuse_TFL",
            "Height_Ls_synth",
            "AMBIENCE_FR",
        ] {
            assert_eq!(
                super::infer_object_kind(Some(name)).as_deref(),
                Some("height"),
                "{name}"
            );
        }
        for name in ["Phantom_L_C", "Phantom_C", "Direct_FL", "DirectH_FL"] {
            assert_eq!(
                super::infer_object_kind(Some(name)).as_deref(),
                Some("phantom"),
                "{name}"
            );
        }
    }

    /// An ordinary object has no kind — the badge must stay blank rather than
    /// picking one of the synthesized icons.
    #[test]
    fn an_ordinary_name_infers_nothing() {
        for name in ["Dialogue", "Obj_3", "L", "heights"] {
            assert_eq!(super::infer_object_kind(Some(name)), None, "{name}");
        }
        assert_eq!(super::infer_object_kind(None), None);
    }

    /// `Height_x_synth` needs both ends: the prefix alone is a different thing.
    #[test]
    fn the_height_pattern_needs_its_suffix() {
        assert_eq!(super::infer_object_kind(Some("Height_Ls")), None);
        assert_eq!(
            super::infer_object_kind(Some("Height_Ls_synth")).as_deref(),
            Some("height")
        );
    }

    #[test]
    fn parses_object_meta_message() {
        let parsed = parse_osc_message(
            "/omniphony/object/3/meta",
            &[
                OscType::Int(1),
                OscType::String("LFE".to_string()),
                OscType::Long(7),
            ],
            CoordinateFormat::Cartesian,
        );
        assert!(matches!(
            parsed,
            Some(OscEvent::UpdateMeta {
                id,
                fixed: true,
                label: Some(label),
                generation: Some(7),
                ..
            }) if id == "3" && label == "LFE"
        ));
    }

    /// The playout markers are the native Studio's queue's business
    /// (`osc::playout` takes them before the parser). A host that parses
    /// every message it gets with this same function (as the Tauri Studio
    /// did) must see nothing.
    #[test]
    fn playout_markers_are_not_events() {
        for (addr, args) in [
            (
                crate::osc_contract::PLAYOUT_BLOCK,
                vec![OscType::Long(48_000)],
            ),
            (
                crate::osc_contract::PLAYOUT_HEARD,
                vec![OscType::Long(0), OscType::Int(48_000)],
            ),
        ] {
            assert!(
                parse_osc_message(addr, &args, CoordinateFormat::Cartesian).is_none(),
                "{addr} must be ignored by a client that does not follow the sound"
            );
        }
    }

    #[test]
    fn object_meter_extra_args_are_per_band_rms() {
        let parsed = parse_osc_message(
            "/omniphony/meter/object/2",
            &[
                OscType::Float(-3.0),
                OscType::Float(-9.0),
                OscType::Float(-12.0),
                OscType::Float(-40.0),
            ],
            CoordinateFormat::Cartesian,
        );
        assert!(matches!(
            parsed,
            Some(OscEvent::MeterObject {
                id,
                peak_dbfs,
                rms_dbfs,
                band_rms_dbfs,
            }) if id == "2"
                && peak_dbfs == -3.0
                && rms_dbfs == -9.0
                && band_rms_dbfs == vec![-12.0, -40.0]
        ));
    }

    /// A band index past the bound is dropped, not handed on to size a list.
    #[test]
    fn a_band_index_past_the_bound_is_dropped() {
        let gains = |band: &str| {
            parse_osc_message(
                &format!("/omniphony/meter/object/1/band/{band}/gains"),
                &[OscType::Float(0.5)],
                CoordinateFormat::Cartesian,
            )
        };
        assert!(matches!(
            gains("3"),
            Some(OscEvent::MeterObjectBandGains { band: 3, .. })
        ));
        for refused in ["64", "4294967296", "18446744073709551615", "-1"] {
            assert!(gains(refused).is_none(), "band {refused}");
        }
    }

    #[test]
    fn object_meter_without_band_args_keeps_an_empty_band_list() {
        let parsed = parse_osc_message(
            "/omniphony/meter/object/2",
            &[OscType::Float(-3.0), OscType::Float(-9.0)],
            CoordinateFormat::Cartesian,
        );
        assert!(matches!(
            parsed,
            Some(OscEvent::MeterObject { band_rms_dbfs, .. }) if band_rms_dbfs.is_empty()
        ));
    }

    #[test]
    fn object_meta_empty_label_maps_to_none() {
        let parsed = parse_osc_message(
            "/omniphony/object/12/meta",
            &[OscType::Int(0), OscType::String(String::new())],
            CoordinateFormat::Cartesian,
        );
        assert!(matches!(
            parsed,
            Some(OscEvent::UpdateMeta {
                id,
                fixed: false,
                label: None,
                generation: None,
                ..
            }) if id == "12"
        ));
    }

    #[test]
    fn parses_state_speaker_freq_high() {
        let parsed = parse_osc_message(
            "/omniphony/state/speaker/3/freq_high",
            &[OscType::Float(12000.0)],
            CoordinateFormat::Cartesian,
        );
        assert!(matches!(
            parsed,
            Some(OscEvent::StateSpeakerFreqHigh {
                id,
                freq_high: Some(value)
            }) if id == "3" && (value - 12000.0).abs() < f32::EPSILON
        ));
    }

    /// The fifth `/meta` argument says the renderer holds the object as
    /// static; a renderer that predates it sends four, read as not static.
    #[test]
    fn parses_the_still_flag_of_an_object_meta() {
        let meta = |args: &[OscType]| match parse_osc_message(
            "/omniphony/object/12/meta",
            args,
            CoordinateFormat::Cartesian,
        ) {
            Some(OscEvent::UpdateMeta { still, .. }) => Some(still),
            _ => None,
        };
        let head = [
            OscType::Int(0),
            OscType::String(String::new()),
            OscType::Long(3),
            OscType::String(String::new()),
        ];
        assert_eq!(meta(&[&head[..], &[OscType::Int(1)]].concat()), Some(true));
        assert_eq!(meta(&[&head[..], &[OscType::Int(0)]].concat()), Some(false));
        assert_eq!(meta(&head), Some(false));
        assert!(matches!(
            parse_osc_message(
                osc_contract::STATE_MUTE_STATIC_OBJECTS,
                &[OscType::Int(1), OscType::Float(250.0)],
                CoordinateFormat::Cartesian,
            ),
            Some(OscEvent::StateMuteStaticObjects { on: true, hold_ms: Some(h) }) if h == 250.0
        ));
    }

    #[test]
    fn parses_state_source_bounds_as_min_max_pairs() {
        let parsed = parse_osc_message(
            osc_contract::STATE_SOURCE_BOUNDS,
            &[
                OscType::Int(1),
                OscType::Float(-0.5),
                OscType::Float(0.5),
                OscType::Float(-1.0),
                OscType::Float(0.0),
                OscType::Float(0.25),
                OscType::Float(1.0),
            ],
            CoordinateFormat::Cartesian,
        );
        assert!(matches!(
            parsed,
            Some(OscEvent::StateSourceBounds { enabled: true, min, max })
                if min == [-0.5, -1.0, 0.25] && max == [0.5, 0.0, 1.0]
        ));
    }
}

// ── public entry point ───────────────────────────────────────────────────────

pub fn parse_osc_message(
    address: &str,
    raw_args: &[OscType],
    coordinate_format: CoordinateFormat,
) -> Option<OscEvent> {
    let parts_owned: Vec<String> = address
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect();
    let parts: Vec<&str> = parts_owned.iter().map(|s| s.as_str()).collect();

    let args: Vec<f64> = raw_args.iter().map(|a| unwrap_arg(a)).collect();

    // omniphony object position (xyz or aed)
    if let Some(ev) = parse_omniphony_object_position(&parts, &args, raw_args, coordinate_format) {
        return Some(ev);
    }

    // omniphony object size
    if let Some(ev) = parse_omniphony_object_size(&parts, &args, raw_args) {
        return Some(ev);
    }

    // omniphony object meta (fixed-channel flag + label)
    if let Some(ev) = parse_omniphony_object_meta(&parts, &args, raw_args) {
        return Some(ev);
    }

    // omniphony spatial frame
    if let Some(ev) = parse_omniphony_spatial_frame(&parts, &args) {
        return Some(ev);
    }

    if let Some(ev) = parse_omniphony_log(&parts, raw_args) {
        return Some(ev);
    }

    // omniphony state
    if let Some(ev) = parse_omniphony_state(&parts, &args, raw_args) {
        return Some(ev);
    }

    // meters
    if parts.contains(&"meter") {
        return parse_meter(&parts, &args);
    }

    // remove
    if parts
        .iter()
        .any(|&p| p == "remove" || p == "delete" || p == "off")
    {
        let id_from_arg = if !args.is_empty() {
            Some(args[0].to_string())
        } else {
            None
        };
        let id = id_from_arg.or_else(|| find_id_in_address(&parts))?;
        return Some(OscEvent::Remove { id });
    }

    // generic position (cartesian / spherical)
    let id = {
        let from_addr = find_id_in_address(&parts);
        if from_addr.is_none() && args.len() >= 4 {
            Some(args[0].to_string())
        } else {
            from_addr
        }
    }?;

    let numeric_args: Vec<f64> = if find_id_in_address(&parts).is_none() && raw_args.len() >= 4 {
        args[1..]
            .iter()
            .copied()
            .filter(|v| v.is_finite())
            .collect()
    } else {
        args.iter().copied().filter(|v| v.is_finite()).collect()
    };

    if numeric_args.len() < 3 {
        return None;
    }

    let has_spherical = parts
        .iter()
        .any(|&p| matches!(p, "aed" | "spherical" | "polar" | "angles"));

    let (x, y, z) = if has_spherical {
        let (px, py, pz) =
            geometry::from_spherical(numeric_args[0], numeric_args[1], numeric_args[2]);
        (px, py, pz)
    } else {
        (numeric_args[0], numeric_args[1], numeric_args[2])
    };

    Some(OscEvent::Update {
        id,
        position: Position {
            x,
            y,
            z,
            coord_mode: if has_spherical {
                "polar".to_string()
            } else {
                "cartesian".to_string()
            },
            azimuth_deg: if has_spherical {
                Some(numeric_args[0])
            } else {
                None
            },
            elevation_deg: if has_spherical {
                Some(numeric_args[1])
            } else {
                None
            },
            distance_m: if has_spherical {
                Some(numeric_args[2].max(0.0))
            } else {
                None
            },
            gain_db: None,
            generation: None,
            direct_speaker_index: None,
            source_tag: None,
        },
        name: None,
    })
}

pub fn is_heartbeat_address(address: &str) -> HeartbeatResponse {
    let lower = address.to_lowercase();
    if lower == "/omniphony/heartbeat/ack" {
        HeartbeatResponse::Ack
    } else if lower == "/omniphony/heartbeat/unknown" {
        HeartbeatResponse::Unknown
    } else {
        HeartbeatResponse::None
    }
}

pub enum HeartbeatResponse {
    Ack,
    Unknown,
    None,
}

#[cfg(test)]
mod request_id_tests {
    use super::*;
    #[test]
    fn backend_file_reply_tag_is_optional_and_preserved() {
        for tag in [None, Some("request-a")] {
            let mut args = vec![
                OscType::String("script".into()),
                OscType::String("file".into()),
                OscType::String("file.lua".into()),
                OscType::String("return 1".into()),
            ];
            if let Some(tag) = tag {
                args.push(OscType::String(tag.into()));
            }
            let event = parse_osc_message(
                "/omniphony/state/backend/file/content",
                &args,
                CoordinateFormat::Cartesian,
            );
            let Some(OscEvent::StateBackendFileContent { request_id, .. }) = event else {
                panic!("file reply");
            };
            assert_eq!(request_id.as_deref(), tag);
        }
    }
}

/// Datagrams are untrusted: whatever arrives, the parser answers `Some` or
/// `None` and never panics, which would end the listener thread for good.
#[cfg(test)]
mod untrusted_input_tests {
    use super::{CoordinateFormat, parse_osc_message};
    use crate::osc_contract::{ALL_CONTROL, ALL_SESSION, ALL_STATE};
    use rosc::OscType;

    /// Addresses with an id or a field in them, which the contract lists only
    /// as prefixes: one instance of each shape the parser matches.
    const TEMPLATED: &[&str] = &[
        "/omniphony/object/1/xyz",
        "/omniphony/object/1/aed",
        "/omniphony/object/1/size",
        "/omniphony/object/1/meta",
        "/omniphony/spatial/frame",
        "/omniphony/log",
        "/omniphony/state/object/1/mute",
        "/omniphony/state/object/1/source_tag",
        "/omniphony/state/speaker/1/gain",
        "/omniphony/state/speaker/1/delay",
        "/omniphony/state/speaker/1/mute",
        "/omniphony/state/speaker/1/spatialize",
        "/omniphony/state/speaker/1/name",
        "/omniphony/state/speaker/1/freq_low",
        "/omniphony/state/speaker/1/freq_high",
        "/omniphony/meter/object/1",
        "/omniphony/meter/object/1/gains",
        "/omniphony/meter/object/1/band/0/gains",
        "/omniphony/meter/speaker/1",
        "/omniphony/meter/ear/left",
        "/omniphony/meter/master",
    ];

    /// Argument lists a sender may get wrong: none at all, too few, the wrong
    /// type, a non-finite number, and many.
    fn argument_lists() -> Vec<Vec<OscType>> {
        vec![
            vec![],
            vec![OscType::Int(1)],
            vec![OscType::Float(1.0), OscType::Float(2.0)],
            vec![OscType::String("x".into())],
            vec![OscType::Float(f32::NAN)],
            vec![OscType::Nil],
            (0..32).map(OscType::Int).collect(),
            (0..32).map(|i| OscType::String(i.to_string())).collect(),
        ]
    }

    #[test]
    fn no_address_panics_on_missing_or_malformed_arguments() {
        let addresses = ALL_CONTROL
            .iter()
            .chain(ALL_STATE)
            .chain(ALL_SESSION)
            .chain(TEMPLATED)
            .copied();
        let mut checked = 0;
        for address in addresses {
            for args in argument_lists() {
                for format in [CoordinateFormat::Cartesian, CoordinateFormat::Polar] {
                    let outcome = std::panic::catch_unwind(|| {
                        let _ = parse_osc_message(address, &args, format);
                    });
                    assert!(
                        outcome.is_ok(),
                        "{address} with {args:?} panicked the parser"
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked > 1000, "too few cases to mean anything: {checked}");
    }

    #[test]
    fn a_state_message_without_its_value_is_ignored() {
        let parsed =
            parse_osc_message("/omniphony/state/latency", &[], CoordinateFormat::Cartesian);
        assert!(parsed.is_none(), "{parsed:?}");
    }

    #[test]
    fn a_meter_without_its_levels_reads_as_silence() {
        let parsed = parse_osc_message(
            "/omniphony/meter/speaker/1",
            &[],
            CoordinateFormat::Cartesian,
        );
        assert!(
            matches!(
                parsed,
                Some(super::OscEvent::MeterSpeaker { peak_dbfs, rms_dbfs, .. })
                    if peak_dbfs == -100.0 && rms_dbfs == -100.0
            ),
            "{parsed:?}"
        );
    }
}

/// The contract conformance check: every state address the contract crate
/// defines, sent with the arguments its shape table gives, parses to an event.
/// An address added to the contract without a parser arm fails here, where it
/// used to be dropped at run time with nothing but the `ignored` counter going
/// up.
#[cfg(test)]
mod contract_conformance_tests {
    use super::{CoordinateFormat, parse_osc_message};
    use crate::osc_contract::{self, shapes::Arg};
    use rosc::OscType;

    /// State outside the Studio parser's scope. Measurement replies are
    /// point-to-point to the companion; the renderer never broadcasts them.
    const OUTSIDE_STUDIO_PARSER: &[(&str, &str)] = &[
        (
            osc_contract::STATE_SHUTDOWN,
            "osc::handle_message drops the registration on it",
        ),
        (
            osc_contract::STATE_MEASUREMENT,
            "only the requesting measurement companion receives this reply",
        ),
    ];

    fn sample(kind: Arg) -> OscType {
        match kind {
            Arg::Int => OscType::Int(1),
            Arg::Float => OscType::Float(1.0),
            Arg::String => OscType::String("x".into()),
            Arg::Json => OscType::String("{}".into()),
            Arg::Blob => OscType::Blob(vec![0]),
        }
    }

    #[test]
    fn every_state_address_in_the_contract_parses_to_an_event() {
        let mut unread = Vec::new();
        for (address, shape) in osc_contract::shapes::STATE {
            if OUTSIDE_STUDIO_PARSER
                .iter()
                .any(|(skipped, _)| skipped == address)
            {
                continue;
            }
            let args: Vec<OscType> = shape.iter().copied().map(sample).collect();
            if parse_osc_message(address, &args, CoordinateFormat::Cartesian).is_none() {
                unread.push(*address);
            }
        }
        assert!(
            unread.is_empty(),
            "state addresses the Studio parser does not read: {unread:?}"
        );
    }

    /// A malformed message is dropped, not a panic on the receive thread: an
    /// arm that indexed its first argument used to take an empty one down.
    #[test]
    fn a_state_address_without_its_arguments_is_dropped_not_a_panic() {
        for (address, shape) in osc_contract::shapes::STATE {
            let _ = parse_osc_message(address, &[], CoordinateFormat::Cartesian);
            for len in 0..shape.len() {
                let args: Vec<OscType> = shape[..len].iter().copied().map(sample).collect();
                let _ = parse_osc_message(address, &args, CoordinateFormat::Cartesian);
            }
        }
    }
}
