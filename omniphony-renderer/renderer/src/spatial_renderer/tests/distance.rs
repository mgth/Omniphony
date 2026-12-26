//! The distance settings: a live change reaches the rendered gains and the
//! band gain table.

use super::*;

/// Set a live option through the registry and land the rebuild it asks for
/// the way the OSC dispatcher does: a topology change bumps the geometry
/// generation, then the recompute builds and publishes the topology.
fn set_option_and_rebuild(
    control: &RendererControl,
    key: &str,
    value: crate::options::RawOptionValue<'_>,
) {
    let spec = crate::options::find(key).expect("declared option");
    let batch = crate::options::apply_batch(control, &[(spec, value)]);
    assert!(batch.results[0].is_some(), "{key} = {value:?} is accepted");
    match batch.rebuild {
        crate::options::Rebuild::None => return,
        crate::options::Rebuild::Topology => control.bump_geometry_generation(),
        crate::options::Rebuild::Evaluation => {}
    }
    let topology = control
        .prepare_topology_rebuild()
        .expect("rebuild plan")
        .build_topology_reusing(Some(&control.active_topology()))
        .expect("rebuild");
    control.publish_topology(topology);
}

/// A 7.1.4 renderer in a unit room for the distance tests, on `evaluation`,
/// building its bands on the render thread; `spec` adjusts the rest.
fn distance_test_renderer(
    evaluation: LiveEvaluationMode,
    spec: impl FnOnce(RendererSpec) -> RendererSpec,
) -> SpatialRenderer {
    let mut r = SpatialRenderer::new(spec(RendererSpec {
        room_ratio: [1.0, 1.0, 1.0],
        room_ratio_rear: 1.0,
        room_ratio_lower: 1.0,
        initial_evaluation_mode: evaluation,
        ..test_support::spec(SpeakerLayout::preset("7.1.4").unwrap())
    }))
    .unwrap();
    r.set_synchronous_stage_builds(true);
    if evaluation == LiveEvaluationMode::Realtime {
        // As a host does when its config asks for it.
        let control = r.renderer_control();
        control.live.write().set_evaluation_mode(evaluation);
        let topology = control
            .prepare_topology_rebuild()
            .expect("rebuild plan")
            .build_topology()
            .unwrap();
        control.publish_topology(topology);
    }
    r
}

/// The last block of a quarter of a second of a steady signal on channel 0,
/// past the gain slew: `position`, when given, is sent on the first block,
/// and the object holds still after it.
fn steady_block(r: &mut SpatialRenderer, position: Option<[f64; 3]>) -> Vec<f32> {
    const BLOCK: usize = 480;
    let pcm = vec![0.5f32; BLOCK];
    let event = position.map(|position| SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(0),
        size: Some([0.0; 3]),
        position: Some(position),
        sample_pos: Some(0),
        object_id: None,
    });
    let mut last = Vec::new();
    for block in 0..48_000 / 4 / BLOCK {
        let events = match &event {
            Some(event) if block == 0 => std::slice::from_ref(event),
            _ => &[],
        };
        last = r
            .render_frame(&pcm, 1, events, Vec::new(), false)
            .unwrap()
            .samples;
    }
    last
}

/// How close a level ratio must come to the one a model gives: a table
/// interpolates between its nodes, the realtime path does not. What the
/// tests below compare stands 0.025 apart or more.
fn level_tolerance(evaluation: LiveEvaluationMode) -> f64 {
    if evaluation == LiveEvaluationMode::Realtime {
        1e-4
    } else {
        5e-3
    }
}

