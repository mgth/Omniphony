use std::sync::Arc;

use renderer::live_params::{LiveParams, RenderTopology, RendererControl};
use rosc::{OscMessage, OscPacket, OscType};
use serde::Serialize;
use serde_json::json;
// audio output/input + their OSC dispatch are owned by the host_audio crate
// (registered via runtime_control::HostControlHandler); this audio-free core
// no longer references audio_output/audio_input so liborender cross-compiles
// without cpal/pipewire/asio.

#[derive(Debug, Clone, Serialize)]
pub struct HybridOptionsSnapshot {
    pub external_backend: String,
    pub internal_backend: String,
    pub curve: Vec<[f32; 2]>,
    pub curve_smoothing: f32,
    pub metric: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RenderBackendStateSnapshot {
    pub selection: String,
    pub effective: String,
    pub effective_label: String,
    /// Every selectable backend (built-in + host-registered) with its param
    /// schema, for the UI list and control generation.
    pub available_backends: Vec<renderer::plugin::PluginListing>,
    /// Host-set param values for *every* backend, keyed by backend id then param
    /// key. The UI reads each backend's values from here, including an inner
    /// backend (e.g. the hybrid barycenter tab) that is not the active selection.
    pub backend_param_values_by_id: std::collections::HashMap<
        String,
        std::collections::HashMap<String, renderer::backend_params::ParamValue>,
    >,
    pub capabilities: renderer::render_backend::BackendCapabilities,
    pub allowed_evaluation_modes: Vec<String>,
    pub frozen_room_ratio: bool,
    pub frozen_speakers: bool,
    /// Deprecated, always `false`: the restore action it advertised was
    /// removed (contract revision 11). Still serialised because Studios
    /// built against an earlier revision require the field and drop the
    /// whole renderer snapshot when it is missing.
    pub restore_backend_available: bool,
    pub hybrid: HybridOptionsSnapshot,
}

fn allowed_evaluation_modes(
    backend: &renderer::render_backend::PreparedRenderEngine,
    capabilities: renderer::render_backend::BackendCapabilities,
) -> Vec<String> {
    let _ = backend;
    let mut modes = vec!["auto".to_string()];
    if capabilities.supports_realtime {
        modes.push("realtime".to_string());
    }
    if capabilities.supports_precomputed_polar {
        modes.push("precomputed_polar".to_string());
    }
    if capabilities.supports_precomputed_cartesian {
        modes.push("precomputed_cartesian".to_string());
    }
    modes
}

pub fn build_render_backend_state_snapshot(
    live: &LiveParams,
    active_topology: &RenderTopology,
    available_backends: Vec<renderer::plugin::PluginListing>,
    backend_param_values_by_id: std::collections::HashMap<
        String,
        std::collections::HashMap<String, renderer::backend_params::ParamValue>,
    >,
) -> RenderBackendStateSnapshot {
    let backend = &active_topology.backend;
    let capabilities = backend.capabilities();

    RenderBackendStateSnapshot {
        selection: live.backend_id().to_string(),
        effective: backend.backend_id().to_string(),
        effective_label: backend.backend_label().to_string(),
        available_backends,
        backend_param_values_by_id,
        capabilities,
        allowed_evaluation_modes: allowed_evaluation_modes(backend, capabilities),
        frozen_room_ratio: false,
        frozen_speakers: false,
        restore_backend_available: false,
        hybrid: HybridOptionsSnapshot {
            external_backend: live.hybrid.external_backend_id.clone(),
            internal_backend: live.hybrid.internal_backend_id.clone(),
            curve: live.hybrid.curve.clone(),
            curve_smoothing: live.hybrid.curve_smoothing,
            metric: live.hybrid.metric.to_string(),
        },
    }
}

pub fn build_render_backend_state_json(
    live: &LiveParams,
    active_topology: &RenderTopology,
    available_backends: Vec<renderer::plugin::PluginListing>,
    backend_param_values_by_id: std::collections::HashMap<
        String,
        std::collections::HashMap<String, renderer::backend_params::ParamValue>,
    >,
) -> String {
    serde_json::to_string(&build_render_backend_state_snapshot(
        live,
        active_topology,
        available_backends,
        backend_param_values_by_id,
    ))
    .unwrap_or_else(|_| "{}".to_string())
}

pub fn build_renderer_state_json(
    live: &LiveParams,
    active_topology: &RenderTopology,
    room_scale_m: f32,
    available_backends: Vec<renderer::plugin::PluginListing>,
    // Every plugin's stored parameter values (backends, object generators,
    // the phantom stage).
    plugin_params: renderer::plugin::PluginParams,
    // Speaker names that can't be routed by position in by_name mode (computed by
    // the engine, which owns the name→label classifier). Shown as a warning.
    unroutable_speaker_names: &[String],
    fixed_channel_catalog_json: &str,
    fixed_channel_processing_json: &str,
    crossover_info: Option<renderer::live_params::CrossoverInfo>,
    hrir_status: &renderer::binaural::HrirStatus,
    brir_status: &renderer::binaural::BrirStatus,
    // Why the resident BRIR set's loudspeakers are not the layout a
    // headphone render pans onto (`RendererControl::brir_layout`). Read
    // by the caller before it takes the live params' lock.
    brir_layout_error: Option<String>,
    // The head-tracker helper's last status and the helper it is about
    // (`RendererControl::head_tracker_status`).
    head_tracker: &renderer::binaural::HeadTrackerReport,
) -> String {
    // The helper's status only while the live params call for that very
    // helper (its source and port, the binaural output): switched to the
    // OSC source, to another helper or to the speakers, the old helper is
    // `off` from the option change on, though the supervisor thread stops
    // it a moment later, and the new one has said nothing yet.
    let helper_off = renderer::binaural::HeadTrackerStatus::default();
    let head_tracker = head_tracker
        .shown_for(
            &live.binaural.tracking,
            live.binaural.output_mode == renderer::live_params::OutputMode::Binaural,
        )
        .unwrap_or(&helper_off);
    let effective_backend = active_topology.backend.backend_id();
    let effective_evaluation_mode = active_topology.backend.evaluation_mode().as_str();
    // The spread addresses write the "vbap" param bag, not the live fields, so
    // resolve the block the way the backend build does (bag value, live
    // fallback) — the live fields alone go stale after the first edit.
    use renderer::plugin::{PHANTOM_EXTRACT_ID, PluginKind};
    let spread = renderer::backend_registry::resolve_vbap_spread_params(
        live,
        plugin_params.bag(PluginKind::Backend).get("vbap"),
    );
    let render_backend_state_json = build_render_backend_state_json(
        live,
        active_topology,
        available_backends,
        plugin_params.bag(PluginKind::Backend).clone(),
    );
    let fixed_channel_catalog =
        serde_json::from_str::<serde_json::Value>(fixed_channel_catalog_json)
            .unwrap_or_else(|_| serde_json::Value::Array(Vec::new()));
    let fixed_channel_processing =
        serde_json::from_str::<serde_json::Value>(fixed_channel_processing_json)
            .unwrap_or_else(|_| serde_json::json!({ "stream": "idle" }));
    json!({
        "renderBackend": live.backend_id(),
        "renderBackendEffective": effective_backend,
        "renderEvaluationMode": live.requested_evaluation_mode().as_str(),
        "renderEvaluationModeEffective": effective_evaluation_mode,
        // Where the grid comes from (`bridge` or `custom`), and the grid the
        // active bridge hints (null until known): Studio shows it read-only
        // while the grid follows the bridge.
        "evaluationGrid": live.evaluation.source.as_str(),
        "evaluationGridBridge": live.evaluation.bridge_hint.map(|grid| {
            let mut json = grid.to_json();
            // Its place among the loaded bridges of `render/bridges`.
            json["bridgeIndex"] = live.evaluation.bridge_index.into();
            json
        }),
        "objectSizeIntervals": live.evaluation.object_size_intervals,
        "masterGain": live.master_gain,
        "autoGain": live.options.auto_gain,
        "autoGainCeilingDb": live.options.auto_gain_ceiling_db,
        "rampMode": live.options.ramp_mode.as_str(),
        "channelRenderMode": live.channel_render_mode.as_str(),
        "syntheticObjectsEnabled": live.options.synthetic_objects_enabled,
        // Active fixed-bed→height object generator id; empty = off.
        "objectGeneratorId": live.options.object_generator_id.as_str(),
        // Stored param values of every generator (`{ id: { key: value } }`),
        // as `renderBackendState.backendParamValuesById` carries the
        // backends'. The listings are published separately by the engine on
        // `/omniphony/state/object_generators`.
        "objectGeneratorParamValuesById":
            serde_json::to_value(plugin_params.bag(PluginKind::ObjectGenerator))
                .unwrap_or(serde_json::Value::Null),
        // Whether the active output layout has a top speaker. Generators are a
        // strict no-op without one; Studio still leaves them editable for
        // offline configuration and reports the applicability reason.
        "objectGeneratorLayoutHasHeight": active_topology
            .speaker_layout
            .speakers
            .iter()
            .any(|s| s.spatialize && s.z > 1.0e-3),
        // Canonical three-position mode plus the old derived boolean spelling
        // for clients that have not migrated yet.
        "phantomExtractMode": live.options.phantom_extract_mode.as_str(),
        "phantomEnabled": live.options.synthetic_objects_enabled
            && live.options.phantom_extract_mode != renderer::live_params::PhantomExtractMode::Off,
        // Stored param values of the phantom stage (`{ key: value }`); its
        // listing is published on `/omniphony/state/phantom`.
        "phantomParamValues": serde_json::to_value(
            plugin_params
                .plugin(PluginKind::PhantomExtract, PHANTOM_EXTRACT_ID)
                .cloned()
                .unwrap_or_default(),
        )
        .unwrap_or(serde_json::Value::Null),
        "surroundPlacement": live.options.surround_placement.as_str(),
        "outputChannelMapping": live.options.output_channel_mapping.as_str(),
        "outputChannelMappingUnroutable": unroutable_speaker_names,
        "fixedChannelCatalog": fixed_channel_catalog,
        "fixedChannelProcessing": fixed_channel_processing,
        // Facts about the crossover bank the speaker stage actually built
        // (engine, bands, cutoffs, FIR taps, latency). Studio annotates the
        // crossover control with them. Null until the first render built one.
        "crossover": crossover_info.map(|info| json!({
            "engine": info.engine.as_str(),
            "bands": info.bands,
            "cutoffsHz": info.cutoffs_hz,
            "taps": info.taps,
            "latencyMs": info.latency_samples as f64 * 1000.0
                / info.sample_rate.max(1) as f64,
        })),
        // Declared live options, emitted generically from the registry under
        // their canonical (snake_case) keys. The flat camelCase keys above are
        // the legacy spellings, kept while clients migrate to this block.
        "options": renderer::options::options_json(live),
        // Per-family placement of fixed channels (`renderer::placement`):
        // each family's own settings and what they resolve to, keyed by
        // name; `placementFamilies` lists the families a client offers, in
        // order (the renderer's own and the loaded bridge's).
        "placement": placement_json(&live.placement, live.binaural.output_mode),
        "placementFamilies": placement_families_json(&live.placement),
        // Legacy mirror of the generic family's own entries (null = none),
        // for clients that predate `placement`.
        "virtualBed": live.placement.family(renderer::placement::SourceFamily::GENERIC)
            .layout.as_ref()
            .map(|bed| serde_json::to_value(bed).unwrap_or(serde_json::Value::Null)),
        "distanceModel": live.distance_model.to_string(),
        "distanceModelMetric": live.distance_model_metric.to_string(),
        "roomRatio": {
            "width": live.room_ratio[0],
            "length": live.room_ratio[1],
            "height": live.room_ratio[2],
            "rear": live.room_ratio_rear,
            "lower": live.room_ratio_lower,
            "centerBlend": live.room_ratio_center_blend,
            // The room scale (metres-per-unit = radius_m = Width/2), broadcast
            // here in the reliable room domain so Studio restores it directly
            // instead of via the fragile layout-radius path. Live (editable)
            // value, so an in-session edit isn't reverted by a stale topology.
            "scaleM": room_scale_m
        },
        "spread": {
            "min": spread.spread_min,
            "max": spread.spread_max,
            "fromDistance": spread.spread_from_distance,
            "distanceRange": spread.spread_distance_range,
            "distanceCurve": spread.spread_distance_curve,
            "sizeToSpreadMode": spread.size_to_spread_mode.as_str()
        },
        "distanceDiffuse": {
            "enabled": live.use_distance_diffuse,
            "threshold": live.distance_diffuse_threshold,
            "curve": live.distance_diffuse_curve,
            "metric": live.distance_diffuse_metric.to_string(),
            "mirrorAxes": {
                "x": live.distance_diffuse_mirror_axes.x,
                "y": live.distance_diffuse_mirror_axes.y,
                "z": live.distance_diffuse_mirror_axes.z
            }
        },
        "vbapCartesian": {
            "xSize": live.evaluation.cartesian.x_size,
            "ySize": live.evaluation.cartesian.y_size,
            "zSize": live.evaluation.cartesian.z_size,
            "zNegSize": live.evaluation.cartesian.z_neg_size
        },
        "vbapPolar": {
            "azimuthResolution": live.evaluation.polar.azimuth_values,
            "elevationResolution": live.evaluation.polar.elevation_values,
            "distanceRes": live.evaluation.polar.distance_res,
            "distanceMax": live.evaluation.polar.distance_max,
            "positionInterpolation": live.evaluation.position_interpolation
        },
        "renderBackendState": serde_json::from_str::<serde_json::Value>(&render_backend_state_json)
            .unwrap_or_else(|_| json!({})),
        "binaural": {
            "outputMode": live.binaural.output_mode.as_str(),
            "mode": live.binaural.mode.as_str(),
            // What actually renders: a room response (`brir` source) only
            // knows its loudspeakers, so it forces the virtual-speaker path
            // whatever `mode` says.
            "modeEffective": if matches!(
                live.binaural.hrir_source,
                renderer::binaural::HrirSource::Brir(_)
            ) {
                "cascaded"
            } else {
                live.binaural.mode.as_str()
            },
            "ears": live.binaural.ears.iter().map(|e| json!({
                "gain": e.gain,
                "muted": e.muted,
            })).collect::<Vec<_>>(),
            "unitScaleM": live.binaural.unit_scale_m,
            "headRadiusM": live.binaural.head_radius_m,
            "reflections": reflections_json(&live.binaural),
            "reverb": {
                "enabled": live.binaural.reverb.enabled,
                "level": live.binaural.reverb.level,
                "rt60S": live.binaural.reverb.rt60_s,
                "predelayMs": live.binaural.reverb.predelay_ms,
                "size": live.binaural.reverb.size,
                "rt60LowRatio": live.binaural.reverb.rt60_low_ratio,
                "rt60HighRatio": live.binaural.reverb.rt60_high_ratio,
            },
            "airAbsorption": live.binaural.air_absorption,
            "diffuseFieldEq": live.binaural.diffuse_field_eq,
            "sphereCoordinates": live.binaural.sphere_coordinates,
            "hrirSource": live.binaural.hrir_source.as_str(),
            // The parametric sources' settings, which travel inside the
            // source string: echoed so a client shows what is rendered (and
            // saved) rather than its own defaults.
            "hrirParams": hrir_params_json(&live.binaural.hrir_source),
            "hrtfSofaPath": match &live.binaural.hrir_source {
                renderer::binaural::HrirSource::Sofa(p) => &**p,
                _ => "",
            },
            // What is actually convolved: differs from `hrirSource` when the
            // SOFA file failed to load and the build fell back to KEMAR, in
            // which case `hrirError` says why.
            "hrirEffective": hrir_status.effective.as_str(),
            "hrirError": hrir_status.error,
            "brirSofaPath": match &live.binaural.hrir_source {
                renderer::binaural::HrirSource::Brir(p) => &**p,
                _ => "",
            },
            // The files last named for the two file sources, kept while
            // another source renders: what a bare `sofa` / `brir` reopens,
            // and what the config keeps.
            "hrtfSofaPathLast": live.binaural.last_sofa_path,
            "brirSofaPathLast": live.binaural.last_brir_path,
            // A room response (`brir` source): its load options, and what
            // the renderer holds of it — or why it holds nothing, in which
            // case the virtual room is binauralised by the HRTF stage.
            "brir": {
                "headTracking": match live.binaural.brir.head_tracking {
                    None => json!("auto"),
                    Some(b) => json!(b),
                },
                "maxLengthS": live.binaural.brir.max_length_s,
                "tailFloorDb": live.binaural.brir.tail_floor_db,
                "roomLevelDb": live.binaural.brir.room_level_db,
                "path": brir_status.path,
                "loaded": brir_status.loaded.as_ref().map(brir_loaded_json),
                "error": brir_status.error,
                // The set's own loudspeakers, once the topology renders on
                // them (`RenderTopology::brir_layout`): what the listener is
                // panned onto in place of the editable layout. Read-only —
                // the measurement fixes them.
                "layout": active_topology.brir_layout.then(|| {
                    serde_json::to_value(&active_topology.speaker_layout)
                        .unwrap_or(serde_json::Value::Null)
                }),
                "layoutError": brir_layout_error,
                // The measured room those loudspeakers stand in, which the
                // render pans in instead of the user's room (#803): its box
                // in metres, whether that box is an estimate around the
                // loudspeakers rather than the file's, and the stage's
                // ratios of it in the shape of `roomRatio` (its scale is
                // the metres to one unit). `null` with `layout`.
                "room": active_topology
                    .measured_room
                    .as_ref()
                    .map(|measured| brir_room_json(measured, active_topology.room)),
            },
            "headPose": {
                "w": live.binaural.head_pose.w,
                "x": live.binaural.head_pose.x,
                "y": live.binaural.head_pose.y,
                "z": live.binaural.head_pose.z
            },
            "tracking": {
                // Where poses come from (`osc`, `nx`, `sony`); the OSC
                // address and format below are kept whatever it is.
                "source": live.binaural.tracking.source.as_str(),
                "sonyPort": live.binaural.tracking.sony_port,
                // The tracker helper the engine runs for a hardware source:
                // `off` when none runs, `missing` when it was not found.
                "helper": {
                    "state": head_tracker.state.as_str(),
                    "device": head_tracker.device,
                    "battery": head_tracker.battery,
                    "message": head_tracker.message,
                },
                "address": live.binaural.tracking.address.as_deref(),
                "format": live.binaural.tracking.format.as_str(),
                "smoothing": live.binaural.tracking.smoothing,
                "invert": live.binaural.tracking.invert,
                // Three-pose axis calibration: 0 idle, 1 = turn left next,
                // 2 = look up next; and whether axes are calibrated at all.
                "calibrationStep": live.binaural.tracking.calibration.step(),
                "axesCalibrated": live.binaural.tracking.axes
                    != renderer::binaural::HeadPose::identity()
            }
        }
    })
    .to_string()
}

/// Build the capabilities handshake describing what this renderer instance can
/// actually do, so studio can label the connection and hide inapplicable panels.
///
/// Capabilities are derived from the host's actual control surfaces:
/// - `has_audio` (an [`AudioControl`] is attached) → output device and
///   latency-target controls apply (the standalone CLI/service).
/// - `has_input` (an [`InputControl`] is attached) → input-source controls apply.
///
/// The embedded host (`liborender` inside mpv) owns no audio output or input
/// stage — mpv does — so it attaches neither and advertises the reduced set,
/// tagged `variant: "embedded"` / `host: "mpv"` for the connection label.
/// The parametric HRIR sources' settings (`hrirParams`), `null` for the
/// others.
/// A resident BRIR set: its shape, and its geometry for a client to draw —
/// the loudspeakers in metres around the listener (renderer frame, the
/// set's order, the order of `brir.layout`), and the room they stand in
/// when the file describes it (`RoomType`, the two corners of a shoebox).
fn brir_loaded_json(set: &renderer::binaural::BrirSummary) -> serde_json::Value {
    json!({
        "conventions": set.conventions,
        "emitters": set.emitters,
        "orientations": set.orientations,
        "maxTaps": set.max_taps,
        "sampleRate": set.sample_rate,
        "bytes": set.bytes,
        "emittersM": set.emitter_positions,
        "roomType": set.room_type,
        "roomCornersM": set.room_corners_m,
    })
}

/// The measured room a BRIR set's loudspeakers stand in, as the stage pans
/// in it ([`renderer::binaural::brir::MeasuredRoom`]): the box, whether it
/// is an estimate, and the ratios in the `roomRatio` shape so that a client
/// reads it as it reads the user's room.
fn brir_room_json(
    measured: &renderer::binaural::brir::MeasuredRoom,
    room: renderer::live_params::RoomRatios,
) -> serde_json::Value {
    json!({
        "boxM": measured.box_m,
        "estimated": measured.estimated,
        "ratio": {
            "width": room.ratio[0],
            "length": room.ratio[1],
            "height": room.ratio[2],
            "rear": room.rear,
            "lower": room.lower,
            "centerBlend": room.center_blend,
            "scaleM": measured.radius_m(),
        },
    })
}

/// The early-reflection settings, with the room the stage mirrors sources
/// in: the configured extents grown to contain the scene
/// (`reflections::room_containing_scene`), so a client draws the room the
/// listener is in rather than the minimum that was asked for.
fn reflections_json(binaural: &renderer::live_params::BinauralLiveParams) -> serde_json::Value {
    let reflections = &binaural.reflections;
    json!({
        "enabled": reflections.enabled,
        "roomM": reflections.room_size_m,
        "roomEffectiveM": renderer::binaural::reflections::room_containing_scene(
            reflections.room_size_m,
            binaural.unit_scale_m,
        ),
        "level": reflections.level,
        "wallCutoffHz": reflections.wall_cutoff_hz,
    })
}

fn hrir_params_json(source: &renderer::binaural::HrirSource) -> serde_json::Value {
    match source {
        renderer::binaural::HrirSource::Pinna {
            preset,
            d_scale_pct,
            depth_pct,
        } => json!({
            "preset": preset.as_str(),
            "dScalePct": d_scale_pct,
            "depthPct": depth_pct,
        }),
        renderer::binaural::HrirSource::Prtf {
            freq_scale_pct,
            depth_pct,
        } => json!({
            "freqScalePct": freq_scale_pct,
            "depthPct": depth_pct,
        }),
        _ => serde_json::Value::Null,
    }
}

/// The options schema a host publishes: the core options, then its own.
fn options_schema_json(host: Option<&dyn crate::HostControlHandler>) -> String {
    let mut entries = renderer::options::schema_entries();
    if let Some(host) = host {
        entries.extend(host.options_schema());
    }
    serde_json::Value::Array(entries).to_string()
}

/// `/state/host_options`: the host's options, requested and applied, and its
/// `Staged` groups' pending flags. `None` for a host that declares none.
fn host_options_json(host: &dyn crate::HostControlHandler) -> Option<String> {
    let options = host.options_json();
    if options.is_empty() {
        return None;
    }
    let pending: serde_json::Map<String, serde_json::Value> = host
        .option_groups_pending()
        .into_iter()
        .map(|(group, pending)| (group.to_string(), pending.into()))
        .collect();
    Some(
        json!({
            "options": options,
            "applied": host.options_applied_json(),
            "pending": pending,
        })
        .to_string(),
    )
}

fn build_renderer_capabilities_json(has_audio: bool, has_input: bool) -> String {
    let mut domains = vec!["renderer", "layout", "speakers", "loudness"];
    let mut control_config = vec!["layout", "speakers"];
    if has_audio {
        domains.push("audio");
        // The output device and the latency target live in the audio-output
        // stage, with what regulates it. `sync` is the engine that holds an
        // end-to-end latency (`docs/latency-regulation.md`); a renderer
        // from before it said `adaptive_resampling` here, with the tuning
        // controls a client then showed.
        control_config.push("audio");
        control_config.push("sync");
    }
    if has_input {
        domains.push("input");
        control_config.push("input");
    }
    // What a client compares with its own file system, to know whether a
    // path it holds means anything here (`crate::locality`).
    let locality =
        crate::locality::probe().map(|(path, token)| json!({ "path": path, "token": token }));
    json!({
        "producer": "renderer",
        "locality": locality,
        "variant": if has_audio { "standalone" } else { "embedded" },
        "host": if has_audio { "cli" } else { "mpv" },
        "domains": domains,
        "realtime": ["master_gain", "speaker_gain"],
        "spatial": true,
        "metering": true,
        "fileRequestIds": true,
        // Every /state/file/upload carries the upload_id its begin gave:
        // a client that sent one never matches an outcome by name.
        "uploadIds": true,
        "controlConfig": control_config,
        // What a client compares its own contract with (osc-contract).
        "contractRevision": crate::osc_contract::CONTRACT_REVISION
    })
    .to_string()
}

#[cfg(test)]
mod render_backend_snapshot_tests {
    use super::{HybridOptionsSnapshot, RenderBackendStateSnapshot};

