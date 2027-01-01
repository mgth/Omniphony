#![allow(dead_code)]
//! Domain-state appliers, copied from the Tauri host
//! (`src-tauri/src/osc_listener.rs`). These are pure functions over `AppState`;
//! keep them in sync with the host.

use crate::model::app_state::*;
use crate::model::layouts::{Layout, Speaker};
use omniphony_geometry::f64 as geometry;

// ── domain-state payloads (`/omniphony/state/*` JSON documents) ──────────────
/// A field that is there, `null` included: `Some(None)` is a value the renderer
/// states as unset, `None` a field it left out, which says nothing.
fn stated<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    <Option<T> as serde::Deserialize>::deserialize(deserializer).map(Some)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AudioDomainState {
    output_devices: Option<Vec<OutputDeviceOption>>,
    #[serde(default, deserialize_with = "stated")]
    output_device: Option<Option<String>>,
    #[serde(default, deserialize_with = "stated")]
    output_device_effective: Option<Option<String>>,
    #[serde(default, deserialize_with = "stated")]
    output_host: Option<Option<String>>,
    #[serde(default, deserialize_with = "stated")]
    output_backend: Option<Option<String>>,
    #[serde(default, deserialize_with = "stated")]
    output_file: Option<Option<String>>,
    #[serde(default, deserialize_with = "stated")]
    output_file_format: Option<Option<String>>,
    #[serde(default, deserialize_with = "stated")]
    sample_rate: Option<Option<u32>>,
    #[serde(default, deserialize_with = "stated")]
    sample_format: Option<Option<String>>,
    #[serde(default, deserialize_with = "stated")]
    error: Option<Option<String>>,
    #[serde(default, deserialize_with = "stated")]
    latency_target_ms: Option<Option<u32>>,
    /// The latency held in place of the target when the stream needs more;
    /// absent or null while the target holds.
    latency_target_held_ms: Option<f64>,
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
    object_curves: Option<crate::model::app_state::ObjectCurves>,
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
    hash: String,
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
        return false;
    }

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
                    s.speaker_live_corrections.insert(
                        key.clone(),
                        crate::model::app_state::MeasuredFilterId {
                            hash: correction.hash.clone(),
                            source_rate: correction.source_rate,
                        },
                    );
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
    // A value stated as null is unset: the one held here does not outlive
    // another client's clear.
    if let Some(output_device) = parsed.output_device {
        s.set_audio_requested_output_device(&output_device.unwrap_or_default());
    }
    if let Some(output_device_effective) = parsed.output_device_effective {
        s.set_audio_effective_output_device(&output_device_effective.unwrap_or_default());
    }
    if let Some(output_host) = parsed.output_host {
        s.set_audio_output_host(&output_host.unwrap_or_default());
    }
    if let Some(output_backend) = parsed.output_backend {
        s.set_audio_output_backend(output_backend);
    }
    // An empty path here is the named pipe switched on with no path typed
    // yet, which the renderer was not told: its "none" does not end it.
    let path_awaited = s.audio.audio_output_file.as_deref() == Some("");
    if let Some(output_file) = parsed.output_file {
        if output_file.is_some() || !path_awaited {
            s.set_audio_output_file(output_file);
        }
    }
    if let Some(output_file_format) = parsed.output_file_format {
        s.set_audio_output_file_format(output_file_format);
    }
    if let Some(sample_rate) = parsed.sample_rate {
        s.set_audio_sample_rate_value(sample_rate.unwrap_or(0));
    }
    if let Some(sample_format) = parsed.sample_format {
        s.audio.audio_sample_format = sample_format;
    }
    if let Some(error) = parsed.error {
        s.set_audio_error(&error.unwrap_or_default());
    }
    if let Some(latency_target_ms) = parsed.latency_target_ms {
        // Unset, the one in effect is the renderer's default, which its
        // `/state/latency_target` tells while it publishes meters.
        let requested = latency_target_ms.map(i64::from);
        s.latency.latency_requested_ms = requested;
        s.latency.latency_target_ms = requested;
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
    if let Some(object_curves) = parsed.object_curves {
        s.object_curves = Some(object_curves);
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

/// Copied from the host's `commands/input.rs`.
pub fn normalize_input_mode(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "bridge" | "pipe_bridge" => Some("pipe_bridge"),
        "live" | "pipewire" | "pipewire_bridge" => Some("pipewire"),
        _ => None,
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

    /// What becomes of `object_curves` arrives with the input state, which is
    /// also sent in parts: one without it changes nothing, and a state the
    /// Studio does not know does not lose the rest of the message.
    #[test]
    fn what_becomes_of_the_object_curves_is_read() {
        use crate::model::app_state::ObjectCurves;
        let mut state = AppState::default();
        assert_eq!(state.object_curves, None);
        for (sent, read) in [
            ("off", ObjectCurves::Off),
            ("unsupported", ObjectCurves::Unsupported),
            ("live_input", ObjectCurves::LiveInput),
            ("idle", ObjectCurves::Idle),
            ("active", ObjectCurves::Active),
            ("of_a_later_renderer", ObjectCurves::Unknown),
        ] {
            let message = serde_json::json!({ "objectCurves": sent, "drcMode": sent });
            assert!(apply_input_domain_state(&mut state, &message.to_string()));
            assert_eq!(state.object_curves, Some(read), "{sent}");
            assert_eq!(state.drc_mode.as_deref(), Some(sent));
            apply_input_domain_state(&mut state, r#"{"drcWeight":0.5}"#);
            assert_eq!(state.object_curves, Some(read), "{sent}, then nothing");
        }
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
        assert_eq!(
            state
                .speaker_live_corrections
                .get("1")
                .map(|shown| (shown.hash.as_str(), shown.source_rate)),
            Some(("0123456789abcdef", 48_000))
        );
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

    /// A null clears the value held here, which another client's edit may
    /// have unset; a field left out keeps it.
    #[test]
    fn a_stated_null_clears_and_an_absent_field_keeps() {
        let mut state = AppState::default();
        assert!(apply_audio_domain_state(
            &mut state,
            r#"{"outputDevice": "dac", "outputDeviceEffective": "dac", "outputHost": "ASIO",
                "outputBackend": "file", "outputFile": "out.caf", "outputFileFormat": "caf",
                "sampleRate": 96000, "sampleFormat": "f32", "error": "busy",
                "latencyTargetMs": 80}"#
        ));
        let held = |state: &AppState| {
            let a = &state.audio;
            [
                a.audio_output_device.clone(),
                a.audio_output_device_effective.clone(),
                a.audio_output_host.clone(),
                a.audio_output_backend.clone(),
                a.audio_output_file.clone(),
                a.audio_output_file_format.clone(),
                a.audio_sample_rate.map(|rate| rate.to_string()),
                a.audio_sample_format.clone(),
                a.audio_error.clone(),
                state.latency.latency_requested_ms.map(|ms| ms.to_string()),
            ]
        };
        let fields = [
            "outputDevice",
            "outputDeviceEffective",
            "outputHost",
            "outputBackend",
            "outputFile",
            "outputFileFormat",
            "sampleRate",
            "sampleFormat",
            "error",
            "latencyTargetMs",
        ];
        let mut expected = held(&state);
        assert!(expected.iter().all(Option::is_some), "{expected:?}");
        assert!(apply_audio_domain_state(&mut state, "{}"));
        assert_eq!(held(&state), expected);
        // Each on its own, the others left out.
        for (field, value) in fields.iter().zip(0..) {
            expected[value] = None;
            let patch = format!(r#"{{"{field}": null}}"#);
            assert!(apply_audio_domain_state(&mut state, &patch));
            assert_eq!(held(&state), expected, "{field}");
        }
        // Nor does the old target stay on show as the one in effect.
        assert_eq!(state.latency.latency_target_ms, None);
    }

    /// The named pipe switched on with no path typed yet is not ended by a
    /// renderer that says, as it does in every document, that it has no file.
    #[test]
    fn a_path_being_awaited_outlives_a_renderer_with_no_file() {
        let mut state = AppState::default();
        state.audio.audio_output_file = Some(String::new());
        let none = r#"{"outputFile": null, "sampleRate": 48000}"#;
        assert!(apply_audio_domain_state(&mut state, none));
        assert_eq!(state.audio.audio_output_file.as_deref(), Some(""));
        assert!(apply_audio_domain_state(
            &mut state,
            r#"{"outputFile": "/a.fifo"}"#
        ));
        assert_eq!(state.audio.audio_output_file.as_deref(), Some("/a.fifo"));
        assert!(apply_audio_domain_state(&mut state, none));
        assert_eq!(state.audio.audio_output_file, None);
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