/// A distance model changed live is the one the objects are attenuated by,
/// in every evaluation mode: the realtime path took it from the renderer's
/// construction and kept it (#1063), while the precomputed tables were
/// re-sampled with the new one. The object holds still across the changes,
/// so nothing but the published topology tells the renderer.
#[test]
fn a_live_distance_model_change_reaches_the_rendered_gains() {
    use crate::options::RawOptionValue::Str;
    use crate::spatial_vbap::calculate_distance_attenuation;
    // Straight ahead at half the distance to the front wall: in a unit room
    // the distance the models read is 0.5.
    let position = [0.0, 0.5, 0.0];
    let attenuation = |model| f64::from(calculate_distance_attenuation(0.5, model));
    for evaluation in [
        LiveEvaluationMode::Realtime,
        LiveEvaluationMode::PrecomputedCartesian,
    ] {
        let mut r = distance_test_renderer(evaluation, |spec| RendererSpec {
            distance_model: DistanceModel::Linear,
            ..spec
        });
        let control = r.renderer_control();
        // Every topology records the model, the one a renderer is built
        // with included, though only the realtime path reads it.
        assert_eq!(
            control.active_topology().distance.model,
            DistanceModel::Linear,
            "{evaluation:?}"
        );
        let level = |r: &mut SpatialRenderer, position| energy(&steady_block(r, position)).sqrt();
        let started = level(&mut r, Some(position));
        set_option_and_rebuild(&control, "vbap_distance_model", Str("none"));
        let unattenuated = level(&mut r, None);
        assert!(unattenuated > 1.0, "{evaluation:?}: the object is heard");
        let mut levels = vec![("linear at start-up", DistanceModel::Linear, started)];
        for (name, model) in [
            ("linear", DistanceModel::Linear),
            ("quadratic", DistanceModel::Quadratic),
            ("inverse-square", DistanceModel::InverseSquare),
            ("none", DistanceModel::None),
        ] {
            set_option_and_rebuild(&control, "vbap_distance_model", Str(name));
            levels.push((name, model, level(&mut r, None)));
        }
        for (name, model, level) in levels {
            let ratio = level / unattenuated;
            let expected = attenuation(model);
            assert!(
                (ratio - expected).abs() < level_tolerance(evaluation),
                "{evaluation:?}, {name}: level ratio {ratio}, expected {expected}"
            );
        }
    }
}

/// The metric the distance model measures with, changed live, is the one
/// the objects are attenuated by: it is baked into the gain model, which a
/// topology change must rebuild rather than reuse.
#[test]
fn a_live_distance_metric_change_reaches_the_rendered_gains() {
    use crate::options::RawOptionValue::Str;
    // 0.559 away for the sphere, 0.5 for the cube. Off the diagonal, where
    // the cube's distance has a kink a table would interpolate across.
    let position = [0.5, 0.25, 0.0];
    let linear = |distance: f64| 1.0 / (1.0 + distance);
    for evaluation in [
        LiveEvaluationMode::Realtime,
        LiveEvaluationMode::PrecomputedCartesian,
    ] {
        let mut r = distance_test_renderer(evaluation, |spec| RendererSpec {
            distance_model: DistanceModel::Linear,
            ..spec
        });
        let control = r.renderer_control();
        let level = |r: &mut SpatialRenderer, position| energy(&steady_block(r, position)).sqrt();
        let spherical = level(&mut r, Some(position));
        set_option_and_rebuild(&control, "distance_model_metric", Str("chebyshev"));
        let chebyshev = level(&mut r, None);
        set_option_and_rebuild(&control, "vbap_distance_model", Str("none"));
        let unattenuated = level(&mut r, None);
        for (name, level, expected) in [
            ("spherical", spherical, linear(0.3125f64.sqrt())),
            ("chebyshev", chebyshev, linear(0.5)),
        ] {
            let ratio = level / unattenuated;
            assert!(
                (ratio - expected).abs() < level_tolerance(evaluation),
                "{evaluation:?}, {name}: level ratio {ratio}, expected {expected}"
            );
        }
    }
}

