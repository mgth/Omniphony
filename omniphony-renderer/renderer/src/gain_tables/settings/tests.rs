//! A setting that changes a table has to change its settings: the file is
//! only as safe as that.

use super::{NoSettings, TableSettings, of_plan};
use crate::backend_params::{ParamKind, ParamSpec, ParamValue};
use crate::backend_registry::{BackendRegistry, TopologyBuildPlan};
use crate::live_params::{
    LiveEvaluationMode, LiveParams, PolarEvaluationParams, RendererControl, RoomRatios,
};
use crate::spatial_vbap::{DistanceMetric, DistanceModel, MirrorAxes};
use crate::speaker_layout::{Speaker, SpeakerLayout};
use crate::test_support::fixture_control;

pub(crate) const BACKENDS: [&str; 5] = [
    "vbap",
    "volumetric",
    "barycenter",
    "experimental_distance",
    "hybrid",
];

pub(crate) const ROOM: RoomRatios = RoomRatios {
    ratio: [1.0, 1.6, 0.7],
    rear: 1.3,
    lower: 0.6,
    center_blend: 0.5,
};

/// 7.1.4 with FL above the listener's plane, or the modes of the listener
/// layer would have nothing to move.
pub(crate) fn layout() -> SpeakerLayout {
    let mut layout = SpeakerLayout::preset("7.1.4").expect("7.1.4 preset");
    layout.speakers[0].z = 0.3;
    layout
}

/// A control on `backend`, with object size steps and the distance settings
/// on, so that all of them reach the tables.
pub(crate) fn control(backend: &str) -> std::sync::Arc<RendererControl> {
    let control = fixture_control();
    let mut live = control.live.write();
    live.backend_id = backend.to_string();
    live.evaluation.mode = LiveEvaluationMode::PrecomputedCartesian;
    live.evaluation.object_size_intervals = 1;
    live.evaluation.allow_negative_z = true;
    live.distance_model = DistanceModel::Linear;
    live.use_distance_diffuse = true;
    live.distance_diffuse_threshold = 0.9;
    live.hybrid.external_backend_id = "vbap".into();
    live.hybrid.internal_backend_id = "volumetric".into();
    drop(live);
    control
}

pub(crate) fn plan(
    control: &RendererControl,
    layout: SpeakerLayout,
    room: RoomRatios,
) -> TopologyBuildPlan {
    control
        .prepare_topology_rebuild_for_layout(layout, room)
        .expect("a plan")
}

/// The bits of the tables `plan` samples.
fn tables(plan: &TopologyBuildPlan) -> Vec<Vec<u32>> {
    let topology = plan.build_band_topology_reusing(None).expect("a band");
    let tables = topology.backend.sampled_tables();
    assert!(!tables.is_empty());
    tables
        .iter()
        .map(|table| table.iter().map(|gain| gain.to_bits()).collect())
        .collect()
}

/// The tables and the settings of the plan others are changed from.
struct Before(Vec<Vec<u32>>, TableSettings);

impl Before {
    fn new(plan: &TopologyBuildPlan) -> Self {
        Self(tables(plan), of_plan(plan).expect("settings"))
    }

    /// `after` next to it: equal settings have to mean equal tables. Returns
    /// whether the tables changed.
    fn told_apart(&self, what: &str, after: &TopologyBuildPlan) -> bool {
        let changed = tables(after) != self.0;
        if changed {
            let settings = of_plan(after).unwrap_or_else(|why| panic!("{what}: {why}"));
            assert_ne!(
                settings, self.1,
                "{what} changes the tables and not their settings"
            );
        }
        changed
    }
}

pub(crate) fn param_schema(backend: &str) -> Vec<ParamSpec> {
    let registry = BackendRegistry::builtin();
    registry.get(backend).expect("built in").param_schema()
}

