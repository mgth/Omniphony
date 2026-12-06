#![allow(dead_code)]
//! Domain-state appliers and the chunked gain-table reassembly, copied from the
//! Tauri host (`src-tauri/src/osc_listener.rs`). These are pure functions over
//! `AppState` and the OSC socket; keep them in sync with the host.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use rosc::OscType;

use crate::model::app_state::*;
use crate::model::layouts::{Layout, Speaker};
use omniphony_geometry::f64 as geometry;

// ── domain-state payloads (`/omniphony/state/*` JSON documents) ──────────────

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AudioDomainState {
    output_devices: Option<Vec<OutputDeviceOption>>,
    /// The device asked for; null is the renderer's default, said so.
    #[serde(default, deserialize_with = "said")]
    output_device: Option<Option<String>>,
    #[serde(default, deserialize_with = "said")]
    output_device_effective: Option<Option<String>>,
    #[serde(default, deserialize_with = "said")]
    output_host: Option<Option<String>>,
    #[serde(default, deserialize_with = "said")]
    output_backend: Option<Option<String>>,
    #[serde(default, deserialize_with = "said")]
    output_file: Option<Option<String>>,
    #[serde(default, deserialize_with = "said")]
    output_file_format: Option<Option<String>>,
    /// The rate asked for; null is the device's own, said so.
    #[serde(default, deserialize_with = "said")]
    sample_rate: Option<Option<u32>>,
    #[serde(default, deserialize_with = "said")]
    sample_format: Option<Option<String>>,
    #[serde(default, deserialize_with = "said")]
    error: Option<Option<String>>,
    #[serde(default, deserialize_with = "said")]
    latency_target_ms: Option<Option<u32>>,
    /// The latency held in place of the target when the stream needs more;
    /// absent or null while the target holds.
    latency_target_held_ms: Option<f64>,
}

