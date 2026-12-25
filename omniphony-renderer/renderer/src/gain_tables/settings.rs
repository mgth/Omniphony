//! The settings a band's gain table is sampled with, read off the plan that
//! samples it.
//!
//! The structs are taken apart field by field, with no `..`: a setting added
//! to one of them does not compile until it is given a line here or said to
//! shape no gain. The parameter structs of the backends are written whole
//! (`Debug`), so theirs cannot be forgotten either.

use super::{TableSettings, join};
use crate::backend_registry::{
    BackendBuildPlan, BarycenterBuildPlan, DegenerateVbapBuildPlan, ExperimentalDistanceBuildPlan,
    HybridBuildPlan, TopologyBuildPlan, VbapTopologyBuildPlan, VolumetricBuildPlan,
};
use crate::live_params::LiveEvaluationMode;
use crate::render_backend::{
    CartesianEvaluationConfig, EvaluationBuildConfig, PolarEvaluationConfig, RenderRequest,
};
use crate::spatial_vbap::ListenerLayer;
use crate::speaker_layout::{Speaker, SpeakerLayout};

/// Why a plan's table cannot be told from another one by its settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoSettings {
    /// Nothing is sampled: the evaluation is realtime.
    Realtime,
    /// The backend comes from outside this crate (a script, a contributor's):
    /// what it computes is not described by the settings the renderer holds.
    ForeignBackend(&'static str),
}

impl std::fmt::Display for NoSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Realtime => write!(f, "the evaluation mode is realtime, which samples no table"),
            Self::ForeignBackend(id) => write!(
                f,
                "the '{id}' backend is not one of the renderer's own, and its settings do not \
                 say what it computes"
            ),
        }
    }
}

/// The panner of this build: the optional SAF one computes other gains.
const VBAP: &str = if cfg!(feature = "saf_vbap") {
    "vbap (SAF)"
} else {
    "vbap"
};

/// The settings `plan` samples its table with.
pub(crate) fn of_plan(plan: &TopologyBuildPlan) -> Result<TableSettings, NoSettings> {
    let TopologyBuildPlan {
        layout,
        backend_id,
        backend_build,
        evaluation_mode,
        evaluation_build_config,
        // When and for whom the plan was made; the grid itself is in the
        // evaluation config, and the room in its request template.
        geometry_generation: _,
        brir_layout: _,
        room: _,
        measured_room: _,
        grid: _,
        grid_generation: _,
        table_recorder: _,
        table_file: _,
    } = plan;
    let mut settings = TableSettings::default();
    evaluation(&mut settings, *evaluation_mode, evaluation_build_config)?;
    settings.push("backend", backend_id);
    backend(&mut settings, "", backend_build)?;
    speakers(&mut settings, layout);
    Ok(settings)
}

fn evaluation(
    settings: &mut TableSettings,
    mode: LiveEvaluationMode,
    config: &EvaluationBuildConfig,
) -> Result<(), NoSettings> {
    let EvaluationBuildConfig {
        request_template,
        // Read when the table is, not baked in it.
        position_interpolation: _,
        object_size_mode: _,
        cartesian,
        polar,
        distance_model_metric,
        distance_diffuse_metric,
        object_size_intervals,
    } = config;
    settings.push("evaluation", mode.as_str());
    match mode {
        LiveEvaluationMode::PrecomputedCartesian => {
            let CartesianEvaluationConfig {
                x_size,
                y_size,
                z_size,
                z_neg_size,
            } = cartesian;
            settings.push(
                "grid (x y z, z below the floor)",
                format!("{x_size} {y_size} {z_size} {z_neg_size}"),
            );
        }
        LiveEvaluationMode::PrecomputedPolar => {
            let PolarEvaluationConfig {
                azimuth_values,
                elevation_values,
                distance_values,
                distance_max,
                allow_negative_z,
            } = polar;
            settings.push(
                "grid (azimuths elevations distances)",
                format!("{azimuth_values} {elevation_values} {distance_values}"),
            );
            settings.push("grid distance", distance_max);
            settings.push("grid below the floor", allow_negative_z);
        }
        LiveEvaluationMode::Realtime | LiveEvaluationMode::Auto => {
            return Err(NoSettings::Realtime);
        }
    }
    settings.push("object size intervals", object_size_intervals);
    let RenderRequest {
        // Each cell sets its own position.
        adm_position: _,
        event_size,
        room_ratio,
        room_ratio_rear,
        room_ratio_lower,
        room_ratio_center_blend,
        use_distance_diffuse,
        distance_diffuse_threshold,
        distance_diffuse_curve,
        diffuse_mirror_axes,
        distance_model,
    } = request_template;
    settings.push("object size", join(event_size));
    settings.push("room ratio", join(room_ratio));
    settings.push("room ratio rear", room_ratio_rear);
    settings.push("room ratio lower", room_ratio_lower);
    settings.push("room ratio centre blend", room_ratio_center_blend);
    settings.push("distance model", distance_model);
    settings.push("distance model metric", distance_model_metric.as_str());
    settings.push("distance diffuse", use_distance_diffuse);
    settings.push("distance diffuse threshold", distance_diffuse_threshold);
    settings.push("distance diffuse curve", distance_diffuse_curve);
    settings.push("distance diffuse mirror axes", diffuse_mirror_axes);
    settings.push("distance diffuse metric", distance_diffuse_metric.as_str());
    Ok(())
}