/// Every value worth trying of a parameter besides its default.
fn other_values(spec: &ParamSpec) -> Vec<ParamValue> {
    match &spec.kind {
        ParamKind::Float { min, max, .. } => [*min, *max, 0.5 * (min + max)]
            .map(ParamValue::Float)
            .to_vec(),
        ParamKind::Int { min, max } => [*min, *max].map(ParamValue::Int).to_vec(),
        ParamKind::Bool => [true, false].map(ParamValue::Bool).to_vec(),
        ParamKind::Enum { options } => options
            .iter()
            .map(|option| ParamValue::Text(option.value.clone()))
            .collect(),
        ParamKind::Path | ParamKind::File { .. } => Vec::new(),
    }
}

/// Change every parameter of `tuned` in turn, first on the defaults and then
/// with the modes on that give the others something to do, and return the
/// ones that never changed a table.
fn parameters_that_reach_no_table(backend: &str, tuned: &[&str]) -> Vec<String> {
    let modes = [
        ("out_of_hull_mode", ParamValue::Text("blend".into())),
        ("spread_from_distance", ParamValue::Bool(true)),
    ];
    let mut unseen = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for with_modes in [false, true] {
        let control = control(backend);
        let rest = |spec: &ParamSpec| {
            let mode = modes.iter().find(|(key, _)| with_modes && *key == spec.key);
            mode.map_or(spec.default.clone(), |(_, value)| value.clone())
        };
        for id in tuned {
            for spec in param_schema(id) {
                control.set_backend_param(id, spec.key, rest(&spec));
            }
        }
        let before = Before::new(&plan(&control, layout(), ROOM));
        for id in tuned {
            for spec in param_schema(id) {
                let name = format!("{id}.{}", spec.key);
                for value in other_values(&spec) {
                    let what = format!("{backend}: {name} = {value:?}");
                    control.set_backend_param(id, spec.key, value);
                    if before.told_apart(&what, &plan(&control, layout(), ROOM)) {
                        seen.insert(name.clone());
                    }
                }
                control.set_backend_param(id, spec.key, rest(&spec));
                unseen.push(name);
            }
        }
    }
    unseen.retain(|name| !seen.contains(name));
    unseen.sort();
    unseen.dedup();
    unseen
}

#[test]
fn every_vbap_parameter_is_in_the_settings() {
    let unseen = parameters_that_reach_no_table("vbap", &["vbap"]);
    assert_eq!(unseen, Vec::<String>::new());
}

#[test]
fn every_volumetric_parameter_is_in_the_settings() {
    let unseen = parameters_that_reach_no_table("volumetric", &["volumetric"]);
    assert_eq!(unseen, Vec::<String>::new());
}

#[test]
fn every_parameter_of_the_position_models_is_in_the_settings() {
    for backend in ["barycenter", "experimental_distance"] {
        let unseen = parameters_that_reach_no_table(backend, &[backend]);
        assert_eq!(unseen, Vec::<String>::new());
    }
}

/// A hybrid is tuned by its two backends' parameters.
#[test]
fn every_parameter_of_a_hybrids_legs_is_in_the_settings() {
    let unseen = parameters_that_reach_no_table("hybrid", &["vbap", "volumetric"]);
    // It takes no object size, so there is none to reduce to a spread.
    let sizes = ["vbap", "volumetric"].map(|id| format!("{id}.size_to_spread_mode"));
    assert_eq!(unseen, sizes);
}

