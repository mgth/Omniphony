//! Applies parsed `OscEvent`s to the live model.
//!
//! This is the state-mutation half of the Tauri host's `handle_event`
//! (`src-tauri/src/osc_listener.rs`), without the webview emits: the native UI
//! reads the model directly, so there is no payload to build and no
//! camelCase re-modelling layer. Events the host only forwards to the UI
//! (head pose, object sizes, overlay, decoded gain tables, schemas) are kept
//! in [`Live`] next to the reused `AppState`.

use std::time::{Duration, Instant};

use crate::model::app_state::Meter;
use crate::model::engine_files::{
    BackendFile, BackendFileError, BackendFileFailure, EngineFile, FileUploadOutcome,
    RECENT_FILE_UPLOADS,
};
use crate::model::live::{Live, MeasurementNoise, ObjectTestPosition, Stage};
use crate::osc::apply::{
    apply_audio_domain_state, apply_input_domain_state, apply_layout_domain_state,
    apply_loudness_domain_state, apply_monitoring_domain_state, apply_profiles_domain_state,
    apply_renderer_domain_state, apply_speakers_domain_state,
};
use crate::osc::parser::OscEvent;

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

/// How long the same control refusal stays one log line.
const CONTROL_ERROR_REPEAT: Duration = Duration::from_secs(10);