/// A field that was said, null included: `None` only when the document
/// has no such field. The audio document the Studio sends next is built
/// from the device and the rate it holds, so a renderer saying "the
/// default device" or "the native rate" must replace what another profile
/// left there, where a field left out leaves it.
fn said<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    serde::Deserialize::deserialize(deserializer).map(Some)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct InputDomainState {
    mode: Option<String>,
    active_mode: Option<String>,
    apply_pending: Option<bool>,
    drc_mode: Option<String>,
    drc_weight: Option<f32>,
    supported_drc_modes: Option<Vec<String>>,
    channel_tags: Option<Vec<crate::model::app_state::ChannelTag>>,
    requested: Option<RequestedInputDomainState>,
    applied: Option<AppliedInputDomainState>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestedInputDomainState {
    node: Option<String>,
    description: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppliedInputDomainState {
    backend: Option<String>,
    channels: Option<u32>,
    sample_rate: Option<u32>,
    node: Option<String>,
    description: Option<String>,
    stream_format: Option<String>,
    error: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RendererDomainState {
    render_backend: Option<String>,
    render_backend_effective: Option<String>,
    render_evaluation_mode: Option<String>,
    render_evaluation_mode_effective: Option<String>,
    /// `bridge` or `custom`; absent from a renderer before the setting.
    evaluation_grid: Option<String>,
    /// The active bridge's grid, `null` until the renderer knows it.
    evaluation_grid_bridge: Option<crate::model::app_state::BridgeGrid>,
    object_size_intervals: Option<u32>,
    binaural: Option<serde_json::Value>,
    master_gain: Option<f64>,
    auto_gain: Option<bool>,
    auto_gain_ceiling_db: Option<f64>,
    ramp_mode: Option<String>,
    distance_model: Option<String>,
    distance_model_metric: Option<String>,
    room_ratio: Option<RoomRatio>,
    spread: Option<SpreadState>,
    distance_diffuse: Option<DistanceDiffuse>,
    vbap_cartesian: Option<VbapCartesian>,
    vbap_polar: Option<VbapPolar>,
    render_backend_state: Option<RenderBackendState>,
    /// Declared live options (registry RFC phase 1): the renderer's `options`
    /// block, passed through verbatim — no typed mirror needed per option.
    options: Option<serde_json::Value>,
    /// The live fixed-channel-source / routing options, collected by key (flatten) and
    /// mirrored into `AppState` verbatim — see [`LiveOptionsState`].
    #[serde(flatten)]
    live_options: LiveOptionsState,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoudnessDomainState {
    enabled: Option<bool>,
    source: Option<f64>,
    gain: Option<f64>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct MonitoringDomainState {
    meter_rate_hz: Option<f32>,
    diag_rate_hz: Option<f32>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProfilesDomainState {
    active: Option<String>,
    names: Option<Vec<String>>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LayoutDomainState {
    name: Option<String>,
    radius_m: Option<f64>,
    #[serde(default)]
    speakers: Vec<LayoutDomainSpeakerState>,
}

#[derive(serde::Deserialize, Default)]
struct LayoutDomainSpeakerState {
    #[serde(default)]
    id: Option<serde_json::Value>,
    #[serde(default)]
    name: Option<serde_json::Value>,
    #[serde(default)]
    x: Option<f64>,
    #[serde(default)]
    y: Option<f64>,
    #[serde(default)]
    z: Option<f64>,
    #[serde(default, alias = "az", alias = "azimuthDeg", alias = "azimuth_deg")]
    azimuth: Option<f64>,
    #[serde(default, alias = "el", alias = "elevationDeg", alias = "elevation_deg")]
    elevation: Option<f64>,
    #[serde(default, alias = "dist", alias = "distanceM", alias = "distance_m")]
    distance: Option<f64>,
    #[serde(default, alias = "coordinate_mode", alias = "coordMode")]
    coord_mode: Option<String>,
    #[serde(default, alias = "delay")]
    delay_ms: Option<f64>,
    #[serde(default)]
    spatialize: Option<serde_json::Value>,
    #[serde(default, alias = "freq_low")]
    freq_low: Option<f32>,
    #[serde(default, alias = "freq_high")]
    freq_high: Option<f32>,
    #[serde(default, alias = "correctionFilter")]
    correction_filter: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpeakersDomainState {
    #[serde(default)]
    speakers: Vec<SpeakerRuntimeState>,
    #[serde(default, rename = "correctionBypassed")]
    correction_bypassed: bool,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpeakerRuntimeState {
    id: u32,
    gain: Option<f64>,
    #[serde(rename = "delayMs")]
    delay_ms: Option<f64>,
    muted: Option<bool>,
    #[serde(default)]
    correction: Option<SpeakerCorrectionState>,
}

/// `correction` of a `/state/speakers` entry.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpeakerCorrectionState {
    /// `file`, or `live`: taps a measurement client set, not saved yet.
    #[serde(default)]
    origin: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    taps: u64,
    #[serde(default)]
    source_rate: u64,
    #[serde(default)]
    error: Option<String>,
}

impl SpeakerCorrectionState {
    fn into_model(self) -> crate::model::app_state::SpeakerCorrection {
        use crate::model::app_state::SpeakerCorrection;
        match self.state.as_str() {
            "loaded" => SpeakerCorrection::Loaded {
                taps: self.taps,
                source_rate: self.source_rate,
            },
            "error" => SpeakerCorrection::Failed {
                error: self.error.unwrap_or_default(),
            },
            _ => SpeakerCorrection::Pending,
        }
    }
}

fn clamp_layout_value(value: f64, min: f64, max: f64) -> f64 {
    value.max(min).min(max)
}

// Conversions come from `omniphony_geometry`, shared with the renderer. The
// copies that lived here read the ADM coordinates the renderer publishes as if
// they were Three.js scene coordinates — the same missing axis swizzle as
// `layouts.rs`, but on the LIVE layout rather than a file.

fn scalar_string(value: Option<serde_json::Value>, fallback: &str) -> String {
    match value {
        Some(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                fallback.to_string()
            } else {
                trimmed.to_string()
            }
        }
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(serde_json::Value::Bool(v)) => {
            if v {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        _ => fallback.to_string(),
    }
}

fn scalar_spatialize(value: Option<serde_json::Value>) -> u8 {
    match value {
        Some(serde_json::Value::Bool(false)) => 0,
        Some(serde_json::Value::Bool(true)) => 1,
        Some(serde_json::Value::Number(n)) if n.as_f64().unwrap_or(1.0) == 0.0 => 0,
        Some(serde_json::Value::String(s)) if s.trim() == "0" => 0,
        _ => 1,
    }
}

fn normalized_layout_domain_speaker(raw: LayoutDomainSpeakerState) -> Speaker {
    let id = scalar_string(raw.id.or(raw.name), "spk");
    let coord_mode = raw
        .coord_mode
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            if raw.x.is_some() && raw.y.is_some() && raw.z.is_some() {
                "cartesian".to_string()
            } else {
                "polar".to_string()
            }
        });
    let spatialize = scalar_spatialize(raw.spatialize);
    let delay_ms = raw.delay_ms.unwrap_or(0.0).max(0.0);
    let freq_low = raw.freq_low.filter(|value| *value > 0.0);
    let freq_high = raw.freq_high.filter(|value| *value > 0.0);
    let correction_filter = raw.correction_filter.filter(|path| !path.trim().is_empty());

    if let (Some(x), Some(y), Some(z)) = (raw.x, raw.y, raw.z) {
        let x = clamp_layout_value(x, -1.0, 1.0);
        let y = clamp_layout_value(y, -1.0, 1.0);
        let z = clamp_layout_value(z, -1.0, 1.0);
        let (fallback_azimuth, fallback_elevation, fallback_distance) =
            geometry::to_spherical(x, y, z);
        return Speaker {
            id,
            x,
            y,
            z,
            azimuth_deg: raw.azimuth.unwrap_or(fallback_azimuth),
            elevation_deg: raw.elevation.unwrap_or(fallback_elevation),
            distance_m: raw.distance.unwrap_or(fallback_distance).max(0.01),
            coord_mode: if coord_mode == "cartesian" {
                "cartesian".to_string()
            } else {
                "polar".to_string()
            },
            spatialize,
            delay_ms,
            freq_low,
            freq_high,
            correction_filter,
        };
    }

    let azimuth = raw.azimuth.unwrap_or(0.0);
    let elevation = raw.elevation.unwrap_or(0.0);
    let distance_m = raw.distance.unwrap_or(1.0).max(0.01);
    // hydrate_from_spherical already clamps to the normalised cube.
    let (x, y, z) = geometry::hydrate_from_spherical(azimuth, elevation, distance_m);
    Speaker {
        id,
        x,
        y,
        z,
        azimuth_deg: azimuth,
        elevation_deg: elevation,
        distance_m,
        coord_mode: if coord_mode == "cartesian" {
            "cartesian".to_string()
        } else {
            "polar".to_string()
        },
        spatialize,
        delay_ms,
        freq_low,
        freq_high,
        correction_filter,
    }
}

pub fn layout_update_payload(s: &AppState) -> serde_json::Value {
    serde_json::json!({
        "layouts": s.layouts,
        "selectedLayoutKey": s.selected_layout_key
    })
}

pub fn apply_layout_domain_state(s: &mut AppState, value: &str) -> bool {
    // Dedup at the byte-equality level: the renderer re-broadcasts the full
    // layout JSON on stage, on apply and post-recompute, often with identical
    // content. Returning false skips the `layouts:update` emit downstream.
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    let new_hash = hasher.finish();
    if s.last_layout_state_hash == Some(new_hash) {
        return false;
    }

    let Ok(parsed) = serde_json::from_str::<LayoutDomainState>(value) else {
        return false;
    };
    let speakers = parsed
        .speakers
        .into_iter()
        .map(normalized_layout_domain_speaker)
        .collect::<Vec<_>>();
    if speakers.is_empty() {
        // Said empty (a `speakers` list with nothing in it), not left
        // unsaid: the layout shown stays (an empty one has nothing to
        // draw), and what follows one of its speakers is told it is gone.
        let said = serde_json::from_str::<serde_json::Value>(value)
            .ok()
            .and_then(|v| v.get("speakers").map(serde_json::Value::is_array))
            .unwrap_or(false);
        if !said {
            return false;
        }
        s.last_layout_state_hash = Some(new_hash);
        let was = std::mem::replace(&mut s.live_layout_empty, true);
        return !was;
    }
    s.live_layout_empty = false;

    let layout = Layout {
        key: "omniphony-live".to_string(),
        name: parsed
            .name
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "omniphony (live)".to_string()),
        speakers,
        radius_m: parsed.radius_m.unwrap_or(1.0).max(0.01),
    };

    s.layouts.retain(|entry| entry.key != "omniphony-live");
    s.layouts.insert(0, layout);
    s.selected_layout_key = Some("omniphony-live".to_string());
    s.last_layout_state_hash = Some(new_hash);
    true
}

pub fn apply_speakers_domain_state(s: &mut AppState, value: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<SpeakersDomainState>(value) else {
        return false;
    };

    s.speaker_gains.clear();
    s.speaker_mutes.clear();
    s.speaker_corrections.clear();
    s.speaker_live_corrections.clear();
    s.correction_bypassed = parsed.correction_bypassed;

    if let Some(layout) = s
        .layouts
        .iter_mut()
        .find(|entry| entry.key == "omniphony-live")
    {
        for speaker in parsed.speakers {
            let key = speaker.id.to_string();
            let gain = speaker.gain.unwrap_or(1.0).clamp(0.0, 2.0);
            if (gain - 1.0).abs() > f64::EPSILON {
                s.speaker_gains.insert(key.clone(), gain);
            }
            if speaker.muted.unwrap_or(false) {
                s.speaker_mutes.insert(key.clone(), 1);
            }
            if let Some(delay_ms) = speaker.delay_ms {
                if let Some(layout_speaker) = layout.speakers.get_mut(speaker.id as usize) {
                    layout_speaker.delay_ms = delay_ms.max(0.0);
                }
            }
            if let Some(correction) = speaker.correction {
                if correction.origin == "live" {
                    s.speaker_live_corrections.insert(key.clone());
                }
                s.speaker_corrections.insert(key, correction.into_model());
            }
        }
    }

    true
}

pub fn apply_audio_domain_state(s: &mut AppState, value: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<AudioDomainState>(value) else {
        return false;
    };
    if let Some(devices) = parsed.output_devices {
        s.set_audio_output_devices(devices);
    }
    // A field said null is cleared, as one said empty is: what the next
    // audio document and the form are built from must not keep another
    // profile's value. A field left out is left alone.
    if let Some(output_device) = parsed.output_device {
        s.set_audio_requested_output_device(output_device.as_deref().unwrap_or_default());
    }
    if let Some(effective) = parsed.output_device_effective {
        s.set_audio_effective_output_device(effective.as_deref().unwrap_or_default());
    }
    if let Some(output_host) = parsed.output_host {
        s.set_audio_output_host(output_host.as_deref().unwrap_or_default());
    }
    if let Some(output_backend) = parsed.output_backend {
        s.set_audio_output_backend(output_backend);
    }
    if let Some(output_file) = parsed.output_file {
        s.set_audio_output_file(output_file);
    }
    if let Some(output_file_format) = parsed.output_file_format {
        s.set_audio_output_file_format(output_file_format);
    }
    if let Some(sample_rate) = parsed.sample_rate {
        s.set_audio_sample_rate_value(sample_rate.unwrap_or(0));
    }
    if let Some(sample_format) = parsed.sample_format {
        match sample_format {
            Some(format) => s.set_audio_sample_format(format),
            None => s.audio.audio_sample_format = None,
        }
    }
    if let Some(error) = parsed.error {
        s.set_audio_error(error.as_deref().unwrap_or_default());
    }
    if let Some(latency_target_ms) = parsed.latency_target_ms {
        // What was asked for; the target in effect is the engine's own
        // word (its scalar), which a null here does not take away.
        let target = latency_target_ms.map(i64::from);
        if target.is_some() {
            s.latency.latency_target_ms = target;
        }
        s.latency.latency_requested_ms = target;
    }
    // Every document says it: one without the field means the target holds.
    s.latency.latency_held_ms = parsed.latency_target_held_ms.map(|ms| ms.round() as i64);
    true
}

pub fn apply_input_domain_state(s: &mut AppState, value: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<InputDomainState>(value) else {
        return false;
    };
    // Canonicalise before the state is stored, so what the frontend receives
    // never carries a protocol alias. An unrecognised mode is dropped rather
    // than stored: a mode nothing can act on is worse than the last good one.
    if let Some(mode) = parsed.mode {
        if let Some(normalized) = normalize_input_mode(&mode) {
            s.input_mode = Some(normalized.to_string());
        }
    }
    if let Some(active_mode) = parsed.active_mode {
        if let Some(normalized) = normalize_input_mode(&active_mode) {
            s.input_active_mode = Some(normalized.to_string());
        }
    }
    if let Some(apply_pending) = parsed.apply_pending {
        s.input_apply_pending = Some(if apply_pending { 1 } else { 0 });
    }
    if let Some(drc_mode) = parsed.drc_mode {
        s.drc_mode = Some(drc_mode);
    }
    if let Some(drc_weight) = parsed.drc_weight {
        s.drc_weight = Some(drc_weight.clamp(0.0, 1.0));
    }
    if let Some(supported_drc_modes) = parsed.supported_drc_modes {
        s.supported_drc_modes = supported_drc_modes;
    }
    if let Some(channel_tags) = parsed.channel_tags {
        s.channel_tags = channel_tags;
    }
    if let Some(requested) = parsed.requested {
        s.live_input.node = requested.node;
        s.live_input.description = requested.description;
    }
    if let Some(applied) = parsed.applied {
        s.input_backend = applied.backend;
        s.input_channels = applied.channels;
        s.input_sample_rate = applied.sample_rate;
        s.input_node = applied.node;
        s.input_description = applied.description;
        s.input_stream_format = applied.stream_format;
        s.input_error = applied.error;
    }
    true
}

/// The speakers of `binaural.brir.layout`: the BRIR set's loudspeakers the
/// render pans onto, in the layout state's shape. `None` while the editable
/// layout renders (the key absent or null).
fn brir_layout_speakers(binaural: &serde_json::Value) -> Option<Vec<Speaker>> {
    let layout = binaural.get("brir")?.get("layout")?;
    let parsed = <LayoutDomainState as serde::Deserialize>::deserialize(layout).ok()?;
    let speakers: Vec<Speaker> = parsed
        .speakers
        .into_iter()
        .map(normalized_layout_domain_speaker)
        .collect();
    (!speakers.is_empty()).then_some(speakers)
}

pub fn apply_renderer_domain_state(s: &mut AppState, value: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<RendererDomainState>(value) else {
        return false;
    };
    if let Some(render_backend) = parsed.render_backend {
        s.render_backend_state.selection = Some(render_backend);
    }
    if let Some(render_backend_effective) = parsed.render_backend_effective {
        s.render_backend_state.effective = Some(render_backend_effective);
    }
    if let Some(render_evaluation_mode) = parsed.render_evaluation_mode {
        s.render_evaluation_mode_state.selection = Some(render_evaluation_mode);
    }
    if let Some(render_evaluation_mode_effective) = parsed.render_evaluation_mode_effective {
        s.render_evaluation_mode_state.effective = Some(render_evaluation_mode_effective);
    }
    if let Some(object_size_intervals) = parsed.object_size_intervals {
        s.object_size_intervals = object_size_intervals;
    }
    // Together: a renderer that says where the grid comes from also says
    // what the bridge's grid is, `null` included.
    if let Some(source) = parsed.evaluation_grid {
        s.evaluation_grid = Some(source);
        s.evaluation_grid_bridge = parsed.evaluation_grid_bridge;
    }
    if let Some(binaural) = parsed.binaural {
        s.brir_speakers = brir_layout_speakers(&binaural);
        s.binaural = Some(binaural);
    }
    if let Some(master_gain) = parsed.master_gain {
        s.master_gain = Some(master_gain);
    }
    if let Some(auto_gain) = parsed.auto_gain {
        s.auto_gain = Some(auto_gain);
    }
    if let Some(auto_gain_ceiling_db) = parsed.auto_gain_ceiling_db {
        s.auto_gain_ceiling_db = Some(auto_gain_ceiling_db);
    }
    if let Some(ramp_mode) = parsed.ramp_mode {
        s.audio.ramp_mode = Some(ramp_mode);
    }
    if let Some(distance_model) = parsed.distance_model {
        s.distance_model.value = Some(distance_model);
    }
    if let Some(distance_model_metric) = parsed.distance_model_metric {
        s.distance_model.metric = Some(distance_model_metric);
    }
    if let Some(room_ratio) = parsed.room_ratio {
        s.room_ratio = room_ratio;
    }
    if let Some(spread) = parsed.spread {
        s.spread = spread;
    }
    if let Some(distance_diffuse) = parsed.distance_diffuse {
        s.distance_diffuse = distance_diffuse;
    }
    if let Some(vbap_cartesian) = parsed.vbap_cartesian {
        s.vbap_cartesian = vbap_cartesian;
    }
    if let Some(vbap_polar) = parsed.vbap_polar {
        s.vbap_polar = vbap_polar;
    }
    if let Some(mut render_backend_state) = parsed.render_backend_state {
        // Validate before storing, so the snapshot the frontend receives is
        // already correct rather than merely reported.
        render_backend_state.sanitize();
        s.render_backend_state = render_backend_state;
    }
    if let Some(options) = parsed.options {
        s.options = Some(options);
    }
    // The renderer domain always carries the full option set, so mirror it
    // wholesale (an explicit `virtualBed: null` must reach the UI — it means
    // "no saved bed", which triggers the one-shot canonical-bed materialise).
    s.live_options = parsed.live_options;
    true
}

pub fn apply_loudness_domain_state(s: &mut AppState, value: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<LoudnessDomainState>(value) else {
        return false;
    };
    if let Some(enabled) = parsed.enabled {
        s.loudness = Some(if enabled { 1 } else { 0 });
    }
    s.loudness_source = parsed.source;
    s.loudness_gain = parsed.gain;
    true
}

pub fn apply_profiles_domain_state(s: &mut AppState, value: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<ProfilesDomainState>(value) else {
        return false;
    };
    if let Some(active) = parsed.active {
        s.active_profile = Some(active);
    }
    if let Some(names) = parsed.names {
        s.profile_names = names;
    }
    true
}

pub fn apply_monitoring_domain_state(s: &mut AppState, value: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<MonitoringDomainState>(value) else {
        return false;
    };
    if parsed.meter_rate_hz.is_some() {
        s.meter_rate_hz = parsed.meter_rate_hz;
    }
    if parsed.diag_rate_hz.is_some() {
        s.diag_rate_hz = parsed.diag_rate_hz;
    }
    true
}

// ── speaker gain table reassembly (chunked, compressed artifact over OSC) ──────
// Chunks arrive as `[version u32 LE][chunk_index u32 LE][artifact bytes]`. We
// reassemble per version, then inflate + decode the evaluation-artifact byte
// format (mirror of renderer's evaluation_artifact: MAGIC "OEVL" + version +
// metadata_len + payload_len + metadata JSON + zlib payload of f32 positions and
// gains) and emit the whole table to JS once. Kept in a module static — the OSC
// receive path is the only writer — to avoid threading a buffer through AppState.
/// One in-flight chunked transfer.
struct GainTableAsm {
    chunk_count: usize,
    /// Bytes received so far, bounded by [`GAINTABLE_MAX_BYTES`].
    received: usize,
    chunks: std::collections::BTreeMap<u32, Vec<u8>>,
    /// Last time a chunk (or the meta) arrived; drives the stall → NACK timer.
    last_activity: Option<Instant>,
    nack_rounds: u8,
    /// Arrival order, used to evict the oldest when over capacity.
    started: Instant,
}

/// In-flight transfers, keyed by payload version.
///
/// A **map**, not a single slot: the renderer pushes one field per subscribed
/// target, and rapid topology changes queue several transfers back to back. A
/// single slot meant an arriving transfer wiped the one still streaming, whose
/// remaining chunks were then dropped as foreign — the client never completed
/// it and never asked again, so a display could sit on a stale field
/// indefinitely. Keyed by version, concurrent transfers simply coexist.
static GAINTABLE: Mutex<std::collections::BTreeMap<u32, GainTableAsm>> =
    Mutex::new(std::collections::BTreeMap::new());

/// Most transfers reassembled at once. Beyond this the oldest is dropped: it is
/// either finished or hopeless, and an unbounded map is a memory leak on a
/// client that keeps missing chunks.
const GAINTABLE_MAX_INFLIGHT: usize = 6;

/// Largest gain-table artifact accepted, compressed as received and inflated
/// as decoded: the engine's own evaluation-table budget. The transfer arrives
/// on a port open to the network, so its sizes — the meta's chunk count, the
/// chunks themselves, the inflated payload, the dimensions in its metadata —
/// are all bounded before anything is allocated from them.
const GAINTABLE_MAX_BYTES: usize = 256 << 20;
/// Most chunks a transfer may announce: the budget in the engine's 1 KiB
/// chunks. A larger count would have the NACK list every index up to it.
const GAINTABLE_MAX_CHUNKS: usize = GAINTABLE_MAX_BYTES / 1024;

// Reliability for the chunked UDP transfer: if the burst stalls (lost datagrams),
// re-request just the missing chunk indices. The receive buffer already absorbs the
// burst itself; this recovers real network loss for the remote (Studio ≠ renderer
// host) case. The renderer's `/nack` handler resends from a deterministic rebuild.
const GAINTABLE_NACK_TIMEOUT: Duration = Duration::from_millis(120);
const GAINTABLE_MAX_NACK_ROUNDS: u8 = 12;
// Cap indices per NACK datagram to stay under a typical MTU.
const GAINTABLE_NACK_MAX_INDICES: usize = 256;

pub fn gaintable_on_meta(json: &str) {
    let v: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
    let version = v.get("version").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
    let chunk_count = v.get("chunk_count").and_then(|x| x.as_u64()).unwrap_or(0);
    if chunk_count == 0 || chunk_count > GAINTABLE_MAX_CHUNKS as u64 {
        if chunk_count != 0 {
            log::warn!("[osc] gaintable: refusing a transfer of {chunk_count} chunks");
        }
        return;
    }
    let chunk_count = chunk_count as usize;
    let now = Instant::now();
    if let Ok(mut map) = GAINTABLE.lock() {
        // A repeated meta for a version already in flight restarts *that*
        // transfer only, leaving the others untouched.
        map.insert(
            version,
            GainTableAsm {
                chunk_count,
                received: 0,
                chunks: std::collections::BTreeMap::new(),
                last_activity: Some(now),
                nack_rounds: 0,
                started: now,
            },
        );
        while map.len() > GAINTABLE_MAX_INFLIGHT {
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, asm)| asm.started)
                .map(|(version, _)| *version)
            {
                log::warn!("[osc] gaintable: dropping oldest in-flight transfer {oldest}");
                map.remove(&oldest);
            } else {
                break;
            }
        }
    }
}

/// Every stalled transfer's `(version, missing_indices)` to re-request (arming
/// their next round); a transfer is abandoned after `GAINTABLE_MAX_NACK_ROUNDS`.
///
/// All of them, not just one: with several transfers in flight, recovering only
/// the first would leave the others to rot — the silent-staleness failure this
/// map exists to prevent.
pub fn gaintable_check_nack(now: Instant) -> Vec<(u32, Vec<u32>)> {
    let Ok(mut map) = GAINTABLE.lock() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut abandoned = Vec::new();
    for (version, asm) in map.iter_mut() {
        let Some(last) = asm.last_activity else {
            continue;
        };
        if now.duration_since(last) < GAINTABLE_NACK_TIMEOUT {
            continue;
        }
        if asm.nack_rounds >= GAINTABLE_MAX_NACK_ROUNDS {
            log::warn!(
                "[osc] gaintable transfer {version} abandoned: {}/{} chunks after {} NACK rounds",
                asm.chunks.len(),
                asm.chunk_count,
                asm.nack_rounds
            );
            abandoned.push(*version);
            continue;
        }
        let missing: Vec<u32> = (0..asm.chunk_count as u32)
            .filter(|i| !asm.chunks.contains_key(i))
            .collect();
        if missing.is_empty() {
            continue;
        }
        asm.nack_rounds += 1;
        asm.last_activity = Some(now);
        out.push((*version, missing));
    }
    for version in abandoned {
        map.remove(&version);
    }
    out
}

/// The NACK messages asking the renderer again for gain-table `version`'s
/// `missing` chunks, a bounded number of indices each. The listener sends
/// them on its link to the renderer.
pub fn gaintable_nack_messages(version: u32, missing: &[u32]) -> Vec<Vec<OscType>> {
    missing
        .chunks(GAINTABLE_NACK_MAX_INDICES)
        .map(|group| {
            let mut args = Vec::with_capacity(group.len() + 1);
            args.push(OscType::Int(version as i32));
            args.extend(group.iter().map(|&i| OscType::Int(i as i32)));
            args
        })
        .collect()
}

/// Copied from the host's `commands/input.rs`.
pub fn normalize_input_mode(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "bridge" | "pipe_bridge" => Some("pipe_bridge"),
        "live" | "pipewire" | "pipewire_bridge" => Some("pipewire"),
        _ => None,
    }
}

/// One crossover band of a band-aware gain table.
#[derive(Debug, Clone)]
pub struct BandEdge {
    pub low_hz: f64,
    pub high_hz: Option<f64>,
}

/// A decoded gain-table artifact. The host hands these to the webview as JSON
/// (`speaker_gaintable` event); here they stay typed.
#[derive(Debug, Clone)]
pub enum GainTable {
    /// "OBGT": one speaker's band-aware cartesian table (or the all-speaker
    /// energy field when `speaker_index == -1`). `data` is the inflated f32
    /// payload: grid positions first, then per-band gains, in the order the
    /// webview's `Float32Array` views slice it.
    CartesianBands {
        version: u32,
        speaker_index: i64,
        x_count: usize,
        y_count: usize,
        z_count: usize,
        band_count: usize,
        bands: Vec<BandEdge>,
        data: Vec<f32>,
    },
    /// "OEVL" cartesian domain: per-speaker gains over an x/y/z grid.
    Cartesian {
        version: u32,
        speaker_count: usize,
        x_positions: Vec<f32>,
        y_positions: Vec<f32>,
        z_positions: Vec<f32>,
        /// `x_count * y_count * z_count * speaker_count`.
        gains: Vec<f32>,
    },
    /// "OEVL" polar domain.
    Polar {
        version: u32,
        speaker_count: usize,
        azimuth_positions: Vec<f32>,
        elevation_positions: Vec<f32>,
        distance_positions: Vec<f32>,
        gains: Vec<f32>,
    },
}

impl GainTable {
    /// Speaker index this table describes; whole-layout tables report `-1`.
    pub fn speaker_index(&self) -> i64 {
        match self {
            GainTable::CartesianBands { speaker_index, .. } => *speaker_index,
            GainTable::Cartesian { .. } | GainTable::Polar { .. } => -1,
        }
    }

    pub fn version(&self) -> u32 {
        match self {
            GainTable::CartesianBands { version, .. }
            | GainTable::Cartesian { version, .. }
            | GainTable::Polar { version, .. } => *version,
        }
    }
}

pub fn gaintable_on_chunk(bytes: &[u8]) -> Option<GainTable> {
    if bytes.len() < 8 {
        return None;
    }
    let version = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let index = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    let artifact = {
        let mut map = GAINTABLE.lock().ok()?;
        // Route the chunk to ITS transfer: another one being in flight is no
        // longer a reason to drop it.
        let asm = map.get_mut(&version)?;
        // An index the meta did not announce is not part of the transfer.
        if index as usize >= asm.chunk_count {
            return None;
        }
        let payload = &bytes[8..];
        let previous = asm.chunks.get(&index).map_or(0, Vec::len);
        asm.received = asm.received - previous + payload.len();
        if asm.received > GAINTABLE_MAX_BYTES {
            log::warn!("[osc] gaintable transfer {version} exceeds its budget; dropped");
            map.remove(&version);
            return None;
        }
        asm.chunks.insert(index, payload.to_vec());
        asm.last_activity = Some(Instant::now());
        if asm.chunks.len() != asm.chunk_count {
            return None;
        }
        let mut artifact = Vec::new();
        for c in asm.chunks.values() {
            artifact.extend_from_slice(c);
        }
        map.remove(&version);
        artifact
    };
    decode_evaluation_artifact(&artifact, version)
}

fn inflate(bytes: &[u8]) -> Option<Vec<u8>> {
    inflate_at_most(bytes, GAINTABLE_MAX_BYTES)
}

/// Inflate `bytes`, refusing a payload that inflates past `limit`: a few
/// kilobytes of zlib can stand for gigabytes.
fn inflate_at_most(bytes: &[u8], limit: usize) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut raw = Vec::new();
    flate2::read::ZlibDecoder::new(bytes)
        .take(limit as u64 + 1)
        .read_to_end(&mut raw)
        .ok()?;
    (raw.len() <= limit).then_some(raw)
}

fn f32_le(raw: &[u8]) -> Vec<f32> {
    raw.chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect()
}

/// Decode the band-aware gain table ("OBGT") for one speaker.
fn decode_band_gaintable(bytes: &[u8], version: u32) -> Option<GainTable> {
    if bytes.len() < 16 || &bytes[0..4] != b"OBGT" {
        return None;
    }
    let (metadata, raw) = artifact_parts(bytes)?;

    let dim = |k: &str| metadata.get(k).and_then(|x| x.as_u64()).map(|x| x as usize);
    let x_count = dim("x_count")?;
    let y_count = dim("y_count")?;
    let z_count = dim("z_count")?;
    let band_count = dim("band_count")?;
    // The grid positions, then one gain per cell and band: the dimensions
    // come from the network, so the payload must hold what they announce,
    // with no product overflowing on the way.
    if [x_count, y_count, z_count, band_count].contains(&0) {
        return None;
    }
    let positions = x_count.checked_add(y_count)?.checked_add(z_count)?;
    let floats = cells(&[x_count, y_count, z_count, band_count])?.checked_add(positions)?;
    if raw.len() / 4 < floats {
        return None;
    }
    // Signed: -1 (GLOBAL_ENERGY_INDEX) marks the all-speaker energy field, and
    // an unsigned read would silently fold it onto speaker 0.
    let speaker_index = metadata
        .get("speaker_index")
        .and_then(|x| x.as_i64())
        .unwrap_or(0);
    let bands = metadata
        .get("bands")
        .and_then(|b| b.as_array())
        .map(|arr| {
            arr.iter()
                .map(|b| BandEdge {
                    low_hz: b.get("low_hz").and_then(|x| x.as_f64()).unwrap_or(0.0),
                    high_hz: b.get("high_hz").and_then(|x| x.as_f64()),
                })
                .collect()
        })
        .unwrap_or_default();

    Some(GainTable::CartesianBands {
        version,
        speaker_index,
        x_count,
        y_count,
        z_count,
        band_count,
        bands,
        data: f32_le(&raw),
    })
}

/// An artifact's JSON metadata and inflated payload, from its 16-byte header
/// (magic, version, metadata length, payload length). The lengths come from
/// the network: checked, not trusted.
fn artifact_parts(bytes: &[u8]) -> Option<(serde_json::Value, Vec<u8>)> {
    let len_at = |at: usize| -> Option<usize> {
        Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?) as usize)
    };
    let meta_end = 16usize.checked_add(len_at(8)?)?;
    let payload_end = meta_end.checked_add(len_at(12)?)?;
    let metadata = serde_json::from_slice(bytes.get(16..meta_end)?).ok()?;
    let raw = inflate(bytes.get(meta_end..payload_end)?)?;
    Some((metadata, raw))
}