/// The backend's own settings, under `prefix` when it is one of a hybrid's.
/// What a plan derives from the layout and the room (directions, radii, the
/// listener layer's members) is not repeated: both have their lines.
fn backend(
    settings: &mut TableSettings,
    prefix: &str,
    plan: &BackendBuildPlan,
) -> Result<(), NoSettings> {
    let mut push = |name: &str, value: String| settings.push(format!("{prefix}{name}"), value);
    match plan {
        BackendBuildPlan::Vbap(plan) => {
            push("model", VBAP.into());
            vbap(&mut push, plan);
        }
        BackendBuildPlan::Degenerate(plan) => {
            let DegenerateVbapBuildPlan {
                positions: _,
                listener_layer_mode,
                omni: _,
            } = plan;
            push("model", "vbap without triangles".into());
            push("listener layer", format!("{listener_layer_mode:?}"));
        }
        BackendBuildPlan::Volumetric(plan) => {
            let VolumetricBuildPlan {
                vbap: panner,
                speaker_radii: _,
                params,
            } = plan;
            push("model", "volumetric".into());
            push("panner", VBAP.into());
            push("volumetric", format!("{params:?}"));
            vbap(&mut push, panner);
        }
        BackendBuildPlan::Barycenter(plan) => {
            let BarycenterBuildPlan {
                speaker_positions: _,
                params,
            } = plan;
            push("model", "barycenter".into());
            push("barycenter", format!("{params:?}"));
        }
        BackendBuildPlan::ExperimentalDistance(plan) => {
            let ExperimentalDistanceBuildPlan {
                speaker_positions: _,
                params,
            } = plan;
            push("model", "experimental distance".into());
            push("experimental distance", format!("{params:?}"));
        }
        BackendBuildPlan::Hybrid(plan) => {
            let HybridBuildPlan {
                external,
                internal,
                curve,
                curve_smoothing,
                metric,
            } = plan;
            push("model", "hybrid".into());
            push("hybrid curve", join(&curve.concat()));
            push("hybrid curve smoothing", curve_smoothing.to_string());
            push("hybrid metric", metric.as_str().into());
            backend(settings, &format!("{prefix}external "), external)?;
            backend(settings, &format!("{prefix}internal "), internal)?;
        }
        BackendBuildPlan::Dynamic(plan) => return Err(NoSettings::ForeignBackend(plan.id())),
    }
    Ok(())
}

fn vbap(push: &mut impl FnMut(&str, String), plan: &VbapTopologyBuildPlan) {
    let VbapTopologyBuildPlan {
        layout: _,
        positions: _,
        // Of the days the panner held a table: it reads none of them.
        azimuth_resolution: _,
        elevation_resolution: _,
        distance_res: _,
        distance_max: _,
        allow_negative_z,
        spread,
        out_of_hull_mode,
        listener_layer: ListenerLayer { mode, members: _ },
    } = plan;
    push("below the floor", allow_negative_z.to_string());
    push("spread", format!("{spread:?}"));
    push("out of hull", format!("{out_of_hull_mode:?}"));
    push("listener layer", format!("{mode:?}"));
}

fn speakers(settings: &mut TableSettings, layout: &SpeakerLayout) {
    let SpeakerLayout {
        // Metres per unit: the room's ratios already carry it.
        radius_m: _,
        speakers,
    } = layout;
    settings.push("speakers", speakers.len());
    for (index, speaker) in speakers.iter().enumerate() {
        let Speaker {
            // The name says whether a channel is on the listener layer.
            name,
            azimuth,
            elevation,
            distance,
            coord_mode,
            x,
            y,
            z,
            spatialize,
            // Applied to the band's output, or already in which band this is.
            gain_db: _,
            delay_ms: _,
            freq_low: _,
            freq_high: _,
            correction_filter: _,
        } = speaker;
        let line = |what: &str| format!("speaker {} {what}", index + 1);
        settings.push(line("name"), name);
        settings.push(line("coordinates"), coord_mode.to_lowercase());
        settings.push(line("spatialized"), spatialize);
        settings.push_coordinates(line("x y z"), &[*x, *y, *z]);
        // A cartesian speaker's angles are derived from the above.
        if !coord_mode.eq_ignore_ascii_case("cartesian") {
            settings.push(
                line("azimuth elevation distance"),
                join(&[*azimuth, *elevation, *distance]),
            );
        }
    }
}

#[cfg(test)]
pub(super) mod tests;