    /// Older Studios deserialise `restore_backend_available` without a
    /// default, so dropping it would make them discard the whole snapshot.
    #[test]
    fn keeps_the_deprecated_restore_flag_for_older_studios() {
        let snapshot = RenderBackendStateSnapshot {
            selection: String::new(),
            effective: String::new(),
            effective_label: String::new(),
            available_backends: Vec::new(),
            backend_param_values_by_id: Default::default(),
            capabilities: Default::default(),
            allowed_evaluation_modes: Vec::new(),
            frozen_room_ratio: false,
            frozen_speakers: false,
            restore_backend_available: false,
            hybrid: HybridOptionsSnapshot {
                external_backend: String::new(),
                internal_backend: String::new(),
                curve: Vec::new(),
                curve_smoothing: 0.0,
                metric: String::new(),
            },
        };
        let v = serde_json::to_value(&snapshot).expect("serialisable snapshot");
        assert_eq!(v["restore_backend_available"], false);
    }
}

#[cfg(test)]
mod capability_tests {
    use super::build_renderer_capabilities_json;

    fn parse(json: &str) -> serde_json::Value {
        serde_json::from_str(json).expect("valid capabilities JSON")
    }

    #[test]
    fn both_variants_advertise_the_contract_revision() {
        for has_host in [true, false] {
            let v = parse(&build_renderer_capabilities_json(has_host, has_host));
            assert_eq!(
                v["contractRevision"],
                crate::osc_contract::CONTRACT_REVISION
            );
            assert_eq!(v["uploadIds"], true);
        }
    }