/// The product of a table's dimensions, `None` when it overflows.
fn cells(dims: &[usize]) -> Option<usize> {
    dims.iter().try_fold(1usize, |acc, &d| acc.checked_mul(d))
}

fn decode_evaluation_artifact(bytes: &[u8], version: u32) -> Option<GainTable> {
    if bytes.len() < 16 {
        return None;
    }
    if &bytes[0..4] == b"OBGT" {
        return decode_band_gaintable(bytes, version);
    }
    if &bytes[0..4] != b"OEVL" {
        return None;
    }
    let (metadata, raw) = artifact_parts(bytes)?;

    let domain = metadata.get("domain")?;
    let kind = domain.get("kind")?.as_str()?;
    let dim = |k: &str| domain.get(k).and_then(|x| x.as_u64()).map(|x| x as usize);
    let mut off = 0usize;
    let mut read_f32 = |count: usize| -> Option<Vec<f32>> {
        let end = count.checked_mul(4).and_then(|n| n.checked_add(off))?;
        if end > raw.len() {
            return None;
        }
        let v = f32_le(&raw[off..end]);
        off = end;
        Some(v)
    };

    match kind {
        "cartesian" => {
            let (xc, yc, zc, sc) = (
                dim("x_count")?,
                dim("y_count")?,
                dim("z_count")?,
                dim("speaker_count")?,
            );
            let x_positions = read_f32(xc)?;
            let y_positions = read_f32(yc)?;
            let z_positions = read_f32(zc)?;
            let gains = read_f32(cells(&[xc, yc, zc, sc])?)?;
            Some(GainTable::Cartesian {
                version,
                speaker_count: sc,
                x_positions,
                y_positions,
                z_positions,
                gains,
            })
        }
        "polar" => {
            let (ac, ec, dc, sc) = (
                dim("azimuth_count")?,
                dim("elevation_count")?,
                dim("distance_count")?,
                dim("speaker_count")?,
            );
            let azimuth_positions = read_f32(ac)?;
            let elevation_positions = read_f32(ec)?;
            let distance_positions = read_f32(dc)?;
            let gains = read_f32(cells(&[ac, ec, dc, sc])?)?;
            Some(GainTable::Polar {
                version,
                speaker_count: sc,
                azimuth_positions,
                elevation_positions,
                distance_positions,
                gains,
            })
        }
        _ => None,
    }
}