type Edit = (&'static str, fn(&mut LiveParams));

/// Each of `edits` to a control on `backend`, prepared by `base`, changes the
/// tables and their settings.
fn assert_edits_told_apart(backend: &str, base: fn(&mut LiveParams), edits: &[Edit]) {
    let based = || {
        let control = control(backend);
        base(&mut control.live.write());
        control
    };
    let before = Before::new(&plan(&based(), layout(), ROOM));
    for (what, edit) in edits {
        let edited = based();
        edit(&mut edited.live.write());
        let after = plan(&edited, layout(), ROOM);
        assert!(
            before.told_apart(what, &after),
            "{what} was to change the tables"
        );
    }
}

#[test]
fn every_live_setting_that_changes_a_table_is_in_its_settings() {
    assert_edits_told_apart(
        "vbap",
        |_| {},
        &[
            ("the size intervals", |live| {
                live.evaluation.object_size_intervals = 2
            }),
            ("the grid's width", |live| {
                live.evaluation.cartesian.x_size += 1
            }),
            ("the grid's depth", |live| {
                live.evaluation.cartesian.y_size += 1
            }),
            ("the grid's height", |live| {
                live.evaluation.cartesian.z_size += 1
            }),
            ("the grid below the floor", |live| {
                live.evaluation.cartesian.z_neg_size += 1
            }),
            ("the evaluation", |live| {
                live.evaluation.mode = LiveEvaluationMode::PrecomputedPolar
            }),
            ("the negative z", |live| {
                live.evaluation.allow_negative_z = false
            }),
            ("the distance model", |live| {
                live.distance_model = DistanceModel::Quadratic
            }),
            ("the distance model's metric", |live| {
                live.distance_model_metric = other(live.distance_model_metric)
            }),
            ("the diffuse", |live| live.use_distance_diffuse = false),
            ("the diffuse threshold", |live| {
                live.distance_diffuse_threshold = 0.4
            }),
            ("the diffuse curve", |live| {
                live.distance_diffuse_curve = 2.5
            }),
            ("the diffuse metric", |live| {
                live.distance_diffuse_metric = other(live.distance_diffuse_metric)
            }),
            ("the diffuse mirror", |live| {
                live.distance_diffuse_mirror_axes = MirrorAxes::ORIGIN
            }),
        ],
    );
}

#[test]
fn every_setting_of_a_polar_grid_is_in_the_settings() {
    assert_edits_told_apart(
        "vbap",
        |live| {
            live.evaluation.mode = LiveEvaluationMode::PrecomputedPolar;
            live.evaluation.polar = PolarEvaluationParams {
                azimuth_values: 9,
                elevation_values: 5,
                distance_res: 2,
                distance_max: 1.5,
            };
        },
        &[
            ("the azimuths", |live| {
                live.evaluation.polar.azimuth_values += 1
            }),
            ("the elevations", |live| {
                live.evaluation.polar.elevation_values += 1
            }),
            ("the distances", |live| {
                live.evaluation.polar.distance_res += 1
            }),
            ("the greatest distance", |live| {
                live.evaluation.polar.distance_max = 1.8
            }),
            ("the negative z", |live| {
                live.evaluation.allow_negative_z = false
            }),
        ],
    );
    // Outside VBAP, which keeps it among its own.
    assert_edits_told_apart(
        "barycenter",
        |live| live.evaluation.mode = LiveEvaluationMode::PrecomputedPolar,
        &[("the negative z", |live| {
            live.evaluation.allow_negative_z = false
        })],
    );
}

#[test]
fn every_setting_of_a_hybrid_is_in_the_settings() {
    assert_edits_told_apart(
        "hybrid",
        |live| live.hybrid.curve = vec![[0.0, 0.1], [0.6, 0.3], [1.0, 0.9]],
        &[
            ("the curve", |live| live.hybrid.curve[1] = [0.6, 0.5]),
            ("the smoothing", |live| {
                live.hybrid.curve_smoothing = 1.0 - live.hybrid.curve_smoothing
            }),
            ("the metric", |live| {
                live.hybrid.metric = other(live.hybrid.metric)
            }),
            ("the outer backend", |live| {
                live.hybrid.external_backend_id = "barycenter".into()
            }),
            ("the inner backend", |live| {
                live.hybrid.internal_backend_id = "barycenter".into()
            }),
        ],
    );
}

/// A band of two loudspeakers is not triangulated and has a model of its own,
/// on the directions the listener layer's mode gives them.
#[test]
fn a_band_of_two_speakers_is_told_apart_by_its_listener_layer() {
    let control = control("vbap");
    let before = Before::new(&plan(&control, pair_layout(), ROOM));
    control.set_backend_param(
        "vbap",
        "listener_layer_mode",
        ParamValue::Text("flatten".into()),
    );
    assert!(before.told_apart("the listener layer", &plan(&control, pair_layout(), ROOM)));
}

/// Two loudspeakers of it, FL and FR.
pub(crate) fn pair_layout() -> SpeakerLayout {
    let mut layout = layout();
    layout.speakers.truncate(2);
    layout
}

fn other(metric: DistanceMetric) -> DistanceMetric {
    match metric {
        DistanceMetric::Spherical => DistanceMetric::Chebyshev,
        DistanceMetric::Chebyshev => DistanceMetric::Spherical,
    }
}

#[test]
fn the_room_and_the_speakers_are_in_the_settings() {
    let control = control("vbap");
    let before = Before::new(&plan(&control, layout(), ROOM));
    let rooms = [
        RoomRatios {
            ratio: [1.0, 1.7, 0.7],
            ..ROOM
        },
        RoomRatios { rear: 1.4, ..ROOM },
        RoomRatios { lower: 0.7, ..ROOM },
        RoomRatios {
            center_blend: 0.4,
            ..ROOM
        },
    ];
    for room in rooms {
        let after = plan(&control, layout(), room);
        assert!(before.told_apart("the room", &after), "{room:?}");
    }
    let moved = {
        let mut moved = layout();
        moved.speakers[0].x += 0.01;
        moved
    };
    let after = plan(&control, moved, ROOM);
    let settings = before.1.differences(&of_plan(&after).unwrap().to_stored());
    assert_eq!(settings.len(), 1, "{settings:?}");
    assert!(settings[0].name.starts_with("speaker 1"), "{settings:?}");
}

/// What the layout says of a speaker besides its cartesian coordinates.
#[test]
fn every_word_on_a_speaker_that_changes_a_table_is_in_the_settings() {
    let control = control("vbap");
    // Which speakers it moves is told by their names.
    control.set_backend_param(
        "vbap",
        "listener_layer_mode",
        ParamValue::Text("flatten".into()),
    );
    let polar = || {
        let mut layout = layout();
        layout.speakers[1] = Speaker::new("FR", 40.0, 5.0);
        layout
    };
    let before = Before::new(&plan(&control, polar(), ROOM));
    type Edit = (&'static str, fn(&mut Speaker));
    let edits: [Edit; 3] = [
        ("the name", |speaker| speaker.name = "TFR".into()),
        ("the azimuth", |speaker| speaker.azimuth = 50.0),
        ("the spatialization", |speaker| speaker.spatialize = false),
    ];
    for (what, edit) in edits {
        let mut layout = polar();
        edit(&mut layout.speakers[1]);
        let after = plan(&control, layout, ROOM);
        assert!(before.told_apart(what, &after), "{what} was to change them");
    }
}

/// What a table does not hold is not a reason to refuse it.
#[test]
fn what_is_applied_after_the_tables_is_not_in_the_settings() {
    let control = control("vbap");
    let before = plan(&control, layout(), ROOM);
    control.live.write().evaluation.position_interpolation ^= true;
    let mut trimmed = layout();
    trimmed.speakers[0].gain_db = -3.0;
    trimmed.speakers[1].delay_ms = 2.0;
    let after = plan(&control, trimmed, ROOM);
    assert_eq!(of_plan(&before), of_plan(&after));
    assert_eq!(tables(&before), tables(&after));
}

#[test]
fn a_realtime_evaluation_has_no_table_to_describe() {
    let control = control("vbap");
    control.live.write().evaluation.mode = LiveEvaluationMode::Realtime;
    let plan = plan(&control, layout(), ROOM);
    assert_eq!(of_plan(&plan), Err(NoSettings::Realtime));
}