fn non_empty(value: String) -> Option<String> {
    if value.trim().is_empty() {
        None
    } else {
        Some(value)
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
            still,
        } => {
            let s = &mut live.app;
            let current_generation = s.current_content_generation;
            let entry = s.sources.entry(id).or_default();
            entry.fixed = Some(fixed);
            entry.label = label;
            entry.kind = kind;
            entry.still = still;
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
        OscEvent::StateMuteStaticObjects { on, hold_ms } => {
            live.app.mute_static_objects = on;
            if let Some(hold_ms) = hold_ms {
                live.app.static_objects_hold_ms = hold_ms;
            }
            live.app.static_objects_confirmed = (on, live.app.static_objects_hold_ms);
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
            if changed {
                // Only parsed here: the file is read when a choice needs it,
                // never under this lock.
                live.engine_shares_files = None;
                live.locality_probe = crate::host::commands::engine_files::locality_probe(&caps);
            }
            live.app.producer_capabilities = Some(caps);
            live.said.capabilities(live.app.engine_contract_revision());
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
            let before = live.app.active_profile.clone();
            let applied = apply_profiles_domain_state(&mut live.app, &value);
            // Another engine, heard before its heartbeat acknowledgement
            // resets the model: what is being edited was the other one's.
            if live.said.profiles(&value) {
                live.test_stops = Default::default();
                live.layout_context_generation = live.layout_context_generation.wrapping_add(1);
            }
            // Another profile is another editing context, and stays one when
            // the first comes back before a frame was drawn in between: its
            // values were loaded again. A repeated announcement is neither.
            if live.app.active_profile != before {
                live.layout_context_generation = live.layout_context_generation.wrapping_add(1);
                // The settings of a parametric HRTF source are the outgoing
                // profile's until the state that follows brings its own: a
                // panel must not take them for the new one's.
                if let Some(binaural) = live.app.binaural.as_mut().and_then(|b| b.as_object_mut()) {
                    binaural.remove("hrirParams");
                }
            }
            let active = &live.app.active_profile;
            if active.is_some() && *active != live.announced_profile {
                if live.announced_profile.is_some() {
                    live.profile_changes += 1;
                }
                live.announced_profile.clone_from(active);
            }
            snapshot_if(applied)
        }
        OscEvent::StateDebugSpeakerGaintableMeta { value } => {
            live.gain_table_transfers.on_meta(&value);
            Change::None
        }
        OscEvent::StateDebugSpeakerGaintableChunk { bytes } => {
            match live.gain_table_transfers.on_chunk(&bytes) {
                Some(table) => {
                    live.gaintable_unavailable = None;
                    live.gain_tables
                        .insert(table.speaker_index(), std::sync::Arc::new(table));
                    Change::Scene
                }
                None => Change::None,
            }
        }
        OscEvent::StateDebugSpeakerGaintableUnavailable { value } => {
            live.gaintable_unavailable = serde_json::from_str(&value).ok();
            Change::Scene
        }
        OscEvent::StateSnapshotComplete => {
            live.app.osc_snapshot_ready = true;
            live.said.snapshot_complete(live.state_sync.is_counted());
            live.state_sync.on_snapshot_complete();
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
            // A refused upload `begin`: its uploader stops on it, whether or
            // not the log line below repeats. A refused chunk or end says
            // nothing more (a `begin` refused is refused first), and may be
            // an earlier attempt's, late: it must not end a newer one.
            if address == crate::osc_contract::CONTROL_FILE_UPLOAD_BEGIN {
                live.upload_refusal_seq += 1;
                if live.upload_refusals.len() >= RECENT_FILE_UPLOADS {
                    live.upload_refusals.pop_front();
                }
                live.upload_refusals
                    .push_back((live.upload_refusal_seq, message.clone()));
            }
            // Issued for a renderer or a profile that is not the current one.
            // It was shown when it was given, so the state is asked for again;
            // and what must not be lost is sent again by its service, which
            // the change wakes even if the log line does not repeat.
            let stale = code == crate::osc_contract::CONTROL_ERROR_STALE_DESTINATION;
            if stale {
                live.said.refused();
                live.state_sync.refetch(live.app.osc_snapshot_ready);
            }
            // In the log rather than a dialog: a control that does nothing is
            // what this replaces, and the log line says which and why.
            let now = Instant::now();
            let repeated = live.last_control_error.as_ref().is_some_and(|(a, c, at)| {
                *a == address && *c == code && now.duration_since(*at) < CONTROL_ERROR_REPEAT
            });
            // A refused "mute static objects" changed nothing: the switch and
            // the hold go back to what the renderer last said.
            let rolled_back = address == crate::osc_contract::CONTROL_MUTE_STATIC_OBJECTS;
            if rolled_back {
                (
                    live.app.mute_static_objects,
                    live.app.static_objects_hold_ms,
                ) = live.app.static_objects_confirmed;
            }
            live.last_control_error = Some((address.clone(), code.clone(), now));
            if repeated {
                return if rolled_back || stale {
                    Change::Scene
                } else {
                    Change::None
                };
            }
            let address = if address.is_empty() {
                "(undecodable)"
            } else {
                address.as_str()
            };
            log::warn!("[osc] control not applied: {address}: {message} ({code})");
            if stale {
                live.push_log(
                    "warn",
                    "control",
                    "a change was not applied: the renderer or its profile changed \
                     before it arrived",
                );
                return Change::Snapshot;
            }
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
        OscEvent::StateFileList { store, json } => {
            let files: Vec<EngineFile> = serde_json::from_str(&json).unwrap_or_default();
            live.engine_files.insert(store, files);
            Change::Snapshot
        }
        OscEvent::StateFileUpload {
            store,
            name,
            status,
            message,
            id,
        } => {
            live.file_upload_seq += 1;
            if live.file_uploads.len() >= RECENT_FILE_UPLOADS {
                live.file_uploads.pop_front();
            }
            live.file_uploads.push_back((
                live.file_upload_seq,
                FileUploadOutcome {
                    store,
                    name,
                    stored: status == "stored",
                    message,
                    id,
                },
            ));
            Change::Snapshot
        }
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
    use crate::model::app_state::AppState;
    use crate::model::layouts::Speaker;
    use crate::model::log_lines::{LOG_ENTRY_LIMIT, LogLevel};
    use crate::osc::parser::{CoordinateFormat, LogEntry, parse_osc_message};
    use crate::osc_contract;
    use rosc::OscType;

    fn live() -> Live {
        Live::new(AppState::new(Vec::new()))
    }

    /// Apply a state message that is one value.
    fn receive(live: &mut Live, address: &str, value: OscType) -> Change {
        let event = parse_osc_message(address, &[value], CoordinateFormat::Cartesian);
        apply_event(live, event.expect("an event"))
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

    /// "Mute static objects" leaves out what the renderer holds as static,
    /// only while it is on.
    #[test]
    fn mute_static_objects_leaves_out_the_still_objects_while_on() {
        use crate::model::app_state::SourcePosition;
        let mut live = live();
        let still = SourcePosition {
            still: true,
            ..SourcePosition::default()
        };
        let moving = SourcePosition::default();
        assert!(!live.muted_as_static(&still), "off");
        live.app.mute_static_objects = true;
        assert!(live.muted_as_static(&still));
        assert!(!live.muted_as_static(&moving));
    }

    /// The switch and the hold the renderer echoes are what a refused
    /// command falls back to: an older engine's `unknown_address`, or a
    /// `not_allowed`, leaves the switch as the renderer has it.
    #[test]
    fn a_refused_mute_static_objects_falls_back_to_the_renderers_word() {
        let mut live = live();
        apply_event(
            &mut live,
            OscEvent::StateMuteStaticObjects {
                on: true,
                hold_ms: Some(1200.0),
            },
        );
        for code in ["unknown_address", "not_allowed", "not_allowed"] {
            // What a command takes at once.
            live.app.mute_static_objects = false;
            live.app.static_objects_hold_ms = 250.0;
            apply_event(
                &mut live,
                OscEvent::StateControlError {
                    address: crate::osc_contract::CONTROL_MUTE_STATIC_OBJECTS.to_string(),
                    code: code.to_string(),
                    message: String::new(),
                },
            );
            assert!(live.app.mute_static_objects, "{code}");
            assert_eq!(live.app.static_objects_hold_ms, 1200.0, "{code}");
        }
    }

    /// A renderer that does not declare an option refuses a write to it, so
    /// the schema decides whether its control is offered: a value in the
    /// snapshot is not enough (an older standalone renderer publishes
    /// `decode_thread` there and still refuses it).
    /// A measurement companion's level noise names its speaker and whether it
    /// skips that speaker's gain; `-1` clears it.
    #[test]
    fn measurement_noise_follows_the_renderer() {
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
        let status = |live: &mut Live, value: &str| {
            let value = OscType::String(value.to_owned());
            receive(live, osc_contract::STATE_RENDER_CONFIG_STATUS, value)
        };
        assert_eq!(l.app.config_refusal(), None);
        status(&mut l, "parse_error");
        assert_eq!(l.app.config_refusal(), Some(ConfigRefusal::ParseError));
        status(&mut l, "loaded");
        assert_eq!(l.app.config_refusal(), None);
        status(&mut l, "newer_schema");
        assert_eq!(l.app.config_refusal(), Some(ConfigRefusal::NewerSchema));
        // A missing file runs on defaults too, but there is nothing to refuse:
        // the first Save creates it.
        status(&mut l, "missing");
        assert_eq!(l.app.config_refusal(), None);
        status(&mut l, "");
        assert_eq!(l.app.config_refusal(), None);
    }

    /// The engine's bridge list: a loaded entry carries its families, a
    /// failed one its error and no families; anything unreadable is no list.
    #[test]
    fn the_bridge_list_is_read_from_its_json() {
        use crate::model::app_state::{RenderBridge, RenderBridges};
        let mut l = live();
        let change = receive(
            &mut l,
            osc_contract::STATE_RENDER_BRIDGES,
            OscType::String(
                r#"{"requested":["/a.so","/b.so"],"bridges":[
                    {"path":"/a.so","families":["dts"]},
                    {"path":"/b.so","error":"does not exist"}]}"#
                    .to_owned(),
            ),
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
        receive(
            &mut l,
            osc_contract::STATE_RENDER_BRIDGES,
            OscType::String("not json".to_owned()),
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
        let bridges = OscType::String(
            r#"{"requested":[],"bridges":[{"path":"/a.so","families":["dts"]}]}"#.to_owned(),
        );
        assert_eq!(
            receive(&mut l, osc_contract::STATE_RENDER_BRIDGES, bridges),
            Change::Snapshot
        );
    }

    #[test]
    fn evaluation_sizes_treat_zero_as_unset_except_the_negative_z_one() {
        let mut l = live();
        receive(
            &mut l,
            osc_contract::STATE_RENDER_EVALUATION_CARTESIAN_X_SIZE,
            OscType::Int(0),
        );
        receive(
            &mut l,
            osc_contract::STATE_RENDER_EVALUATION_CARTESIAN_Y_SIZE,
            OscType::Int(9),
        );
        receive(
            &mut l,
            osc_contract::STATE_RENDER_EVALUATION_CARTESIAN_Z_NEG_SIZE,
            OscType::Int(0),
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
