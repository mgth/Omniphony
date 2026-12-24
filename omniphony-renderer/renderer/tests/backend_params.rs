//! The built-in render backends' parameters, pinned: what each one publishes
//! (key, label, bounds, default, help) and what a value in the parameter bag
//! resolves to when the backend is built, out-of-range, non-finite and
//! mistyped values included, as it stands and converted to the declared type.
//!
//! The recorded files are the behaviour, not a wish: some parameters clamp to
//! the bounds they publish and some do not, and a config on disk may hold any
//! of it. A change here is a change to what a stored config renders. When it is
//! intended, record it with
//! `OMNIPHONY_BLESS_BACKEND_PARAMS=1 cargo test -p renderer --test backend_params`
//! and say so in the pull request.

use std::collections::HashMap;
use std::fmt::Write as _;

use renderer::backend_params::ParamValue;
use renderer::backend_registry::{
    BackendBuildCtx, BackendBuildPlan, BackendRegistry, VbapTopologyBuildPlan,
};
use renderer::live_params::{
    BackendRebuildParams, LiveParams, PreferredEvaluationMode, RoomRatios, VbapModelRebuildParams,
};
use renderer::render_backend::SizeToSpreadMode;
use renderer::speaker_layout::SpeakerLayout;

type Bag = Vec<(&'static str, ParamValue)>;

/// Compare `actual` with the recorded `file`, or record it when asked to.
fn assert_recorded(file: &str, actual: &str) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/backend_params")
        .join(file);
    if std::env::var_os("OMNIPHONY_BLESS_BACKEND_PARAMS").is_some() {
        std::fs::write(&path, actual).expect("record the file");
        return;
    }
    let recorded = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        // A Windows checkout may have converted the line ends.
        .replace("\r\n", "\n");
    for (number, (was, is)) in recorded.lines().zip(actual.lines()).enumerate() {
        assert_eq!(was, is, "{file} line {} (recorded, now)", number + 1);
    }
    assert_eq!(
        recorded.lines().count(),
        actual.lines().count(),
        "{file} has lines the backends no longer give, or lacks new ones"
    );
}

/// The live values a missing spread key falls back on, none of them the
/// published default, so the two cannot be taken for one another.
fn live_with_its_own_spread() -> LiveParams {
    LiveParams {
        spread_min: 0.125,
        spread_max: 0.875,
        spread_from_distance: true,
        spread_distance_range: 1.75,
        spread_distance_curve: 2.25,
        size_to_spread_mode: SizeToSpreadMode::Mean,
        ..LiveParams::default()
    }
}

fn build_plan(backend: &str, live: &LiveParams, bag: &Bag) -> BackendBuildPlan {
    let registry = BackendRegistry::builtin();
    let layout = SpeakerLayout::preset_7_1_4().expect("the preset layout");
    let backend_params = HashMap::from([(
        backend.to_string(),
        bag.iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect::<HashMap<_, _>>(),
    )]);
    let ctx = BackendBuildCtx {
        layout: &layout,
        live,
        room: RoomRatios::UNIT,
        backend_rebuild_params: Some(BackendRebuildParams {
            backend_id: "vbap",
            preferred_evaluation_mode: PreferredEvaluationMode::PrecomputedCartesian,
            allow_negative_z: true,
            vbap: Some(VbapModelRebuildParams {
                az_res_deg: 5,
                el_res_deg: 5,
                spread_resolution: 0.25,
                distance_max: 1.0,
                allow_negative_z: true,
            }),
        }),
        registry: &registry,
        backend_params: &backend_params,
    };
    registry
        .get(backend)
        .expect("a built-in backend")
        .build_plan(&ctx)
        .expect("a plan")
}

/// What `key` resolved to in a VBAP plan.
fn vbap_value(plan: &VbapTopologyBuildPlan, key: &str) -> Option<String> {
    let spread = plan.spread_params();
    Some(match key {
        "spread_min" => format!("{:?}", spread.spread_min),
        "spread_max" => format!("{:?}", spread.spread_max),
        "spread_from_distance" => format!("{:?}", spread.spread_from_distance),
        "spread_distance_range" => format!("{:?}", spread.spread_distance_range),
        "spread_distance_curve" => format!("{:?}", spread.spread_distance_curve),
        "size_to_spread_mode" => format!("{:?}", spread.size_to_spread_mode),
        // The sharpness is part of the mode, and only of the face blend.
        "out_of_hull_mode" | "fold_blend_power" => format!("{:?}", plan.out_of_hull_mode),
        "listener_layer_mode" => format!("{:?}", plan.listener_layer.mode),
        _ => return None,
    })
}

/// What `key` resolved to in the plan of a backend built with `bag`. A
/// parameter this does not know fails the test: add it here when declaring it.
fn resolved(backend: &str, live: &LiveParams, bag: &Bag, key: &str) -> String {
    let value = match &build_plan(backend, live, bag) {
        BackendBuildPlan::Vbap(plan) => vbap_value(plan, key),
        BackendBuildPlan::Volumetric(plan) => match key {
            "central" => Some(format!("{:?}", plan.params.central)),
            "depth_curve" => Some(format!("{:?}", plan.params.depth_curve)),
            _ => vbap_value(&plan.vbap, key),
        },
        BackendBuildPlan::Barycenter(plan) => {
            (key == "localize").then(|| format!("{:?}", plan.localize))
        }
        BackendBuildPlan::ExperimentalDistance(plan) => match key {
            "distance_floor" => Some(format!("{:?}", plan.params.distance_floor)),
            "min_active_speakers" => Some(format!("{:?}", plan.params.min_active_speakers)),
            "max_active_speakers" => Some(format!("{:?}", plan.params.max_active_speakers)),
            "position_error_floor" => Some(format!("{:?}", plan.params.position_error_floor)),
            "position_error_nearest_scale" => {
                Some(format!("{:?}", plan.params.position_error_nearest_scale))
            }
            "position_error_span_scale" => {
                Some(format!("{:?}", plan.params.position_error_span_scale))
            }
            _ => None,
        },
        _ => None,
    };
    value.unwrap_or_else(|| panic!("no reading of {backend}.{key} in this test"))
}