    #[test]
    fn standalone_advertises_full_set() {
        let v = parse(&build_renderer_capabilities_json(true, true));
        assert_eq!(v["variant"], "standalone");
        assert_eq!(v["host"], "cli");
        assert_eq!(v["fileRequestIds"], true);
        let domains = v["domains"].as_array().unwrap();
        assert!(domains.iter().any(|d| d == "audio"));
        assert!(domains.iter().any(|d| d == "input"));
        let cc = v["controlConfig"].as_array().unwrap();
        assert!(cc.iter().any(|c| c == "audio"));
        assert!(cc.iter().any(|c| c == "sync"));
        assert!(!cc.iter().any(|c| c == "adaptive_resampling"));
        assert!(cc.iter().any(|c| c == "input"));
    }

    #[test]
    fn embedded_drops_audio_and_input() {
        let v = parse(&build_renderer_capabilities_json(false, false));
        assert_eq!(v["variant"], "embedded");
        assert_eq!(v["host"], "mpv");
        assert_eq!(v["fileRequestIds"], true);
        let domains = v["domains"].as_array().unwrap();
        assert!(!domains.iter().any(|d| d == "audio"));
        assert!(!domains.iter().any(|d| d == "input"));
        // Spatial domains stay.
        assert!(domains.iter().any(|d| d == "renderer"));
        assert!(domains.iter().any(|d| d == "speakers"));
        let cc = v["controlConfig"].as_array().unwrap();
        assert!(!cc.iter().any(|c| c == "audio"));
        assert!(!cc.iter().any(|c| c == "sync"));
        assert!(!cc.iter().any(|c| c == "input"));
        assert!(cc.iter().any(|c| c == "speakers"));
    }
}

/// `/omniphony/state/loudness`: the switch, the level the stream states
/// (`source`) and the linear gain applied. `assumed` is there only while the
/// gain goes by an assumed level, the stream stating none.
pub fn build_loudness_state_json(live: &renderer::live_params::LiveParams) -> String {
    let assumed = live.assumed_dialogue_level();
    let level = live.dialogue_level.map(f32::from).or(assumed);
    let gain = match level {
        Some(level) if live.options.use_loudness => 10.0_f32.powf((-31.0 - level) / 20.0),
        _ => 1.0,
    };
    let mut state = json!({
        "enabled": live.options.use_loudness,
        "source": live.dialogue_level,
        "gain": gain
    });
    if let Some(level) = assumed {
        state["assumed"] = json!(level);
    }
    state.to_string()
}

/// `/omniphony/state/speakers`: each speaker's live gain, delay, mute and
/// correction filter, and whether a measurement session holds the filters
/// off (`correctionBypassed`).
pub fn build_speakers_state_json(
    live: &LiveParams,
    layout: &renderer::speaker_layout::SpeakerLayout,
    correction: &renderer::output_correction::OutputCorrectionStatus,
    correction_bypassed: bool,
) -> String {
    // The status describes the filters it was prepared for; until the set
    // asked for lands, the speakers that name a filter read as pending.
    let current = correction.generation == live.output_filters.generation;
    let speakers = layout
        .speakers
        .iter()
        .enumerate()
        .map(|(idx, speaker)| {
            let live_state = live.speakers.get(&idx);
            json!({
                "id": idx,
                "gain": live_state.map_or_else(
                    || renderer::live_params::speaker_gain_linear(speaker.gain_db),
                    |state| state.gain
                ),
                "delayMs": live_state
                    .map(|state| state.delay_ms)
                    .unwrap_or(speaker.delay_ms)
                    .max(0.0),
                "muted": live_state.map(|state| state.muted).unwrap_or(false),
                "correction": live
                    .output_filters
                    .source(idx)
                    .map(|source| correction_json(source, current.then(|| {
                        correction.outputs.get(idx).and_then(Option::as_ref)
                    }).flatten())),
            })
        })
        .collect::<Vec<_>>();
    json!({ "speakers": speakers, "correctionBypassed": correction_bypassed }).to_string()
}

/// One speaker's correction filter in `/state/speakers`: where it comes from
/// (`origin`: a `file`, or `live` taps a measurement client uploaded and no
/// Save has written yet), and how it loaded (`pending` until the stage has
/// prepared it).
fn correction_json(
    source: &renderer::output_correction::FilterSource,
    status: Option<&renderer::output_correction::FilterStatus>,
) -> serde_json::Value {
    use renderer::output_correction::FilterSource;
    let mut value = match source {
        FilterSource::File(file) => json!({ "origin": "file", "file": &**file }),
        FilterSource::Samples(samples) => json!({
            "origin": "live",
            "sourceRate": samples.sample_rate,
            "sourceTaps": samples.taps.len(),
            "hash": format!("{:016x}", samples.hash),
        }),
    };
    let fields = match status {
        None => json!({ "state": "pending" }),
        Some(status) => match &status.error {
            Some(error) => json!({ "state": "error", "error": error }),
            None => json!({
                "state": "loaded",
                "taps": status.taps,
                "sourceRate": status.source_rate,
                "sourceTaps": status.source_taps,
                "hash": format!("{:016x}", status.hash),
            }),
        },
    };
    if let (Some(value), serde_json::Value::Object(fields)) = (value.as_object_mut(), fields) {
        value.extend(fields);
    }
    value
}

/// Build the core OSC messages for a live-state snapshot.
///
/// Returns `Vec<OscPacket>` rather than encoded bytes so the engine wrapper
/// can append `HostControlHandler::extend_snapshot()` + the
/// `/state/snapshot_complete` marker and bundle/encode the whole thing. The
/// core never references host-owned audio/input state directly; capabilities
/// are passed in (`has_audio`/`has_input`) by the engine wrapper, derived from
/// whether a `HostControlHandler` is attached.
/// JSON payload of [`crate::osc_contract::STATE_PROFILES`]:
/// `{"active": "...", "names": ["..."], "generation": n, "instance_epoch": e}`.
/// `/omniphony/state/render/bridges`: the bridges asked for, then what the
/// host loaded and what failed.
pub fn bridges_state_json(control: &RendererControl) -> String {
    json!({
        "requested": control
            .bridge_paths()
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>(),
        "bridges": control.bridges_status(),
    })
    .to_string()
}

pub fn profiles_state_json(control: &RendererControl) -> String {
    let (info, generation) = control.profiles_view();
    json!({
        "active": info.active,
        "names": info.names,
        // The pair a guard names (`osc_contract::CONTROL_GUARD`).
        "generation": generation,
        "instance_epoch": control.instance_epoch(),
    })
    .to_string()
}

pub fn build_live_state_bundle(
    control: &Arc<RendererControl>,
    has_audio: bool,
    has_input: bool,
) -> Vec<OscPacket> {
    build_live_state_bundle_with_host(control, has_audio, has_input, None)
}

/// [`build_live_state_bundle`] with the registered host handler, whose
/// declared options join the published schema and go out in
/// `/state/host_options`.
pub fn build_live_state_bundle_with_host(
    control: &Arc<RendererControl>,
    has_audio: bool,
    has_input: bool,
    host: Option<&dyn crate::HostControlHandler>,
) -> Vec<OscPacket> {
    // Before the live lock: it reads the live params itself.
    let brir_layout_error = control.brir_layout().err();
    let live = control.live.read();
    let active_topology = control.active_topology();
    let editable_layout = control.editable_layout();
    let layout_json = serde_json::to_string(&editable_layout).unwrap_or_else(|_| "{}".to_string());
    let speakers_state_json = build_speakers_state_json(
        &live,
        &editable_layout,
        &control.output_correction_status(),
        control.measurement.filters_bypass_requested(),
    );
    let renderer_state_json = build_renderer_state_json(
        &live,
        &active_topology,
        editable_layout.radius_m,
        control.available_backends(),
        control.plugin_params(),
        // The name→label classifier lives in orender_engine (bridge_api types),
        // which runtime_control can't reach; the engine's recompute broadcast
        // (fired on topology build and every layout edit) carries the real list.
        &[],
        &control.fixed_channel_catalog(),
        &control.fixed_channel_processing(),
        control.crossover_info(),
        &control.binaural_hrir_status(),
        &control.binaural_brir_status(),
        brir_layout_error,
        &control.head_tracker_status(),
    );

    let mut messages = vec![
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_CAPABILITIES.to_string(),
            args: vec![OscType::String(build_renderer_capabilities_json(
                has_audio, has_input,
            ))],
        }),
        OscPacket::Message(OscMessage {
            // Schema of the declared live options (registry rows: key, kind,
            // default, flags, i18n keys) — same pattern as the generator /
            // phantom param schemas, so clients can build controls from it.
            addr: crate::osc_contract::STATE_OPTIONS_SCHEMA.to_string(),
            args: vec![OscType::String(options_schema_json(host))],
        }),
        OscPacket::Message(OscMessage {
            // Named config profiles (docs/config-profiles.md): active + list,
            // so clients render the picker without reading the config file.
            addr: crate::osc_contract::STATE_PROFILES.to_string(),
            args: vec![OscType::String(profiles_state_json(control))],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_RENDERER.to_string(),
            args: vec![OscType::String(renderer_state_json)],
        }),
        OscPacket::Message(OscMessage {
            // The pose in use, with the state it belongs to. The dedicated
            // channel only speaks while a feed sends poses: a pose a change
            // of sensor put back to the front, or one set by hand or by a
            // recenter, has no later packet to tell it.
            addr: crate::osc_contract::STATE_HEAD_POSE.to_string(),
            args: [
                live.binaural.head_pose.w,
                live.binaural.head_pose.x,
                live.binaural.head_pose.y,
                live.binaural.head_pose.z,
            ]
            .into_iter()
            .map(OscType::Float)
            .collect(),
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_LAYOUT.to_string(),
            args: vec![OscType::String(layout_json)],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_SPEAKERS.to_string(),
            args: vec![OscType::String(speakers_state_json)],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_LOUDNESS.to_string(),
            args: vec![OscType::String(build_loudness_state_json(&live))],
        }),
        OscPacket::Message(OscMessage {
            // Monitoring cadences — renderer is the source of truth so studio
            // syncs its UI from here instead of pushing its own localStorage.
            addr: crate::osc_contract::STATE_MONITORING.to_string(),
            args: vec![OscType::String(
                json!({
                    "meterRateHz": control.meter_rate_hz(),
                    "diagRateHz": control.diag_rate_hz(),
                })
                .to_string(),
            )],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_RENDER_EVALUATION_CARTESIAN_X_SIZE.to_string(),
            args: vec![OscType::Int(live.evaluation.cartesian.x_size as i32)],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_RENDER_EVALUATION_CARTESIAN_Y_SIZE.to_string(),
            args: vec![OscType::Int(live.evaluation.cartesian.y_size as i32)],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_RENDER_EVALUATION_CARTESIAN_Z_SIZE.to_string(),
            args: vec![OscType::Int(live.evaluation.cartesian.z_size as i32)],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_RENDER_EVALUATION_CARTESIAN_Z_NEG_SIZE.to_string(),
            args: vec![OscType::Int(live.evaluation.cartesian.z_neg_size as i32)],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_RENDER_EVALUATION_POSITION_INTERPOLATION.to_string(),
            args: vec![OscType::Int(if live.evaluation.position_interpolation {
                1
            } else {
                0
            })],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_RENDER_EVALUATION_OBJECT_SIZE_INTERVALS.to_string(),
            args: vec![OscType::Int(live.evaluation.object_size_intervals as i32)],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_LOG_LEVEL.to_string(),
            args: vec![OscType::String(
                live_log::current_runtime_level_name().to_string(),
            )],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_RENDER_EVALUATION_POLAR_AZIMUTH_RESOLUTION.to_string(),
            args: vec![OscType::Int(live.evaluation.polar.azimuth_values.max(1))],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_RENDER_EVALUATION_POLAR_ELEVATION_RESOLUTION
                .to_string(),
            args: vec![OscType::Int(live.evaluation.polar.elevation_values.max(1))],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_RENDER_EVALUATION_POLAR_DISTANCE_RES.to_string(),
            args: vec![OscType::Int(live.evaluation.polar.distance_res.max(1))],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_RENDER_EVALUATION_POLAR_DISTANCE_MAX.to_string(),
            args: vec![OscType::Float(live.evaluation.polar.distance_max.max(0.01))],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_VBAP_ALLOW_NEGATIVE_Z.to_string(),
            // The live value, which the gain models are built with; the
            // engine's default is off.
            args: vec![OscType::Int(i32::from(live.evaluation.allow_negative_z))],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_CONFIG_SAVED.to_string(),
            args: vec![OscType::Int(
                if control
                    .config_dirty
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    0
                } else {
                    1
                },
            )],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_INPUT_PIPE.to_string(),
            args: vec![OscType::String(control.input_path().unwrap_or_default())],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_RENDER_BRIDGE_PATH.to_string(),
            args: vec![OscType::String(
                control
                    .first_bridge_path()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default(),
            )],
        }),
        OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_RENDER_BRIDGES.to_string(),
            args: vec![OscType::String(bridges_state_json(control))],
        }),
        OscPacket::Message(OscMessage {
            // The config file this renderer instance actually loaded. Empty
            // means it booted on built-in defaults (no config). Studio shows
            // this in About so a CLI-vs-host config mismatch (e.g. mpv falling
            // back to defaults while the CLI used ~/.config/omniphony) is
            // immediately visible.
            addr: crate::osc_contract::STATE_RENDER_CONFIG_PATH.to_string(),
            args: vec![OscType::String(
                control
                    .config_path()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default(),
            )],
        }),
        OscPacket::Message(OscMessage {
            // Did that config actually load? "loaded" / "missing" /
            // "parse_error", or "" when no config path was given (defaults by
            // design). A non-"loaded" value means the renderer is on built-in
            // defaults despite config_path looking valid — Studio flags it red.
            addr: crate::osc_contract::STATE_RENDER_CONFIG_STATUS.to_string(),
            args: vec![OscType::String(control.config_status().unwrap_or_default())],
        }),
        OscPacket::Message(OscMessage {
            // Build fingerprint of THIS renderer (git-describe + build time,
            // stamped into runtime_control which both the CLI binary and the
            // mpv-embedded liborender link). Studio shows it in About so a
            // liborender-vs-orender version skew is visible at a glance.
            addr: crate::osc_contract::STATE_RENDER_VERSION.to_string(),
            args: vec![OscType::String(crate::build_fingerprint())],
        }),
        OscPacket::Message(OscMessage {
            // Path of the process serving this engine. Two checkouts of the same
            // commit share a fingerprint, so only the path tells a client whether
            // the renderer answering on this port is the one it started or one
            // left behind by another environment.
            addr: crate::osc_contract::STATE_RENDER_EXECUTABLE.to_string(),
            args: vec![OscType::String(crate::executable_path())],
        }),
        OscPacket::Message(OscMessage {
            // C-ABI version ("major.minor") of the liborender shim hosting this
            // engine, or "" when the engine is linked directly as a Rust crate
            // (the CLI — no C ABI involved). Studio shows it in About next to
            // the build fingerprint.
            addr: crate::osc_contract::STATE_RENDER_ABI.to_string(),
            args: vec![OscType::String(
                control
                    .host_abi()
                    .map(|(major, minor)| format!("{major}.{minor}"))
                    .unwrap_or_default(),
            )],
        }),
        OscPacket::Message(OscMessage {
            // The bridge_api this engine loads bridges of (same minor only).
            // Studio shows it in About next to the ABI, so "installed and no
            // sound" can be matched against the bridge's own version (#676).
            addr: crate::osc_contract::STATE_RENDER_BRIDGE_API.to_string(),
            args: vec![OscType::String(bridge_api::VERSION.to_string())],
        }),
        OscPacket::Message(OscMessage {
            // Non-empty when this renderer came up in the degraded "no decoder"
            // state because the bridge couldn't be resolved/loaded. The embedded
            // (mpv) host returns NULL from orender_create in that case (so mpv
            // falls back to its native decoder), but a process-global degraded
            // reporter still serves OSC so Studio can show a red banner with this
            // message. Empty in normal operation.
            addr: crate::osc_contract::STATE_RENDER_BRIDGE_ERROR.to_string(),
            args: vec![OscType::String(control.bridge_error().unwrap_or_default())],
        }),
    ];
    if let Some(host_options) = host.and_then(host_options_json) {
        messages.push(OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_HOST_OPTIONS.to_string(),
            args: vec![OscType::String(host_options)],
        }));
    }

    // DRC is a decode-stage control owned by the core (lives in liborender).
    // Always publish the DRC fields on /state/input. When a host_audio
    // HostControlHandler is attached, its extend_snapshot() emits a separate
    // /state/input message carrying the live-input device fields; Studio's
    // InputDomainState parser (omniphony-studio-core, osc/apply.rs) merges
    // partial payloads, so two /state/input messages in one bundle compose
    // cleanly.
    messages.push(OscPacket::Message(OscMessage {
        addr: crate::osc_contract::STATE_INPUT.to_string(),
        args: vec![OscType::String(
            json!({
                "drcMode": live.options.drc_mode,
                "drcWeight": live.options.drc_weight,
                "supportedDrcModes": control.bridge_supported_drc_modes(),
                // What becomes of the `object_curves` option.
                "objectCurves": if live.options.object_curves {
                    control.object_curves_state().as_str()
                } else {
                    "off"
                },
                // What the stream tags among its channels (the dialogue a
                // format codes apart): `[{kind, language, label, channels}]`.
                "channelTags": serde_json::from_str::<serde_json::Value>(&control.channel_tags())
                    .unwrap_or_else(|_| serde_json::Value::Array(Vec::new())),
            })
            .to_string(),
        )],
    }));

    let mut all_messages = messages;

    all_messages.push(OscPacket::Message(OscMessage {
        addr: crate::osc_contract::STATE_SOURCE_BOUNDS.to_string(),
        args: crate::osc::source_bounds_args(&live.source_bounds),
    }));
    all_messages.push(OscPacket::Message(OscMessage {
        addr: crate::osc_contract::STATE_MUTE_STATIC_OBJECTS.to_string(),
        args: crate::osc::mute_static_objects_args(&live.static_objects),
    }));

    for (&idx, obj) in &live.objects {
        if obj.muted {
            all_messages.push(OscPacket::Message(OscMessage {
                addr: format!("/omniphony/state/object/{}/mute", idx),
                args: vec![OscType::Int(1)],
            }));
        }
    }

    // The engine wrapper appends `HostControlHandler::extend_snapshot()` and
    // the `/state/snapshot_complete` marker, then bundles + encodes.
    all_messages
}