/// The gain-table transfer arrives on a port open to the network: whatever it
/// says, it is decoded within bounds or refused — never a panic, never an
/// allocation sized by a number it carries.
#[cfg(test)]
mod gaintable_untrusted_tests {
    use super::*;
    use std::io::Write as _;

    fn zlib(raw: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(raw).unwrap();
        e.finish().unwrap()
    }

    /// An artifact: magic, version, metadata length, payload length, then
    /// the metadata JSON and the zlib payload.
    fn artifact(magic: &[u8; 4], metadata: &serde_json::Value, raw: &[u8]) -> Vec<u8> {
        let meta = serde_json::to_vec(metadata).unwrap();
        let payload = zlib(raw);
        let mut out = magic.to_vec();
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&(meta.len() as u32).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&meta);
        out.extend_from_slice(&payload);
        out
    }

    fn floats(values: &[f32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    fn cartesian(x: u64, y: u64, z: u64, speakers: u64) -> serde_json::Value {
        serde_json::json!({ "domain": {
            "kind": "cartesian", "x_count": x, "y_count": y, "z_count": z,
            "speaker_count": speakers
        }})
    }

    #[test]
    fn a_well_formed_cartesian_table_decodes() {
        // 2 x 1 x 1 cells, 2 speakers: 2 + 1 + 1 positions, 4 gains.
        let raw = floats(&[-1.0, 1.0, 0.0, 0.0, 0.1, 0.2, 0.3, 0.4]);
        let table = decode_evaluation_artifact(&artifact(b"OEVL", &cartesian(2, 1, 1, 2), &raw), 9)
            .expect("decodes");
        match table {
            GainTable::Cartesian {
                version,
                speaker_count,
                x_positions,
                gains,
                ..
            } => {
                assert_eq!((version, speaker_count), (9, 2));
                assert_eq!(x_positions, vec![-1.0, 1.0]);
                assert_eq!(gains, vec![0.1, 0.2, 0.3, 0.4]);
            }
            other => panic!("expected a cartesian table, got {other:?}"),
        }
    }

    fn bands(x: u64, y: u64, z: u64, bands: u64) -> serde_json::Value {
        serde_json::json!({
            "x_count": x, "y_count": y, "z_count": z, "band_count": bands,
            "speaker_index": 3
        })
    }

    /// The band-aware table's dimensions are checked against its payload,
    /// like the evaluation table's: its consumer slices by them.
    #[test]
    fn a_band_table_holds_what_its_dimensions_announce() {
        // 2 x 1 x 1 cells, 2 bands: 2 + 1 + 1 positions, 4 gains.
        let raw = floats(&[-1.0, 1.0, 0.0, 0.0, 0.1, 0.2, 0.3, 0.4]);
        match decode_evaluation_artifact(&artifact(b"OBGT", &bands(2, 1, 1, 2), &raw), 4) {
            Some(GainTable::CartesianBands {
                speaker_index,
                band_count,
                data,
                ..
            }) => {
                assert_eq!((speaker_index, band_count), (3, 2));
                assert_eq!(data.len(), 8);
            }
            other => panic!("expected a band table, got {other:?}"),
        }

        let huge = u64::MAX / 2;
        let four = floats(&[0.0; 4]);
        for (metadata, raw) in [
            // One cell, four floats: an absurd band count overflows its
            // product with the cells (the review's probe).
            (bands(1, 1, 1, u64::MAX), &four),
            (bands(1, 1, 1, huge), &four),
            (bands(huge, huge, huge, 1), &four),
            (bands(1 << 40, 1 << 40, 1, 1), &four),
            // Sound arithmetic, a payload too short for it.
            (bands(2, 1, 1, 3), &raw),
            (bands(0, 1, 1, 1), &raw),
            (bands(1, 1, 1, 0), &raw),
        ] {
            assert!(
                decode_evaluation_artifact(&artifact(b"OBGT", &metadata, raw), 1).is_none(),
                "{metadata}"
            );
        }
    }

    #[test]
    fn dimensions_lengths_and_magic_from_the_network_are_checked() {
        let raw = floats(&[0.0; 8]);
        let huge = u64::MAX / 2;
        for metadata in [
            cartesian(huge, huge, huge, huge),
            cartesian(1 << 40, 1 << 40, 1, 1),
            cartesian(1_000_000, 1, 1, 1),
            // Small axes, so the positions read; the gain count overflows.
            cartesian(2, 1, 1, huge),
            cartesian(2, 2, 2, u64::MAX / 4),
            serde_json::json!({ "domain": { "kind": "polar", "azimuth_count": huge,
                "elevation_count": huge, "distance_count": 2, "speaker_count": 2 } }),
            serde_json::json!({ "domain": { "kind": "hexagonal" } }),
            serde_json::json!({}),
        ] {
            assert!(
                decode_evaluation_artifact(&artifact(b"OEVL", &metadata, &raw), 1).is_none(),
                "{metadata}"
            );
        }
        let good = artifact(b"OEVL", &cartesian(2, 1, 1, 2), &raw);
        assert!(
            decode_evaluation_artifact(&good[..good.len() - 3], 1).is_none(),
            "truncated"
        );
        let mut lying = good.clone();
        lying[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(
            decode_evaluation_artifact(&lying, 1).is_none(),
            "metadata length past the end"
        );
        lying[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(
            decode_evaluation_artifact(&lying, 1).is_none(),
            "both lengths at u32::MAX"
        );
        let mut bad_magic = good.clone();
        bad_magic[0..4].copy_from_slice(b"NOPE");
        assert!(decode_evaluation_artifact(&bad_magic, 1).is_none());
        assert!(decode_evaluation_artifact(&[0u8; 3], 1).is_none());
        let mut not_zlib = good;
        let at = not_zlib.len() - 4;
        not_zlib[at..].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        assert!(
            decode_evaluation_artifact(&not_zlib, 1).is_none(),
            "corrupt payload"
        );
    }

    /// A payload that inflates past the limit is refused, however small it
    /// arrives: 2 MiB of zeros compresses to a few kilobytes.
    #[test]
    fn a_decompression_bomb_is_refused() {
        let bomb = zlib(&vec![0u8; 2 << 20]);
        assert!(bomb.len() < 16 << 10, "the bomb is small: {}", bomb.len());
        assert!(inflate_at_most(&bomb, 1 << 20).is_none());
        assert_eq!(
            inflate_at_most(&bomb, 2 << 20).map(|r| r.len()),
            Some(2 << 20)
        );
        assert!(GAINTABLE_MAX_BYTES <= 256 << 20, "the decoder's limit");
    }

    /// The transfers in flight are process-global: these tests take turns.
    static TRANSFERS: Mutex<()> = Mutex::new(());

    fn meta(version: u32, chunk_count: u64) -> String {
        serde_json::json!({ "version": version, "chunk_count": chunk_count }).to_string()
    }

    fn chunk(version: u32, index: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = version.to_le_bytes().to_vec();
        out.extend_from_slice(&index.to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn a_transfer_announcing_billions_of_chunks_is_refused() {
        let _turn = TRANSFERS.lock().unwrap_or_else(|e| e.into_inner());
        let version = 0x5eed_0001;
        gaintable_on_meta(&meta(version, 4_000_000_000));
        assert!(gaintable_on_chunk(&chunk(version, 0, &[1, 2, 3])).is_none());
        // Nothing was registered: no NACK lists billions of indices.
        let later = Instant::now() + Duration::from_secs(5);
        assert!(
            gaintable_check_nack(later)
                .iter()
                .all(|(v, _)| *v != version)
        );
    }

    #[test]
    fn a_chunk_the_meta_did_not_announce_is_ignored() {
        let _turn = TRANSFERS.lock().unwrap_or_else(|e| e.into_inner());
        let version = 0x5eed_0002;
        let whole = artifact(b"OEVL", &cartesian(2, 1, 1, 2), &floats(&[0.5; 8]));
        let (first, second) = whole.split_at(whole.len() / 2);
        gaintable_on_meta(&meta(version, 2));
        assert!(gaintable_on_chunk(&chunk(version, 0, first)).is_none());
        // Out of range: neither stored nor counted towards completion.
        assert!(gaintable_on_chunk(&chunk(version, 7, b"junk")).is_none());
        assert!(gaintable_on_chunk(&chunk(version, u32::MAX, b"junk")).is_none());
        let table = gaintable_on_chunk(&chunk(version, 1, second)).expect("completes");
        assert_eq!(table.version(), version);
    }
}

#[cfg(test)]
mod domain_state_tests {
    use super::*;

    /// The live layout the renderer publishes is in the ADM frame, same as a
    /// layout file. (Ported from the Tauri host, whose copy of this path is
    /// going away with it.)
    #[test]
    fn derives_live_speaker_angles_in_the_adm_frame() {
        let speaker = normalized_layout_domain_speaker(LayoutDomainSpeakerState {
            name: Some(serde_json::json!("FR")),
            x: Some(1.0),
            y: Some(1.0),
            z: Some(0.0),
            ..LayoutDomainSpeakerState::default()
        });
        assert!(
            (speaker.azimuth_deg - 45.0).abs() < 1e-6,
            "{}",
            speaker.azimuth_deg
        );
        assert!(
            speaker.elevation_deg.abs() < 1e-6,
            "{}",
            speaker.elevation_deg
        );
    }

    /// Polar to cartesian on the same path: hard right is +X.
    #[test]
    fn derives_live_speaker_cartesian_in_the_adm_frame() {
        let speaker = normalized_layout_domain_speaker(LayoutDomainSpeakerState {
            name: Some(serde_json::json!("R")),
            azimuth: Some(90.0),
            elevation: Some(0.0),
            distance: Some(1.0),
            ..LayoutDomainSpeakerState::default()
        });
        assert!((speaker.x - 1.0).abs() < 1e-6, "x {}", speaker.x);
        assert!(speaker.y.abs() < 1e-6 && speaker.z.abs() < 1e-6);
    }

    /// A speaker's correction filter arrives with the live layout, and how the
    /// renderer loaded it with the speakers' state; a speaker without a
    /// filter carries no status, and a status the Studio does not know reads
    /// as pending.
    #[test]
    fn correction_filters_reach_the_live_layout_and_their_status() {
        use crate::model::app_state::SpeakerCorrection;
        let mut state = AppState::default();
        assert!(apply_layout_domain_state(
            &mut state,
            r#"{"speakers":[{"name":"L","azimuth":-30},{"name":"R","azimuth":30,"correction_filter":"/f/R.wav"}]}"#,
        ));
        let live = state
            .layouts
            .iter()
            .find(|l| l.key == "omniphony-live")
            .unwrap();
        assert_eq!(live.speakers[0].correction_filter, None);
        assert_eq!(
            live.speakers[1].correction_filter.as_deref(),
            Some("/f/R.wav")
        );

        assert!(apply_speakers_domain_state(
            &mut state,
            r#"{"speakers":[{"id":0,"gain":1,"correction":null},
                {"id":1,"gain":1,"correction":{"file":"/f/R.wav","state":"loaded","taps":8192,"sourceRate":44100}}]}"#,
        ));
        assert_eq!(state.speaker_corrections.get("0"), None);
        assert_eq!(
            state.speaker_corrections.get("1"),
            Some(&SpeakerCorrection::Loaded {
                taps: 8192,
                source_rate: 44100
            })
        );
        assert!(apply_speakers_domain_state(
            &mut state,
            r#"{"speakers":[{"id":1,"correction":{"file":"/f/R.wav","state":"error","error":"gone"}},
                {"id":2,"correction":{"file":"x","state":"later"}}]}"#,
        ));
        assert_eq!(
            state.speaker_corrections.get("1"),
            Some(&SpeakerCorrection::Failed {
                error: "gone".into()
            })
        );
        assert_eq!(
            state.speaker_corrections.get("2"),
            Some(&SpeakerCorrection::Pending)
        );
        assert!(state.speaker_live_corrections.is_empty());
        assert!(!state.correction_bypassed);

        // A measured filter a measurement client set (not saved yet), while
        // a session holds every filter off.
        assert!(apply_speakers_domain_state(
            &mut state,
            r#"{"speakers":[{"id":1,"correction":{"origin":"live","state":"loaded","taps":8192,
                "sourceRate":48000,"sourceTaps":8192,"hash":"0123456789abcdef"}}],
                "correctionBypassed":true}"#,
        ));
        assert!(state.speaker_live_corrections.contains("1"));
        assert!(state.correction_bypassed);
        assert_eq!(
            state.speaker_corrections.get("1"),
            Some(&SpeakerCorrection::Loaded {
                taps: 8192,
                source_rate: 48000
            })
        );
        assert!(apply_speakers_domain_state(
            &mut state,
            r#"{"speakers":[{"id":1,"correction":{"origin":"file","file":"/f/R.wav","state":"pending"}}]}"#,
        ));
        assert!(state.speaker_live_corrections.is_empty());
        assert!(!state.correction_bypassed);
    }

    /// The domain states arrive from the network as JSON: anything that is not
    /// the shape a domain expects is refused (`false`) or applied field by
    /// field, never a panic.
    #[test]
    fn malformed_domain_states_never_panic() {
        let appliers: [(&str, fn(&mut AppState, &str) -> bool); 8] = [
            ("layout", apply_layout_domain_state),
            ("speakers", apply_speakers_domain_state),
            ("audio", apply_audio_domain_state),
            ("input", apply_input_domain_state),
            ("renderer", apply_renderer_domain_state),
            ("loudness", apply_loudness_domain_state),
            ("profiles", apply_profiles_domain_state),
            ("monitoring", apply_monitoring_domain_state),
        ];
        let inputs = [
            "",
            "not json",
            "null",
            "42",
            "[]",
            "{}",
            r#"{"speakers": "x"}"#,
            r#"{"speakers": [{"id": -1, "gain": 1e308, "delay_ms": -5}]}"#,
            r#"{"speakers": [{"id": 4294967295, "delay_ms": 10}]}"#,
            r#"{"speakers": [{"x": 1e308, "y": -1e308, "z": 0, "distance": -3}]}"#,
            r#"{"speakers": [{"azimuth": 1e308, "elevation": -1e308}], "radius_m": -1}"#,
            r#"{"outputDevices": 7, "latencyTargetMs": "soon"}"#,
            r#"{"active": {"nested": [1, 2, {"deep": null}]}}"#,
        ];
        for (domain, apply) in appliers {
            for input in inputs {
                let mut state = AppState::default();
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    apply(&mut state, input)
                }));
                assert!(outcome.is_ok(), "{domain} panicked on {input:?}");
            }
        }
    }
}