/// The distance diffuse set live renders as it does when the renderer is
/// built with it: no part of it is kept from the construction.
#[test]
fn a_live_distance_diffuse_change_renders_as_if_configured_at_start_up() {
    use crate::options::RawOptionValue::{Bool, Number};
    // Inside the threshold, off the axes: the mirrored blend is heard.
    let position = [0.2, 0.3, 0.0];
    let (threshold, curve) = (0.8, 2.0);
    for evaluation in [
        LiveEvaluationMode::Realtime,
        LiveEvaluationMode::PrecomputedCartesian,
    ] {
        let mut live = distance_test_renderer(evaluation, |spec| spec);
        let control = live.renderer_control();
        let dry = steady_block(&mut live, Some(position));
        set_option_and_rebuild(&control, "distance_diffuse", Bool(true));
        set_option_and_rebuild(&control, "distance_diffuse_threshold", Number(threshold));
        set_option_and_rebuild(&control, "distance_diffuse_curve", Number(curve));
        let changed = steady_block(&mut live, None);

        let configured = |enabled: bool, threshold: f64, curve: f64| {
            let mut r = distance_test_renderer(evaluation, |spec| RendererSpec {
                distance_diffuse: enabled,
                distance_diffuse_threshold: threshold as f32,
                distance_diffuse_curve: curve as f32,
                ..spec
            });
            steady_block(&mut r, Some(position))
        };
        let expected = configured(true, threshold, curve);

        let max_diff = |a: &[f32], b: &[f32]| {
            a.iter()
                .zip(b)
                .map(|(x, y)| (x - y).abs())
                .fold(0.0f32, f32::max)
        };
        // Each setting is heard on its own, or the comparison would not
        // tell whether it was taken.
        let defaults = test_support::spec(SpeakerLayout::preset("7.1.4").unwrap());
        for (setting, other) in [
            ("enabled", dry),
            (
                "threshold",
                configured(true, f64::from(defaults.distance_diffuse_threshold), curve),
            ),
            (
                "curve",
                configured(true, threshold, f64::from(defaults.distance_diffuse_curve)),
            ),
        ] {
            assert!(
                max_diff(&other, &expected) > 1e-3,
                "{evaluation:?}: the diffuse {setting} must change the render"
            );
        }
        assert!(
            max_diff(&changed, &expected) < 1e-5,
            "{evaluation:?}: set live, the diffuse renders as configured: max diff {}",
            max_diff(&changed, &expected)
        );
    }
}