/// The `placement` block of the renderer snapshot: per family of the table,
/// its `label`, whether it is `declared` (by the renderer or the loaded
/// bridge, else known only from the config), its `defaultMode` (the mode on
/// speakers when neither it nor the generic family sets one; headphones
/// default to sphere), its own `mode`/`layout` (null
/// when unset, i.e. inherited) and the effective result on the current
/// output — `effectiveMode`, `modeSource` saying why (`own`, `generic`,
/// `headphones` or `family`), and `layoutSource` saying whose entries apply
/// (`own`, `generic` or `none`).
fn placement_json(
    state: &renderer::placement::PlacementState,
    output: renderer::live_params::OutputMode,
) -> serde_json::Value {
    use renderer::placement::SourceFamily;
    let generic_has_layout = state.family(SourceFamily::GENERIC).layout.is_some();
    let mut families = serde_json::Map::new();
    for (family, info) in state.families() {
        let own = state.family(family);
        let (effective_mode, mode_source) = state.resolve_mode(family, output);
        let layout_source = if own.layout.is_some() {
            "own"
        } else if generic_has_layout {
            "generic"
        } else {
            "none"
        };
        families.insert(
            info.name.clone(),
            json!({
                "label": info.label,
                "declared": info.declared,
                "defaultMode": info.default_mode.as_str(),
                "mode": own.mode.map(|m| m.as_str()),
                "layout": own.layout.as_ref()
                    .map(|bed| serde_json::to_value(bed).unwrap_or(serde_json::Value::Null)),
                "effectiveMode": effective_mode.as_str(),
                "modeSource": mode_source.as_str(),
                "layoutSource": layout_source,
            }),
        );
    }
    serde_json::Value::Object(families)
}