#[cfg(test)]
mod audio_domain_tests {
    use super::*;

    /// A field stated as null is stated: the value held, which can be the
    /// profile of before's, does not stay in its place (the next edit sent
    /// it back to the renderer). A field left out is not stated.
    #[test]
    fn a_null_clears_what_a_field_left_out_keeps() {
        let mut state = AppState::default();
        let of_a = r#"{"outputDevice": "dac", "outputDeviceEffective": "dac",
            "outputHost": "ALSA", "outputBackend": "pipewire", "outputFile": "/a.fifo",
            "outputFileFormat": "w64", "sampleRate": 44100, "error": "busy",
            "sampleFormat": "f32", "latencyTargetMs": 40}"#;
        assert!(apply_audio_domain_state(&mut state, of_a));
        assert!(apply_audio_domain_state(
            &mut state,
            r#"{"outputHost": "ALSA"}"#
        ));
        assert_eq!(state.latency.latency_requested_ms, Some(40));
        let audio = &state.audio;
        assert_eq!(audio.audio_sample_rate, Some(44100));
        assert_eq!(audio.audio_output_device.as_deref(), Some("dac"));
        assert_eq!(audio.audio_output_file.as_deref(), Some("/a.fifo"));
        let of_b = r#"{"outputDevice": null, "outputDeviceEffective": null,
            "outputHost": null, "outputBackend": null, "outputFile": null,
            "outputFileFormat": null, "sampleRate": null, "error": null,
            "sampleFormat": null, "latencyTargetMs": null}"#;
        assert!(apply_audio_domain_state(&mut state, of_b));
        let audio = &state.audio;
        assert_eq!(audio.audio_sample_rate, None);
        assert_eq!(audio.audio_output_device, None);
        assert_eq!(audio.audio_output_device_effective, None);
        assert_eq!(audio.audio_output_host, None);
        assert_eq!(audio.audio_output_backend, None);
        assert_eq!(audio.audio_output_file, None);
        assert_eq!(audio.audio_output_file_format, None);
        assert_eq!(audio.audio_error, None);
        assert_eq!(audio.audio_sample_format, None);
        // What was asked for goes; the target in effect is the engine's own
        // word (its scalar), which a null here does not take away.
        assert_eq!(state.latency.latency_requested_ms, None);
        assert_eq!(state.latency.latency_target_ms, Some(40));
    }

    /// The output host the engine names reaches the model, and an empty
    /// string (no stream open, or a backend without a host) clears it.
    #[test]
    fn the_output_host_is_kept_and_cleared() {
        let mut state = AppState::default();
        assert!(apply_audio_domain_state(
            &mut state,
            r#"{"outputHost": "WASAPI (fallback: no ASIO driver)"}"#
        ));
        assert_eq!(
            state.audio.audio_output_host.as_deref(),
            Some("WASAPI (fallback: no ASIO driver)")
        );
        assert!(apply_audio_domain_state(
            &mut state,
            r#"{"outputHost": ""}"#
        ));
        assert_eq!(state.audio.audio_output_host, None);
        // An engine that predates the field leaves the model alone.
        state.set_audio_output_host("ASIO");
        assert!(apply_audio_domain_state(
            &mut state,
            r#"{"sampleRate": 48000}"#
        ));
        assert_eq!(state.audio.audio_output_host.as_deref(), Some("ASIO"));
    }

    /// A device or a rate the renderer says is none (its default device,
    /// the device's own rate) replaces the one held, which may be another
    /// profile's: the next audio document is built from both. A document
    /// that does not mention them leaves them.
    #[test]
    fn a_null_device_or_rate_clears_the_one_held() {
        let mut state = AppState::default();
        assert!(apply_audio_domain_state(
            &mut state,
            r#"{"outputDevice": "hw:A", "sampleRate": 44100}"#
        ));
        assert!(apply_audio_domain_state(
            &mut state,
            r#"{"outputHost": "ALSA"}"#
        ));
        assert_eq!(state.audio.audio_output_device.as_deref(), Some("hw:A"));
        assert_eq!(state.audio.audio_sample_rate, Some(44100));
        assert!(apply_audio_domain_state(
            &mut state,
            r#"{"outputDevice": null, "sampleRate": 96000}"#
        ));
        assert_eq!(state.audio.audio_output_device, None);
        assert_eq!(state.audio.audio_sample_rate, Some(96000));
        assert!(apply_audio_domain_state(
            &mut state,
            r#"{"outputDevice": "hw:B", "sampleRate": null}"#
        ));
        assert_eq!(state.audio.audio_output_device.as_deref(), Some("hw:B"));
        assert_eq!(state.audio.audio_sample_rate, None);
    }

    /// The same for every other value of the audio state that can be
    /// none: the latency target the next document carries, the file
    /// output's backend, path and format, the device in effect, the host,
    /// the sample format and the error.
    #[test]
    fn every_nullable_audio_field_is_cleared_by_null_and_kept_when_left_out() {
        let mut state = AppState::default();
        let full = r#"{"outputDeviceEffective": "hw:A", "outputHost": "ALSA",
            "outputBackend": "file", "outputFile": "/a/out.wav",
            "outputFileFormat": "wav", "sampleFormat": "f32", "error": "busy",
            "latencyTargetMs": 870}"#;
        let filled = |state: &AppState| {
            (
                state.audio.audio_output_device_effective.is_some(),
                state.audio.audio_output_host.is_some(),
                state.audio.audio_output_backend.is_some(),
                state.audio.audio_output_file.is_some(),
                state.audio.audio_output_file_format.is_some(),
                state.audio.audio_sample_format.is_some(),
                state.audio.audio_error.is_some(),
                state.latency.latency_requested_ms.is_some(),
            )
        };
        assert!(apply_audio_domain_state(&mut state, full));
        assert_eq!(
            filled(&state),
            (true, true, true, true, true, true, true, true)
        );
        // Left out: kept.
        assert!(apply_audio_domain_state(
            &mut state,
            r#"{"sampleRate": 48000}"#
        ));
        assert_eq!(
            filled(&state),
            (true, true, true, true, true, true, true, true)
        );
        // Said null: cleared, each of them.
        assert!(apply_audio_domain_state(
            &mut state,
            r#"{"outputDeviceEffective": null, "outputHost": null,
                "outputBackend": null, "outputFile": null,
                "outputFileFormat": null, "sampleFormat": null,
                "error": null, "latencyTargetMs": null}"#
        ));
        assert_eq!(
            filled(&state),
            (false, false, false, false, false, false, false, false)
        );
        // The target in effect is the engine's to say.
        assert_eq!(state.latency.latency_target_ms, Some(870));
    }

    /// The latency the renderer holds in place of the target follows every
    /// audio document: there when the stream needs more, gone when the
    /// document says null or (an engine that never raises it) nothing.
    #[test]
    fn the_held_latency_follows_every_document() {
        let mut state = AppState::default();
        assert!(apply_audio_domain_state(
            &mut state,
            r#"{"latencyTargetMs": 50, "latencyTargetHeldMs": 98.6}"#
        ));
        assert_eq!(state.latency.latency_requested_ms, Some(50));
        assert_eq!(state.latency.latency_held_ms, Some(99));
        assert!(apply_audio_domain_state(
            &mut state,
            r#"{"latencyTargetMs": 120, "latencyTargetHeldMs": null}"#
        ));
        assert_eq!(state.latency.latency_held_ms, None);
        state.latency.latency_held_ms = Some(99);
        assert!(apply_audio_domain_state(
            &mut state,
            r#"{"latencyTargetMs": 120}"#
        ));
        assert_eq!(state.latency.latency_held_ms, None);
    }
}

