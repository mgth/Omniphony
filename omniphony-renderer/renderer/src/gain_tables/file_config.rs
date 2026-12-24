//! The rendering config a gain table file carries beside its tables: the
//! settings that make them, for a renderer to run on.
//!
//! What is carried is a list, of the keys that say how the room is rendered. A
//! key off the list is neither written into a file nor taken from one: a file
//! can be handed to someone else, and cannot open a port or name a path.

use crate::backend_registry::BackendRegistry;
use crate::config::RenderConfig;
use crate::evaluation_grid::EvaluationGrid;
use crate::live_params::{LiveEvaluationMode, RoomRatios, evaluation_build_config_from_live};
use crate::options::{DeclaredOptionsConfig, construction_live_params};
use crate::render_backend::{EvaluationBuildConfig, MAX_EVALUATION_TABLE_BYTES};
use anyhow::{Context, Result, bail, ensure};
use bridge_api::{RVbapCartesianDefaults, RVbapTableMode};
use serde_json::Value;

/// Keys that only mean something together: they come from the file, or are the
/// device's own, as one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    Layout,
    Room,
    Crossover,
    Distance,
    Backend,
    Grid,
}

macro_rules! classify {
    (
        carried { $($group:ident { $($field:ident)* ; $($option:ident)* })* }
        own { $($own_field:ident)* ; $($own_option:ident)* }
    ) => {
        impl Group {
            pub const ALL: &'static [Self] = &[$(Self::$group),*];

            fn keys(self) -> &'static [&'static str] {
                match self {
                    $(Self::$group => &[
                        $(stringify!($field),)*
                        $(stringify!($option),)*
                    ],)*
                }
            }

            /// Give `to` the keys of this group as `from` has them, the absent
            /// ones absent.
            fn copy(self, from: &RenderConfig, to: &mut RenderConfig) {
                match self {
                    $(Self::$group => {
                        $(to.$field = from.$field.clone();)*
                        $(to.options.$option = from.options.$option.clone();)*
                    })*
                }
            }
        }

        /// A new key does not compile until it is listed: carried by a file if
        /// it says how the room is rendered, the device's own otherwise.
        #[allow(dead_code)]
        fn every_key_is_classified(render: RenderConfig) {
            let RenderConfig {
                $($($field: _,)*)*
                $($own_field: _,)*
                options: DeclaredOptionsConfig {
                    $($($option: _,)*)*
                    $($own_option: _,)*
                },
                extra: _,
            } = render;
        }
    };
}