/// The families a client offers, by name, in order: the generic family, the
/// loaded bridge's in its catalogue order, then the renderer's PCM input.
/// A family known only from the config is left out — no stream can have it.
fn placement_families_json(state: &renderer::placement::PlacementState) -> serde_json::Value {
    use renderer::placement::SourceFamily;
    let name = |family| state.info(family).name.as_str();
    let bridge = state
        .families()
        .filter(|(family, info)| {
            info.declared && *family != SourceFamily::GENERIC && *family != SourceFamily::PCM
        })
        .map(|(_, info)| info.name.as_str());
    let names: Vec<&str> = std::iter::once(name(SourceFamily::GENERIC))
        .chain(bridge)
        .chain(std::iter::once(name(SourceFamily::PCM)))
        .collect();
    json!(names)
}

#[cfg(test)]
mod brir_loaded_tests {
    use super::{brir_loaded_json, brir_room_json};
    use renderer::binaural::BrirSummary;
    use renderer::binaural::brir::MeasuredRoom;

    /// The room the render pans in travels in the user's room's shape, with
    /// its box and whether the box is an estimate.
    #[test]
    fn a_measured_room_publishes_its_box_and_ratios() {
        let measured = MeasuredRoom {
            box_m: [[-2.0, -1.0, -1.2], [3.0, 4.5, 1.8]],
            estimated: true,
        };
        let json = brir_room_json(&measured, measured.ratios(0.5));
        assert_eq!(json["boxM"][1][1], 4.5);
        assert_eq!(json["estimated"], true);
        assert_eq!(json["ratio"]["width"], 1.0);
        assert_eq!(json["ratio"]["length"], 1.5);
        assert_eq!(json["ratio"]["scaleM"], 3.0);
        assert_eq!(json["ratio"]["centerBlend"], 0.5);
    }