#[cfg(test)]
mod brir_layout_tests {
    use super::*;

    /// A renderer state carrying a BRIR set's loudspeakers puts them in the
    /// model, read-only; one without (or with `null`) takes them away, and the
    /// editable layout is what the speakers are again.
    #[test]
    fn a_brir_layout_in_the_renderer_state_replaces_the_speakers_read_only() {
        let mut state = AppState::default();
        assert!(!state.speakers_read_only());
        let with_layout = r#"{"binaural": {"brir": {"layout": {"radius_m": 1.0, "speakers": [
            {"name": "C", "coord_mode": "cartesian", "x": 0.0, "y": 1.0, "z": 0.0,
             "azimuth": 0.0, "elevation": 0.0, "distance": 1.0, "spatialize": true},
            {"name": "FL", "coord_mode": "cartesian", "x": -0.57735, "y": 1.0, "z": 0.0,
             "azimuth": -30.0, "elevation": 0.0, "distance": 1.1547, "spatialize": true},
            {"name": "LFE", "coord_mode": "polar", "x": 0.0, "y": 0.866, "z": -0.5,
             "azimuth": 0.0, "elevation": -30.0, "distance": 1.0, "spatialize": false}
        ]}}}}"#;
        assert!(apply_renderer_domain_state(&mut state, with_layout));
        let speakers = state
            .brir_speakers
            .as_ref()
            .expect("the set's loudspeakers");
        let names: Vec<&str> = speakers.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(names, ["C", "FL", "LFE"]);
        assert_eq!(speakers[2].spatialize, 0);
        assert!(state.speakers_read_only());

        assert!(apply_renderer_domain_state(
            &mut state,
            r#"{"binaural": {"brir": {"layout": null}}}"#
        ));
        assert!(state.brir_speakers.is_none());
        assert!(!state.speakers_read_only());
    }
}