classify! {
    carried {
        // `speaker_layout`, a path, is only here to give way to the layout of
        // the file: see `CARRIED_AS_ABSENT`.
        Layout { current_layout speaker_layout ; }
        Room {
            room_width_m room_front_m room_rear_m room_height_m room_lower_m room_scale_m
            room_ratio room_ratio_rear room_ratio_lower room_ratio_center_blend ;
        }
        Crossover { ; crossover_type crossover_fir_transition_ratio }
        Distance {
            vbap_distance_model distance_model_metric distance_diffuse distance_diffuse_threshold
            distance_diffuse_curve distance_diffuse_metric distance_diffuse_mirror_axes ;
        }
        Backend {
            render_backend backend_params hybrid_external_backend hybrid_internal_backend
            hybrid_curve hybrid_curve_smoothing hybrid_metric
            // From before `backend_params`: a save writes them there.
            spread_from_distance spread_distance_range spread_distance_curve vbap_spread_min
            vbap_spread_max size_to_spread_mode barycenter_localize
            experimental_distance_distance_floor experimental_distance_min_active_speakers
            experimental_distance_max_active_speakers experimental_distance_position_error_floor
            experimental_distance_position_error_nearest_scale
            experimental_distance_position_error_span_scale ;
        }
        Grid {
            evaluation_grid render_evaluation_mode render_evaluation_position_interpolation
            evaluation_cartesian_x_size evaluation_cartesian_y_size evaluation_cartesian_z_size
            evaluation_cartesian_z_neg_size evaluation_object_size_intervals vbap_allow_negative_z
            vbap_azimuth_resolution vbap_elevation_resolution vbap_distance_res vbap_distance_max ;
        }
    }
    own {
        // Input, output, clocks and the machine.
        input_mode input_pipe live_input output_backend output_file output_file_format
        presentation bridge_path bridge_paths continuous output_device latency_target
        output_sample_rate loop_bandwidth_hz realign_threshold_ms source_clock
        enable_adaptive_resampling adaptive_resampling_enable_far_mode
        adaptive_resampling_force_silence_in_far_mode
        adaptive_resampling_hard_recover_high_in_far_mode
        adaptive_resampling_hard_recover_low_in_far_mode
        adaptive_resampling_far_mode_return_fade_in_ms adaptive_resampling_kp_near
        adaptive_resampling_ki adaptive_resampling_integral_discharge_ratio
        adaptive_resampling_max_adjust adaptive_resampling_update_interval_callbacks
        adaptive_resampling_high_recover_entry_margin_ms
        adaptive_resampling_low_recover_settle_stable_ms
        adaptive_resampling_low_recover_entry_margin_ms
        adaptive_resampling_low_recover_exit_margin_ms
        adaptive_resampling_low_recover_settle_margin_ms
        adaptive_resampling_low_recover_refill_delta_alpha
        adaptive_resampling_control_smoothing_cutoff_hz
        adaptive_resampling_control_smoothing_order adaptive_resampling_use_pre_bridge_clock
        adaptive_resampling_use_output_pacing adaptive_resampling_disable_backpressure
        // The network.
        osc osc_metering osc_rx_port osc_host osc_bind osc_port remote_control_port
        remote_control_bind meter_rate diag_rate
        // The file itself.
        vbap_table
        // What is played and how loud, not how the room is rendered.
        master_gain bed_conform channel_render_mode object_generator_params generator_params
        phantom_enabled phantom_params phantom_extract_params virtual_bed placement
        // Headphones, with paths of their own.
        binaural
        // Read by nothing that renders.
        enable_vbap vbap_spread ;
        surround_placement synthetic_objects_enabled decode_thread output_channel_mapping
        object_generator_id phantom_extract_mode auto_gain auto_gain_ceiling_db use_loudness
        ramp_mode sample_ramp_stride drc_mode drc_weight output_correction dialogue_gain_db
        binaural_lfe_gain_db
    }
}

/// The key of a carried group that no file holds.
const CARRIED_AS_ABSENT: &str = "speaker_layout";

/// The section of a file for `render`, a config as a Save writes it.
pub(super) fn to_value(render: &RenderConfig) -> Result<Value> {
    let mut carried = Box::<RenderConfig>::default();
    for group in Group::ALL {
        group.copy(render, &mut carried);
    }
    carried.speaker_layout = None;
    ensure!(carried.current_layout.is_some(), "the config has no layout");
    drop_filters(&mut carried);
    keep_declared_params(&mut carried);
    let section = serde_json::to_value(&*carried)?;
    // As a renderer that is to run on it reads it.
    from_value(&section)?;
    Ok(section)
}

/// Read a section back: the config it makes, and the keys that no file may
/// give, which are left out. Its values are no more trusted than those of a
/// `config.yaml`: they have the same types here, and the same bounds where the
/// renderer reads them.
fn from_value(section: &Value) -> Result<(Box<RenderConfig>, Vec<String>)> {
    let section = section
        .as_object()
        .context("its config is not a list of settings")?;
    let carried = |key: &str| {
        key != CARRIED_AS_ABSENT && Group::ALL.iter().any(|group| group.keys().contains(&key))
    };
    let (kept, ignored): (serde_json::Map<_, _>, serde_json::Map<_, _>) = section
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .partition(|(key, _)| carried(key));
    let mut render: Box<RenderConfig> =
        serde_json::from_value(Value::Object(kept)).context("its config cannot be read")?;
    // Where a value this build has no name for was put aside.
    if let Some((key, _)) = render.extra.iter().next() {
        bail!("its config has a {key:?} this build does not know");
    }
    render
        .current_layout
        .as_ref()
        .context("its config has no speaker layout")?
        .validate()?;
    let builtin = BackendRegistry::builtin();
    for backend in [
        &render.render_backend,
        &render.hybrid_external_backend,
        &render.hybrid_internal_backend,
    ]
    .into_iter()
    .flatten()
    {
        ensure!(
            builtin.get(backend).is_some(),
            "its config asks for a '{}' backend, which is not one of the renderer's own",
            super::shown(backend)
        );
    }
    check_size(&render)?;
    keep_declared_params(&mut render);
    Ok((render, ignored.into_iter().map(|(key, _)| key).collect()))
}