    /// The set's geometry travels with its shape: the loudspeakers in
    /// metres in the set's order, the room's corners when the file has
    /// them, null otherwise.
    #[test]
    fn a_resident_set_publishes_its_loudspeakers_and_room() {
        let summary = BrirSummary {
            conventions: "MultiSpeakerBRIR".into(),
            emitters: 2,
            emitter_positions: vec![[-1.0, 1.7, 0.0], [1.0, 1.7, 0.0]],
            orientations: 1,
            max_taps: 100,
            sample_rate: 48_000,
            bytes: 800,
            room_type: Some("shoebox".into()),
            room_corners_m: Some([[-2.0, -3.0, -1.2], [2.0, 3.0, 1.3]]),
        };
        let json = brir_loaded_json(&summary);
        assert_eq!(json["emitters"], 2);
        assert_eq!(json["emittersM"][1][0], 1.0);
        assert_eq!(
            json["emittersM"][1][1]
                .as_f64()
                .map(|v| (v - 1.7).abs() < 1e-6),
            Some(true)
        );
        assert_eq!(json["roomType"], "shoebox");
        assert_eq!(json["roomCornersM"][0][1], -3.0);
        let bare = BrirSummary {
            room_type: None,
            room_corners_m: None,
            ..summary
        };
        let json = brir_loaded_json(&bare);
        assert!(json["roomType"].is_null() && json["roomCornersM"].is_null());
    }
}