#[cfg(test)]
mod evaluation_grid_tests {
    use super::*;

    /// Where the grid comes from and the bridge's grid are read together;
    /// a renderer that predates them leaves them unknown.
    #[test]
    fn the_evaluation_grid_and_the_bridges_grid_are_read_from_the_renderer_state() {
        let mut state = AppState::default();
        assert!(apply_renderer_domain_state(
            &mut state,
            r#"{"renderEvaluationMode": "precomputed_cartesian"}"#
        ));
        assert_eq!(state.evaluation_grid, None);

        assert!(apply_renderer_domain_state(
            &mut state,
            r#"{"evaluationGrid": "bridge", "evaluationGridBridge": {"mode": "precomputed_cartesian",
                "xSize": 62, "ySize": 62, "zSize": 15, "zNegSize": 0, "allowNegativeZ": false,
                "bridgeIndex": 1}}"#
        ));
        assert_eq!(state.evaluation_grid.as_deref(), Some("bridge"));
        let grid = state
            .evaluation_grid_bridge
            .clone()
            .expect("the bridge's grid");
        assert_eq!(
            (grid.x_size, grid.z_size, grid.bridge_index),
            (62, 15, Some(1))
        );

        assert!(apply_renderer_domain_state(
            &mut state,
            r#"{"evaluationGrid": "custom", "evaluationGridBridge": null}"#
        ));
        assert_eq!(state.evaluation_grid.as_deref(), Some("custom"));
        assert!(state.evaluation_grid_bridge.is_none());
    }
}
