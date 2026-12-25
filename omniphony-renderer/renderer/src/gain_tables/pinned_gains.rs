//! What the built-in gain models compute, pinned for the revision a gain
//! table file is made under ([`GAIN_MODEL_REVISION`]).

use super::GAIN_MODEL_REVISION;
use super::settings::tests::{BACKENDS, ROOM, control, layout, pair_layout, param_schema, plan};
use crate::backend_params::{ParamKind, ParamValue};
use crate::live_params::{
    CartesianEvaluationParams, LiveEvaluationMode, PolarEvaluationParams, RendererControl,
};
use crate::spatial_vbap::{DistanceMetric, DistanceModel, MirrorAxes};
use crate::speaker_layout::SpeakerLayout;

/// The tables of `layout` on a small grid, with `edit` made to the control.
fn gains(backend: &str, layout: SpeakerLayout, edit: impl Fn(&RendererControl)) -> Vec<f32> {
    let control = control(backend);
    {
        let evaluation = &mut control.live.write().evaluation;
        evaluation.cartesian = CartesianEvaluationParams {
            x_size: 3,
            y_size: 4,
            z_size: 2,
            z_neg_size: 1,
        };
        evaluation.polar = PolarEvaluationParams {
            azimuth_values: 7,
            elevation_values: 4,
            distance_res: 2,
            distance_max: 1.5,
        };
    }
    edit(&control);
    let topology = plan(&control, layout, ROOM)
        .build_band_topology_reusing(None)
        .expect("a band");
    topology.backend.sampled_tables().concat()
}

/// The modes of `backend`: each value of its switches and choices but the one
/// it starts on.
fn modes(backend: &str) -> Vec<(&'static str, ParamValue)> {
    let mut modes = Vec::new();
    for spec in param_schema(backend) {
        let values = match &spec.kind {
            ParamKind::Bool => vec![ParamValue::Bool(true), ParamValue::Bool(false)],
            ParamKind::Enum { options } => options
                .iter()
                .map(|option| ParamValue::Text(option.value.clone()))
                .collect(),
            _ => Vec::new(),
        };
        let others = values.into_iter().filter(|value| *value != spec.default);
        modes.extend(others.map(|value| (spec.key, value)));
    }
    modes
}

/// A file holds gains computed by the build that wrote it. This one failing
/// is the sign that files from before the change no longer hold what the
/// renderer computes: raise [`GAIN_MODEL_REVISION`], which refuses them, and
/// make the golden of the new revision in place of the old one.
#[test]
fn a_change_of_the_gains_comes_with_a_revision() {
    let mut all = Vec::new();
    for backend in BACKENDS {
        for mode in [
            LiveEvaluationMode::PrecomputedCartesian,
            LiveEvaluationMode::PrecomputedPolar,
        ] {
            all.extend(gains(backend, layout(), |control| {
                control.live.write().evaluation.mode = mode;
            }));
        }
        for (key, value) in modes(backend) {
            all.extend(gains(backend, layout(), |control| {
                control.set_backend_param(backend, key, value.clone());
            }));
        }
    }
    for model in [
        DistanceModel::None,
        DistanceModel::Quadratic,
        DistanceModel::InverseSquare,
    ] {
        all.extend(gains("vbap", layout(), |control| {
            let mut live = control.live.write();
            live.distance_model = model;
            live.distance_model_metric = DistanceMetric::Chebyshev;
            live.distance_diffuse_metric = DistanceMetric::Chebyshev;
            live.distance_diffuse_mirror_axes = MirrorAxes::ORIGIN;
        }));
    }
    // The model of the bands too small to triangulate, with and without a
    // loudspeaker at the listener.
    let at_the_listener = || {
        let mut layout = pair_layout();
        let mut centre = layout.speakers[0].clone();
        centre.name = "LFE".into();
        centre.coord_mode = "cartesian".into();
        (centre.x, centre.y, centre.z) = (0.0, 0.0, 0.0);
        layout.speakers[1] = centre;
        layout
    };
    for layout in [pair_layout(), at_the_listener()] {
        all.extend(gains("vbap", layout, |_| {}));
    }
    println!(
        "The gains of a built-in backend changed. Raise GAIN_MODEL_REVISION, so that gain table \
         files made before are refused, then make the golden of the new revision and delete the \
         one of revision {GAIN_MODEL_REVISION}."
    );
    dsp_fixtures::golden::assert_matches_golden_with_gate(
        &format!("gain_models_r{GAIN_MODEL_REVISION}"),
        &all,
        1,
        -100.0,
    );
}