#[cfg(test)]
mod reflections_tests {
    use super::reflections_json;
    use renderer::live_params::BinauralLiveParams;

    /// The room published as in use is the configured one grown to hold
    /// the scene: at a distance scale of 3 every axis is 6.7 m; a room
    /// already larger than the scene is published as it is.
    #[test]
    fn the_room_in_use_is_the_configured_one_grown_to_hold_the_scene() {
        let mut binaural = BinauralLiveParams::default();
        binaural.reflections.room_size_m = [4.0, 5.0, 2.7];
        binaural.unit_scale_m = 3.0;
        // The extents travel as `f32`, so they are read back as numbers
        // rather than compared as JSON.
        let axes = |value: &serde_json::Value| -> Vec<f64> {
            value
                .as_array()
                .expect("an array")
                .iter()
                .map(|v| v.as_f64().expect("a number"))
                .collect()
        };
        let near = |got: &[f64], want: [f64; 3]| {
            got.len() == 3 && got.iter().zip(want).all(|(g, w)| (g - w).abs() < 1e-4)
        };
        let json = reflections_json(&binaural);
        assert!(near(&axes(&json["roomM"]), [4.0, 5.0, 2.7]), "{json}");
        // Grown in proportion until the ceiling stands 3.35 m above ears
        // 1.2 m off the floor: 4.55 m of height, × 1.685 overall.
        assert!(
            near(&axes(&json["roomEffectiveM"]), [6.740741, 8.425926, 4.55]),
            "{json}"
        );
        binaural.unit_scale_m = 1.0;
        binaural.reflections.room_size_m = [8.0, 9.0, 10.0];
        let json = reflections_json(&binaural);
        assert!(
            near(&axes(&json["roomEffectiveM"]), [8.0, 9.0, 10.0]),
            "{json}"
        );
    }
}