/// The values every parameter is tried with, whatever its declared type: a
/// config file can hold any of them under any key.
fn probes() -> Vec<ParamValue> {
    let mut probes: Vec<ParamValue> = [
        f32::NEG_INFINITY,
        -5.0,
        0.0,
        0.005,
        0.5,
        1.6,
        2.7,
        1000.0,
        f32::INFINITY,
        f32::NAN,
    ]
    .map(ParamValue::Float)
    .to_vec();
    probes.extend([-3, 0, 3, 1000].map(ParamValue::Int));
    probes.extend([false, true].map(ParamValue::Bool));
    probes.extend(
        [
            "",
            "1",
            "nonsense",
            "max",
            "mean",
            "projection_perpendicular",
            " Max ",
            "virtual_poles",
            "poles",
            "blend",
            "fold",
            " Blend ",
            "fade",
            "original",
            "legacy",
            " Fade ",
            "as_placed",
            "flatten",
            "shadow",
            " Shadow ",
            "uniform",
            "antipode",
            " Uniform ",
        ]
        .map(|text| ParamValue::Text(text.to_string())),
    );
    probes
}

#[test]
fn the_published_schema_is_the_recorded_one() {
    let listings = BackendRegistry::builtin().listings();
    assert_eq!(listings.len(), 5, "the built-in backends");
    let json = serde_json::to_string_pretty(&listings).expect("a listing serialises");
    assert_recorded("schema.json", &format!("{json}\n"));
}

/// Every parameter the built-in backends declare, against every probe. The
/// values that resolve alike share a line.
///
/// A result is read under two sets of live values and written once when they
/// agree: a value the backend ignored follows the live ones. A stored
/// value reaches the bag converted to its declared type when it can be
/// ([`ParamSpec::coerce`](renderer::backend_params::ParamSpec::coerce)), and
/// as it stands otherwise; a probe is tried both ways, and marked `converted`
/// where that changes the result.
#[test]
fn bag_values_resolve_as_recorded() {
    let (own, defaults) = (live_with_its_own_spread(), LiveParams::default());
    let mut out = String::new();
    let mut params = 0;
    for listing in BackendRegistry::builtin().listings() {
        for spec in &listing.params {
            params += 1;
            let result = |value: Option<ParamValue>| {
                let mut bag: Bag = match spec.key {
                    "fold_blend_power" => {
                        vec![("out_of_hull_mode", ParamValue::Text("blend".to_string()))]
                    }
                    _ => Vec::new(),
                };
                bag.extend(value.map(|value| (spec.key, value)));
                let [own, defaults] =
                    [&own, &defaults].map(|live| resolved(listing.id, live, &bag, spec.key));
                if own == defaults {
                    own
                } else {
                    format!("live value ({own}, by default {defaults})")
                }
            };
            let mut by_result = vec![(result(None), vec!["unset".to_string()])];
            let mut record = |result: String, probe: String| match by_result
                .iter_mut()
                .find(|(known, _)| *known == result)
            {
                Some((_, probes)) => probes.push(probe),
                None => by_result.push((result, vec![probe])),
            };
            for probe in probes() {
                let as_is = result(Some(probe.clone()));
                let converted = spec.coerce(&probe).map(|value| result(Some(value)));
                if let Some(converted) = converted.filter(|converted| *converted != as_is) {
                    record(converted, format!("{probe:?} converted"));
                }
                record(as_is, format!("{probe:?}"));
            }
            writeln!(out, "{}.{}", listing.id, spec.key).unwrap();
            for (result, probes) in by_result {
                writeln!(out, "  {result}: {}", probes.join(", ")).unwrap();
            }
        }
    }
    assert_eq!(params, 27, "the parameters the built-in backends declare");
    assert_recorded("resolved.txt", &out);
}

/// Two parameters whose value depends on another one's.
#[test]
fn parameters_that_constrain_each_other_resolve_together() {
    let live = LiveParams::default();
    let counts = |min: i64, max: i64| {
        let bag: Bag = vec![
            ("min_active_speakers", ParamValue::Int(min)),
            ("max_active_speakers", ParamValue::Int(max)),
        ];
        ["min_active_speakers", "max_active_speakers"]
            .map(|key| resolved("experimental_distance", &live, &bag, key))
    };
    assert_eq!(counts(3, 5), ["3", "5"]);
    // The maximum gives way to the minimum, also when only the minimum is set.
    assert_eq!(counts(6, 4), ["6", "6"]);
    assert_eq!(counts(-2, -7), ["1", "1"]);
    let only_min: Bag = vec![("min_active_speakers", ParamValue::Int(12))];
    assert_eq!(
        resolved(
            "experimental_distance",
            &live,
            &only_min,
            "max_active_speakers"
        ),
        "12"
    );

    // The sharpness only exists in the face blend.
    let hull = |mode: &str| {
        let bag: Bag = vec![
            ("out_of_hull_mode", ParamValue::Text(mode.to_string())),
            ("fold_blend_power", ParamValue::Float(24.0)),
        ];
        resolved("vbap", &live, &bag, "out_of_hull_mode")
    };
    assert_eq!(hull("blend"), "Blend { power: 24.0 }");
    assert_eq!(hull("fade"), "Fade");
    assert_eq!(hull("virtual_poles"), "VirtualPoles");
}