/// While the worker builds the bands of a change, the installed bands render
/// on, and every request carries the distance settings they were built with:
/// a change is heard whole once its bands land, never halfway. Halfway would
/// be a distance model or a diffuse threshold applied with the old bands'
/// metric (a corner object at unity gain once landed would drop to 0.58).
/// The bands are built with their topology's settings, not with the
/// live params as the worker finds them: a metric changed again meanwhile,
/// and not yet published, waits for its own topology. Realtime; the
/// precomputed tables ignore the request, so that pass is a regression guard
/// for the pinned build only.
#[test]
fn a_distance_change_is_heard_whole_when_its_bands_are_installed() {
    use crate::options::RawOptionValue::{Bool, Number, Str};
    type Change = (&'static str, crate::options::RawOptionValue<'static>);
    struct Scenario {
        name: &'static str,
        position: [f64; 3],
        start: &'static [Change],
        published: &'static [Change],
        unpublished: &'static [Change],
    }
    let scenarios = [
        Scenario {
            name: "a distance model with its metric",
            // 1 away for the cube, 1.73 for the sphere: unity gain once the
            // change lands, 0.58 with the new model on the old metric.
            position: [1.0, 1.0, 1.0],
            start: &[],
            published: &[
                ("vbap_distance_model", Str("inverse-square")),
                ("distance_model_metric", Str("chebyshev")),
            ],
            unpublished: &[("distance_model_metric", Str("spherical"))],
        },
        Scenario {
            name: "a diffuse threshold with its metric",
            // 0.5 away for the cube, 0.71 for the sphere: inside the new
            // threshold for the one, outside it for the other.
            position: [0.5, 0.5, 0.0],
            start: &[("distance_diffuse", Bool(true))],
            published: &[
                ("distance_diffuse_threshold", Number(0.6)),
                ("distance_diffuse_metric", Str("chebyshev")),
            ],
            unpublished: &[("distance_diffuse_metric", Str("spherical"))],
        },
    ];
    let max_diff = |a: &[f32], b: &[f32]| {
        assert_eq!(a.len(), b.len());
        a.iter()
            .zip(b)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0f32, f32::max)
    };
    for evaluation in [
        LiveEvaluationMode::Realtime,
        LiveEvaluationMode::PrecomputedCartesian,
    ] {
        for scenario in &scenarios {
            let name = scenario.name;
            let configured = |changes: &[&[Change]]| {
                let r = distance_test_renderer(evaluation, |spec| spec);
                let control = r.renderer_control();
                for &(key, value) in changes.iter().copied().flatten() {
                    set_option_and_rebuild(&control, key, value);
                }
                r
            };
            let mut r = configured(&[scenario.start]);
            let control = r.renderer_control();
            let before = steady_block(&mut r, Some(scenario.position));
            // As a live host does: the worker builds, the audio renders on.
            r.set_synchronous_stage_builds(false);
            let builds = r.speaker_stage_builds();
            for &(key, value) in scenario.published {
                set_option_and_rebuild(&control, key, value);
            }
            for &(key, value) in scenario.unpublished {
                let spec = crate::options::find(key).expect("declared option");
                let batch = crate::options::apply_batch(&control, &[(spec, value)]);
                assert!(batch.results[0].is_some(), "{key} = {value:?} is accepted");
            }
            let pcm = vec![0.5f32; 480];
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            let mut pending = 0;
            loop {
                let out = r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
                if r.speaker_stage_builds() > builds {
                    break;
                }
                pending += 1;
                assert!(
                    max_diff(&out.samples, &before) < 1e-6,
                    "{evaluation:?}, {name}: block {pending} on the old bands renders \
                     their settings, max diff {}",
                    max_diff(&out.samples, &before)
                );
                assert!(
                    std::time::Instant::now() < deadline,
                    "{evaluation:?}, {name}: the bands never landed"
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let after = steady_block(&mut r, None);

            let expected = steady_block(
                &mut configured(&[scenario.start, scenario.published]),
                Some(scenario.position),
            );
            assert!(
                max_diff(&after, &expected) < 1e-5,
                "{evaluation:?}, {name}: once landed, the published change renders as \
                 configured: max diff {}",
                max_diff(&after, &expected)
            );
            // The unpublished change must be heard once published, or a
            // build that took it would go unseen.
            let unpublished = steady_block(
                &mut configured(&[scenario.start, scenario.published, scenario.unpublished]),
                Some(scenario.position),
            );
            assert!(
                max_diff(&unpublished, &expected) > 1e-3,
                "{evaluation:?}, {name}: the unpublished change must change the render"
            );
        }
    }
}

/// The Studio's band gain table shows what the published topology's bands
/// render: with its distance settings, not with a change of the live params
/// that is not published yet.
#[test]
fn the_band_gain_table_shows_the_published_distance_settings() {
    use crate::options::RawOptionValue::Str;
    let r = distance_test_renderer(LiveEvaluationMode::Realtime, |spec| RendererSpec {
        distance_model: DistanceModel::Linear,
        ..spec
    });
    let control = r.renderer_control();
    let gains = |control: &RendererControl| -> Vec<f32> {
        let table = control
            .build_band_gaintable_full()
            .expect("band gain table");
        table
            .bands
            .into_iter()
            .flat_map(|band| band.gains)
            .collect()
    };
    let max_diff = |a: &[f32], b: &[f32]| {
        assert_eq!(a.len(), b.len());
        a.iter()
            .zip(b)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0f32, f32::max)
    };
    let published = gains(&control);
    for (key, value) in [
        // First, while the model attenuates: the metric is the bands'.
        ("distance_model_metric", Str("chebyshev")),
        ("vbap_distance_model", Str("none")),
        (
            "distance_diffuse",
            crate::options::RawOptionValue::Bool(true),
        ),
    ] {
        let spec = crate::options::find(key).expect("declared option");
        let batch = crate::options::apply_batch(&control, &[(spec, value)]);
        assert!(batch.results[0].is_some(), "{key} = {value:?} is accepted");
        assert!(
            max_diff(&gains(&control), &published) < 1e-6,
            "{key} is not published yet: the table keeps the published settings"
        );
    }
    let topology = control
        .prepare_topology_rebuild()
        .expect("rebuild plan")
        .build_topology()
        .expect("rebuild");
    control.publish_topology(topology);
    assert!(
        max_diff(&gains(&control), &published) > 1e-3,
        "published, the change shows"
    );
}