/// A correction filter is a file of the device, for the speaker it has there.
fn drop_filters(render: &mut RenderConfig) {
    for speaker in render
        .current_layout
        .iter_mut()
        .flat_map(|l| &mut l.speakers)
    {
        speaker.correction_filter = None;
    }
}

/// Only the parameters the renderer's own backends declare: those of a script
/// name files.
fn keep_declared_params(render: &mut RenderConfig) {
    let listings = BackendRegistry::builtin().listings();
    render.backend_params.retain(|id, params| {
        let listing = listings.iter().find(|listing| listing.id == id);
        params.retain(|key, value| {
            listing
                .and_then(|listing| listing.spec(key))
                .is_some_and(|spec| spec.coerce(value).is_some())
        });
        !params.is_empty()
    });
}

/// Most speakers in the layout of a file, far above any room: the panners'
/// cost grows much faster than their number.
const MAX_SPEAKERS: usize = 256;

/// Refuse a config whose tables, those of all its crossover bands together, are
/// over the budget of one build, before a renderer is built on it: a player then
/// still has its own to go on with.
///
/// The grid is read by what a renderer is built with
/// ([`construction_live_params`]), so a key the section leaves out counts as
/// what the build puts there.
fn check_size(render: &RenderConfig) -> Result<()> {
    let layout = render.current_layout.as_ref();
    let layout = layout.context("its config has no speaker layout")?;
    let speakers = layout.speakers.len();
    ensure!(
        speakers <= MAX_SPEAKERS,
        "its config has {speakers} speakers, over the {MAX_SPEAKERS} a file may have"
    );
    let bands: Vec<usize> = crate::crossover::compute_bands(layout)
        .iter()
        .map(|band| band.speaker_indices.len())
        .collect();
    // The bridge says which grid where the section does not.
    for preferred in [RVbapTableMode::Cartesian, RVbapTableMode::Polar] {
        let hint = EvaluationGrid::from_hint(RVbapCartesianDefaults::BALANCED, preferred);
        let live = construction_live_params(layout, render, hint);
        let config = evaluation_build_config_from_live(
            &live,
            RoomRatios::of_live(&live),
            live.evaluation.allow_negative_z,
        );
        let (grid, cells) = match live.evaluation.mode {
            LiveEvaluationMode::Realtime => continue,
            LiveEvaluationMode::PrecomputedPolar => ("polar", config.polar.cells()),
            LiveEvaluationMode::PrecomputedCartesian | LiveEvaluationMode::Auto => {
                ("cartesian", config.cartesian.cells())
            }
        };
        let gains = gains_per_cell(&bands, speakers, size_steps(render, &config));
        let bytes = cells
            .into_iter()
            .chain([gains, size_of::<f32>()])
            .try_fold(1usize, usize::checked_mul);
        ensure!(
            bytes.is_some_and(|bytes| bytes <= MAX_EVALUATION_TABLE_BYTES),
            "its config is over the {} MiB budget of gain tables: the {grid} grid {cells:?} with \
             {gains} gains in each cell, for {speakers} speakers in {} band(s)",
            MAX_EVALUATION_TABLE_BYTES >> 20,
            bands.len()
        );
    }
    Ok(())
}

/// Tables per band that has a panner: one per object size for the models that
/// honour it, which are VBAP and the one that wraps it.
fn size_steps(render: &RenderConfig, config: &EvaluationBuildConfig) -> usize {
    match render.render_backend.as_deref() {
        None | Some("vbap" | "volumetric") => config.object_size_intervals.saturating_add(1),
        _ => 1,
    }
}

/// The gains a cell of the grid holds over all the tables of a build, each of
/// `bands` given by its number of speakers: those of the bands, each on its own
/// speakers, or those of the table the bands are merged into, which has every
/// speaker in every band and is only made where no band has size steps or is
/// empty.
///
/// A band of one or two speakers is panned without triangulation, by a model
/// that has no object size.
fn gains_per_cell(bands: &[usize], speakers: usize, size_steps: usize) -> usize {
    let steps = |&band: &usize| if band < 3 { 1 } else { size_steps };
    let own = bands.iter().fold(0usize, |sum, band| {
        sum.saturating_add(band.saturating_mul(steps(band)))
    });
    let merged = bands.iter().all(|band| *band > 0 && steps(band) == 1);
    own.max(if merged { bands.len() * speakers } else { 0 })
}

#[cfg(test)]
mod tests;