#[cfg(test)]
mod hrir_params_tests {
    use super::hrir_params_json;
    use renderer::binaural::{HrirSource, PinnaPreset};

    /// The parametric settings are echoed, so Studio shows what is rendered
    /// and saved instead of its own defaults.
    #[test]
    fn parametric_sources_echo_their_settings() {
        let pinna = hrir_params_json(&HrirSource::Pinna {
            preset: PinnaPreset::Rd,
            d_scale_pct: 110,
            depth_pct: 60,
        });
        assert_eq!(pinna["preset"], "rd");
        assert_eq!(pinna["dScalePct"], 110);
        assert_eq!(pinna["depthPct"], 60);
        let prtf = hrir_params_json(&HrirSource::Prtf {
            freq_scale_pct: 95,
            depth_pct: 40,
        });
        assert_eq!(prtf["freqScalePct"], 95);
        assert_eq!(prtf["depthPct"], 40);
        assert!(hrir_params_json(&HrirSource::SafKemar).is_null());
    }
}

#[cfg(test)]
mod head_pose_tests {
    use super::*;
    use renderer::binaural::{HeadPose, HeadTrackingSource};

    /// The pose in the live-state bundle's `/state/head_pose`.
    fn published(control: &Arc<RendererControl>) -> Vec<f32> {
        build_live_state_bundle(control, false, false)
            .into_iter()
            .find_map(|packet| match packet {
                OscPacket::Message(m) if m.addr == crate::osc_contract::STATE_HEAD_POSE => Some(
                    m.args
                        .into_iter()
                        .filter_map(|a| a.float())
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .expect("the bundle carries the pose")
    }

    /// A pose no feed reports reaches the clients with the state: one a
    /// change of sensor put back to the front, and one set by hand.
    #[test]
    fn a_pose_no_feed_reports_reaches_the_clients_with_the_state() {
        let control = renderer::test_support::fixture_control();
        {
            let mut live = control.live.write();
            live.binaural.tracking.address = Some("/rot".into());
            live.binaural.tracking.smoothing = 0.0;
        }
        {
            let mut live = control.live.write();
            let current = live.binaural.head_pose;
            live.binaural.head_pose = live.binaural.tracking.ingest(
                HeadPose::from_euler_deg(180.0, 0.0, 0.0),
                current,
                std::time::Instant::now(),
            );
        }
        assert_ne!(published(&control), vec![1.0, 0.0, 0.0, 0.0]);
        control.live.write().binaural.tracking.source = HeadTrackingSource::Nx;
        assert_eq!(published(&control), vec![1.0, 0.0, 0.0, 0.0]);
        let by_hand = HeadPose::from_euler_deg(45.0, 0.0, 0.0);
        control.live.write().binaural.set_manual_pose(by_hand);
        assert_eq!(
            published(&control),
            vec![by_hand.w, by_hand.x, by_hand.y, by_hand.z]
        );
    }

    /// The `binaural.tracking` object of `/state/renderer`, as the bundle
    /// carries it.
    fn published_tracking(control: &Arc<RendererControl>) -> serde_json::Value {
        let json = build_live_state_bundle(control, false, false)
            .into_iter()
            .find_map(|packet| match packet {
                OscPacket::Message(m) if m.addr == crate::osc_contract::STATE_RENDERER => {
                    m.args.into_iter().find_map(|a| a.string())
                }
                _ => None,
            })
            .expect("the bundle carries the renderer state");
        let state: serde_json::Value = serde_json::from_str(&json).unwrap();
        state["binaural"]["tracking"].clone()
    }

    /// Revision 12's tracking status reaches the clients: the source in use,
    /// the Sony port, and the helper object, whole, with its null fields
    /// present rather than left out, shown only for the helper it is about.
    #[test]
    fn the_renderer_state_carries_the_tracking_source_port_and_helper() {
        let control = renderer::test_support::fixture_control();
        let helper_off = serde_json::json!({
            "state": "off",
            "device": null,
            "battery": null,
            "message": null,
        });
        let tracking = published_tracking(&control);
        assert_eq!(tracking["source"], "osc");
        assert_eq!(tracking["sonyPort"], renderer::binaural::DEFAULT_SONY_PORT);
        assert_eq!(tracking["helper"], helper_off);

        {
            let mut live = control.live.write();
            live.binaural.tracking.source = HeadTrackingSource::Sony;
            live.binaural.tracking.sony_port = 5000;
        }
        let tracking = published_tracking(&control);
        assert_eq!(tracking["source"], "sony");
        assert_eq!(tracking["sonyPort"], 5000);
        let helper = tracking["helper"].as_object().expect("an object");
        for key in ["device", "battery", "message"] {
            assert_eq!(helper.get(key), Some(&serde_json::Value::Null), "{key}");
        }
        assert_eq!(tracking["helper"], helper_off);

        // A helper's report reaches the clients, whole, while the options
        // call for that very helper: a helper source with the binaural
        // output, at the selection the report is about.
        control.live.write().binaural.output_mode = renderer::live_params::OutputMode::Binaural;
        let (spec, selection) = {
            let live = control.live.read();
            (
                live.binaural
                    .wanted_helper()
                    .expect("sony with the binaural output"),
                live.binaural.tracking.helper_selection,
            )
        };
        let receiving = renderer::binaural::HeadTrackerStatus {
            state: renderer::binaural::HelperState::Receiving,
            device: Some("tracker".into()),
            battery: Some(80.0),
            message: None,
        };
        assert!(control.set_head_tracker_status_about(receiving, spec, selection));
        assert_eq!(
            published_tracking(&control)["helper"],
            serde_json::json!({
                "state": "receiving",
                "device": "tracker",
                "battery": 80.0,
                "message": null,
            })
        );

        // An engine status about no helper ("missing" when the lookup
        // fails) shows under any helper source, its unknown fields null.
        control.set_head_tracker_status(renderer::binaural::HeadTrackerStatus::engine(
            renderer::binaural::HelperState::Missing,
            Some("not found".into()),
        ));
        assert_eq!(
            published_tracking(&control)["helper"],
            serde_json::json!({
                "state": "missing",
                "device": null,
                "battery": null,
                "message": "not found",
            })
        );

        // From the write that leaves the helper on, its report is `off`, and
        // a late report about it is refused.
        let late = renderer::binaural::HeadTrackerStatus::engine(
            renderer::binaural::HelperState::Starting,
            None,
        );
        assert!(control.set_head_tracker_status_about(late.clone(), spec, selection));
        control.live.write().binaural.tracking.source = HeadTrackingSource::Nx;
        let tracking = published_tracking(&control);
        assert_eq!(tracking["source"], "nx");
        assert_eq!(tracking["helper"], helper_off);
        assert!(!control.set_head_tracker_status_about(late, spec, selection));
        assert_eq!(published_tracking(&control)["helper"], helper_off);

        // The speakers want no helper: `off` whatever was reported.
        control.set_head_tracker_status(renderer::binaural::HeadTrackerStatus::engine(
            renderer::binaural::HelperState::Missing,
            None,
        ));
        control.live.write().binaural.output_mode = renderer::live_params::OutputMode::SpeakerArray;
        assert_eq!(published_tracking(&control)["helper"], helper_off);
    }
}