/// A band of one or two speakers has no triangle, but its engine renders it
/// all the same, as `BandRenderer` builds it: with its distance attenuation
/// and, with two speakers, the nearer one louder. The band gain table samples
/// that engine as it does any other band's, so the Studio shows what the band
/// renders, not a uniform fill. Realtime and precomputed alike.
#[test]
fn the_band_gain_table_samples_one_and_two_speaker_bands() {
    use crate::options::RawOptionValue::Str;
    for (evaluation, full_range) in [
        LiveEvaluationMode::Realtime,
        LiveEvaluationMode::PrecomputedCartesian,
    ]
    .into_iter()
    .flat_map(|evaluation| {
        [&["FL"][..], &["FL", "FR"][..]].map(|full_range| (evaluation, full_range))
    }) {
        let mut layout = SpeakerLayout::preset("7.1.4").unwrap();
        for speaker in &mut layout.speakers {
            if !full_range.contains(&speaker.name.as_str()) {
                speaker.freq_low = Some(80.0);
            }
        }
        let r = distance_test_renderer(evaluation, |spec| RendererSpec {
            distance_model: DistanceModel::None,
            speaker_layout: layout,
            ..spec
        });
        let control = r.renderer_control();
        // The lowest band's gains: the full-range speakers alone.
        let low_band = |control: &RendererControl| -> Vec<f32> {
            let table = control
                .build_band_gaintable_full()
                .expect("band gain table");
            let band = table.bands.into_iter().next().expect("a band");
            assert_eq!(
                (band.low_hz, band.high_hz),
                (0.0, 80.0),
                "{evaluation:?} {full_range:?}: the band below every bass limit"
            );
            band.gains
        };
        let max_diff = |a: &[f32], b: &[f32]| {
            assert_eq!(a.len(), b.len());
            a.iter()
                .zip(b)
                .map(|(x, y)| (x - y).abs())
                .fold(0.0f32, f32::max)
        };
        let without_model = low_band(&control);
        if full_range.len() == 2 {
            // The table's rows are cells of every speaker: a row that is
            // not the first one differs where the two speakers trade.
            let speakers = control.active_topology().speaker_layout.speakers.len();
            let first = &without_model[..speakers];
            assert!(
                without_model
                    .chunks_exact(speakers)
                    .any(|cell| max_diff(cell, first) > 1e-3),
                "{evaluation:?} {full_range:?}: the band pans between its two speakers"
            );
        }
        let spec = crate::options::find("vbap_distance_model").expect("declared option");
        let batch = crate::options::apply_batch(&control, &[(spec, Str("linear"))]);
        assert!(batch.results[0].is_some(), "linear is accepted");
        let topology = control
            .prepare_topology_rebuild()
            .expect("rebuild plan")
            .build_topology()
            .expect("rebuild");
        control.publish_topology(topology);
        assert!(
            max_diff(&low_band(&control), &without_model) > 1e-3,
            "{evaluation:?} {full_range:?}: the band's distance attenuation shows"
        );
    }
}

/// A topology reuses the decorated model of the one it replaces only when
/// that model was built with the plan's metrics: they are baked into it, and
/// the topology records the plan's as its own (`RenderTopology::distance`).
/// A metric written to the live params before its geometry bump, which a
/// rebuild prepared on another thread can read, gets a model of its own.
#[test]
fn a_model_with_other_metrics_is_not_reused() {
    use crate::options::RawOptionValue::Str;
    let r = distance_test_renderer(LiveEvaluationMode::Realtime, |spec| spec);
    let control = r.renderer_control();
    let current = control.active_topology();
    let rebuild = || {
        control
            .prepare_topology_rebuild()
            .expect("rebuild plan")
            .build_topology_reusing(Some(&current))
            .expect("rebuild")
    };
    let same = rebuild();
    assert!(
        Arc::ptr_eq(
            &current.backend.decorated_model().unwrap(),
            &same.backend.decorated_model().unwrap()
        ),
        "the same settings reuse the model"
    );
    // One at a time, each set back after: either alone refuses the model.
    let set = |key: &str, value: &'static str| {
        let spec = crate::options::find(key).expect("declared option");
        let batch = crate::options::apply_batch(&control, &[(spec, Str(value))]);
        assert!(batch.results[0].is_some(), "{key} = {value} is accepted");
    };
    for key in ["distance_model_metric", "distance_diffuse_metric"] {
        set(key, "chebyshev");
        let rebuilt = rebuild();
        assert!(
            !Arc::ptr_eq(
                &current.backend.decorated_model().unwrap(),
                &rebuilt.backend.decorated_model().unwrap()
            ),
            "{key} changed: the model is built again"
        );
        let distance = rebuilt.distance;
        assert_eq!(
            (distance.model_metric, distance.diffuse_metric),
            (
                control.live.read().distance_model_metric,
                control.live.read().distance_diffuse_metric
            )
        );
        set(key, "spherical");
    }
}
