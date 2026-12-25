//! The precomputed gain tables: what they are built from, what they reuse and
//! refuse, and that rendering through them changes nothing.

use super::*;

/// Build two identical renderers with `build`, keep the unified multi-band
/// table on one (it must have built one: `why` says why it should) and force
/// the other onto the per-band path, feed both the same moving object, and
/// require matching output.
fn assert_unified_table_matches_per_band(build: fn() -> SpatialRenderer, why: &str) {
    let mut unified = build();
    unified.prepare_speaker_stage().unwrap();
    assert!(unified.speaker_stage.unified_table.is_some(), "{why}");
    let mut per_band = build();
    per_band.prepare_speaker_stage().unwrap();
    per_band.speaker_stage.unified_table = None;

    let pcm: Vec<f32> = (0..40).map(|i| (i * 7 % 13) as f32 / 13.0 - 0.5).collect();
    let event = vec![SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(40),
        size: Some([0.0, 0.0, 0.0]),
        position: Some([0.3, -0.2, 0.4]),
        sample_pos: Some(0),
        object_id: None,
    }];

    let a = unified
        .render_frame(&pcm, 1, &event, Vec::new(), false)
        .unwrap();
    let b = per_band
        .render_frame(&pcm, 1, &event, Vec::new(), false)
        .unwrap();
    assert_eq!(a.samples.len(), b.samples.len());
    let max_diff = a
        .samples
        .iter()
        .zip(&b.samples)
        .map(|(x, y)| (x - y).abs())
        .fold(0.0f32, f32::max);
    assert!(
        max_diff < 1e-6,
        "unified vs per-band output mismatch: max diff {max_diff}"
    );
}

/// The unified multi-band cartesian table must render bit-equivalently to the
/// per-band path it replaces.
#[test]
fn unified_crossover_matches_per_band() {
    fn build() -> SpatialRenderer {
        let mut layout = SpeakerLayout::preset("7.1.4").unwrap();
        for (sp, cutoff) in layout.speakers.iter_mut().zip([80.0, 200.0, 500.0]) {
            sp.freq_low = Some(cutoff);
        }
        SpatialRenderer::new(RendererSpec {
            vbap_position_interpolation: true, // position interpolation → trilinear lookup + per-sample motion
            ..test_support::spec(layout)
        })
        .unwrap()
    }

    assert_unified_table_matches_per_band(build, "crossover layout should build a unified table");
}

/// Polar counterpart of `unified_crossover_matches_per_band`: the unified
/// multi-band POLAR table must render bit-equivalently to the per-band polar
/// path. Same crossover layout, but a precomputed polar evaluator.
#[test]
fn unified_polar_matches_per_band() {
    fn build() -> SpatialRenderer {
        let mut layout = SpeakerLayout::preset("7.1.4").unwrap();
        for (sp, cutoff) in layout.speakers.iter_mut().zip([80.0, 200.0, 500.0]) {
            sp.freq_low = Some(cutoff);
        }
        SpatialRenderer::new(RendererSpec {
            table_mode: VbapTableMode::Polar,
            vbap_position_interpolation: true, // position interpolation → trilinear lookup + per-sample motion
            preferred_evaluation_mode: PreferredEvaluationMode::PrecomputedPolar,
            initial_evaluation_mode: LiveEvaluationMode::PrecomputedPolar,
            cartesian_default_x_size: 31,
            cartesian_default_y_size: 31,
            cartesian_default_z_size: 15,
            cartesian_default_z_neg_size: 15,
            ..test_support::spec(layout)
        })
        .unwrap()
    }

    assert_unified_table_matches_per_band(
        build,
        "polar crossover layout should build a unified table",
    );
}

/// A crossover band with only 1–2 speakers used to have no engine (hardcoded
/// equal-power), which disabled the unified table for the whole crossover.
/// Now such a band carries a `DegenerateVbapBackend`, so the unified table builds
/// and must stay bit-equivalent to the per-band path. Here the top band keeps
/// exactly 2 spatializable speakers (pairwise-VBAP fallback).
#[test]
fn unified_table_with_two_speaker_fallback_band() {
    fn build() -> SpatialRenderer {
        let mut layout = SpeakerLayout::preset("7.1.4").unwrap();
        // Cut all spatializable speakers at 200 Hz except the first two, so the
        // [200, ∞) band has exactly 2 speakers (a fallback band) and the
        // [0, 200) band keeps the rest (a normal ≥3 VBAP band).
        let mut kept = 0;
        for sp in layout.speakers.iter_mut() {
            if !sp.spatialize {
                continue;
            }
            if kept < 2 {
                kept += 1;
                continue;
            }
            sp.freq_high = Some(200.0);
        }
        SpatialRenderer::new(test_support::spec(layout)).unwrap()
    }

    assert_unified_table_matches_per_band(
        build,
        "a 2-speaker fallback band must not disable the unified table",
    );
}

/// An evaluation-mode change must reuse the triangulated gain model (the
/// geometry is mode-independent), rebuilding only the evaluation wrapper. A
/// geometry change (bumped generation) must rebuild the model. Verified via
/// `Arc::ptr_eq` on the decorated model.
#[test]
fn eval_mode_change_reuses_geometry() {
    let layout = SpeakerLayout::preset("7.1.4").unwrap();
    let r = SpatialRenderer::new(test_support::spec(layout)).unwrap();
    let control = r.renderer_control();
    let topo0 = control.active_topology();
    let model0 = topo0
        .backend
        .decorated_model()
        .expect("vbap backend exposes a decorated model");

    // Evaluation-mode-only change: geometry generation unchanged → reuse model.
    control
        .live
        .write()
        .set_evaluation_mode(LiveEvaluationMode::Realtime);
    let plan = control.prepare_topology_rebuild().expect("rebuild plan");
    let reused = plan
        .build_topology_reusing(Some(&topo0))
        .expect("reuse build");
    assert_eq!(
        reused.backend.evaluation_mode(),
        EffectiveEvaluationMode::Realtime
    );
    assert!(
        Arc::ptr_eq(&model0, &reused.backend.decorated_model().unwrap()),
        "evaluation-mode change must reuse the triangulated gain model"
    );

    // Geometry change bumps the generation → full rebuild (different model).
    control.bump_geometry_generation();
    let plan2 = control.prepare_topology_rebuild().expect("rebuild plan 2");
    let rebuilt = plan2.build_topology_reusing(Some(&topo0)).expect("rebuild");
    assert!(
        !Arc::ptr_eq(&model0, &rebuilt.backend.decorated_model().unwrap()),
        "a geometry change must rebuild the gain model"
    );

    // Backend switch at an unchanged generation (a config applied after
    // construction): the vbap model must not be re-wrapped for barycenter.
    control.live.write().backend_id = "barycenter".to_string();
    let plan3 = control.prepare_topology_rebuild().expect("rebuild plan 3");
    let switched = plan3
        .build_topology_reusing(Some(&rebuilt))
        .expect("backend switch build");
    assert_eq!(switched.model_backend_id, "barycenter");
    assert!(
        !Arc::ptr_eq(
            &rebuilt.backend.decorated_model().unwrap(),
            &switched.backend.decorated_model().unwrap()
        ),
        "a backend switch must build the new backend's gain model"
    );
}

struct CountingFactory(Arc<std::sync::atomic::AtomicUsize>);

impl crate::plugin::PluginFactory for CountingFactory {
    fn id(&self) -> &'static str {
        "counting"
    }
}

impl crate::backend_registry::BackendFactory for CountingFactory {
    fn build_plan(
        &self,
        ctx: &crate::backend_registry::BackendBuildCtx<'_>,
    ) -> Option<crate::backend_registry::BackendBuildPlan> {
        let speakers = ctx.layout.spatializable_positions().1.len();
        let calls = Arc::clone(&self.0);
        Some(crate::backend_registry::BackendBuildPlan::Dynamic(
            crate::backend_registry::DynamicBackendPlan::new("counting", move || {
                Ok(Box::new(CountingModel {
                    speakers,
                    calls: Arc::clone(&calls),
                }))
            }),
        ))
    }
}

/// The topology published on the control samples no gain table, at
/// construction, at the host's boot rebuild or at a live recompute: nothing
/// renders through it, every crossover band (here the single band of a layout
/// without crossover) samples its own. Its engine still names the backend and
/// the effective (precomputed) mode, smoke-tests the model, and hands its
/// model to a geometry-unchanged recompute; the band engines, the audio and
/// the Studio band gain table keep working from their own tables.
#[test]
fn the_published_topology_samples_no_gain_table() {
    use std::sync::atomic::Ordering;
    let smoke = crate::backend_registry::SMOKE_TEST_POSITIONS.len();
    let layout = SpeakerLayout::preset("7.1.4").unwrap();
    let mut r = SpatialRenderer::new(test_support::spec(layout)).unwrap();
    let control = r.renderer_control();

    // Construction: the default VBAP topology reports its mode, samples nothing.
    let constructed = control.active_topology();
    assert_eq!(
        constructed.backend.evaluation_mode(),
        EffectiveEvaluationMode::PrecomputedCartesian
    );
    assert!(!constructed.backend.has_sampled_table());
    assert!(constructed.backend.cartesian_parts().is_none());

    // The host's boot rebuild, onto a backend that counts its calls.
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    control.register_backend(Box::new(CountingFactory(Arc::clone(&calls))));
    control.live.write().backend_id = "counting".to_string();
    let plan = control.prepare_topology_rebuild().expect("plan");
    let booted = plan
        .build_topology_reusing(Some(&control.active_topology()))
        .expect("boot topology");
    assert_eq!(
        calls.load(Ordering::Relaxed),
        smoke,
        "the boot topology only smoke-tests the model"
    );
    assert!(!booted.backend.has_sampled_table());
    assert_eq!(booted.backend.backend_id(), "counting");
    assert_eq!(
        booted.backend.evaluation_mode(),
        EffectiveEvaluationMode::PrecomputedCartesian
    );
    control.publish_topology(booted);

    // The single band samples its own table, on the first frame.
    let pcm = vec![0.5f32; 40];
    let event = vec![SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(0),
        size: Some([0.0, 0.0, 0.0]),
        position: Some([0.3, -0.2, 0.4]),
        sample_pos: Some(0),
        object_id: None,
    }];
    let frame = r.render_frame(&pcm, 1, &event, Vec::new(), false).unwrap();
    assert_eq!(r.speaker_stage_builds(), 1);
    assert_eq!(r.speaker_stage.render_bands.len(), 1);
    let band = r.speaker_stage.render_bands[0]
        .engine()
        .expect("band engine");
    assert!(band.has_sampled_table());
    let band_calls = calls.load(Ordering::Relaxed) - smoke;
    assert!(
        band_calls > 1000,
        "the band samples its grid ({band_calls} calls)"
    );
    assert!(
        frame.samples.iter().any(|s| *s != 0.0),
        "the object renders through the band table"
    );

    // A live recompute after a speaker edit: the model is rebuilt and
    // smoke-tested, nothing sampled; the next frame re-samples the band.
    let before = calls.load(Ordering::Relaxed);
    control.bump_geometry_generation();
    let plan = control.prepare_topology_rebuild().expect("plan");
    let recomputed = plan
        .build_topology_reusing(Some(&control.active_topology()))
        .expect("recompute");
    assert_eq!(calls.load(Ordering::Relaxed) - before, smoke);
    assert!(!recomputed.backend.has_sampled_table());
    control.publish_topology(recomputed);
    // The render thread samples nothing for it: it asks the band worker and
    // keeps rendering the bands it has until the new ones land.
    let sampled_here = crate::backend_registry::tables_sampled_on_this_thread();
    let old_band = Arc::clone(r.speaker_stage.render_bands[0].engine().unwrap());
    r.render_frame(&pcm, 1, &event, Vec::new(), false).unwrap();
    assert!(r.speaker_stage_rebuild_pending());
    assert_eq!(r.speaker_stage_builds(), 1, "the old bands still render");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while r.speaker_stage_rebuild_pending() {
        assert!(
            std::time::Instant::now() < deadline,
            "the worker never delivered"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
        r.render_frame(&pcm, 1, &event, Vec::new(), false).unwrap();
    }
    assert_eq!(
        r.speaker_stage_builds(),
        2,
        "the worker's bands are installed"
    );
    assert!(!Arc::ptr_eq(
        &old_band,
        r.speaker_stage.render_bands[0].engine().unwrap()
    ));
    assert_eq!(
        crate::backend_registry::tables_sampled_on_this_thread(),
        sampled_here,
        "no table sampled on the render thread"
    );
    assert_eq!(calls.load(Ordering::Relaxed) - before, smoke + band_calls);

    // An evaluation-only recompute (grid size) reuses the published model.
    let current = control.active_topology();
    control.live.write().evaluation.cartesian.x_size = 11;
    let plan = control.prepare_topology_rebuild().expect("plan");
    let before = calls.load(Ordering::Relaxed);
    let resized = plan
        .build_topology_reusing(Some(&current))
        .expect("evaluation-only recompute");
    assert_eq!(calls.load(Ordering::Relaxed) - before, smoke);
    assert!(Arc::ptr_eq(
        &current.backend.decorated_model().unwrap(),
        &resized.backend.decorated_model().unwrap()
    ));

    // The Studio band gain table samples its own band topologies.
    let before = calls.load(Ordering::Relaxed);
    let table = control
        .build_band_gaintable_full()
        .expect("band gain table");
    assert_eq!(table.bands.len(), 1);
    assert!(table.bands[0].gains.iter().any(|g| *g > 0.0));
    assert!(calls.load(Ordering::Relaxed) - before > smoke);
}

/// A grid size past the evaluation table budget — typed into config.yaml or
/// sent over OSC — is refused by the band build before anything is
/// allocated: the reason reaches the clients, and the previous bands keep
/// rendering.
#[test]
fn an_oversized_evaluation_grid_is_refused_and_reported() {
    let mut r = build_table_renderer(true, false);
    let control = r.renderer_control();
    let pcm = vec![0.25f32; 40];
    settle(&mut r, &pcm);
    assert!(!r.speaker_stage_rebuild_failed());
    let builds = r.speaker_stage_builds();
    assert_eq!(control.take_band_build_error(), None);

    control.live.write().evaluation.cartesian.x_size = 1_000_000_000;
    control.bump_geometry_generation();
    let plan = control.prepare_topology_rebuild().expect("plan");
    let topology = plan
        .build_topology_reusing(Some(&control.active_topology()))
        .expect("the topology itself samples no table");
    control.publish_topology(topology);
    settle(&mut r, &pcm);

    assert!(r.speaker_stage_rebuild_failed());
    assert_eq!(
        r.speaker_stage_builds(),
        builds,
        "the previous bands keep rendering"
    );
    let error = control.take_band_build_error().expect("reported");
    assert!(error.contains("budget"), "{error}");
    // The band gain table Studio subscribes to samples the same grid.
    let err = control.build_band_gaintable_full().err().expect("refused");
    assert!(err.to_string().contains("budget"), "{err}");
}

/// The band gain table Studio subscribes to keeps every band's gains: its
/// budget counts them all. On a four-band layout, a grid one band's table
/// would fit in is refused, before anything is allocated.
#[test]
fn the_band_gain_table_budget_counts_every_band() {
    use crate::render_backend::MAX_EVALUATION_TABLE_BYTES;
    let r = build_table_renderer(true, true);
    let control = r.renderer_control();
    let layout = control.active_topology().speaker_layout.clone();
    assert_eq!(crate::crossover::compute_bands(&layout).len(), 4);
    let speakers = layout.speakers.len();
    // The largest cubic grid one band's table fits in (the build samples
    // each axis at its size plus one).
    let table = |side: usize| (side + 1).pow(3) * speakers * 4;
    let mut side = 2;
    while table(side + 1) <= MAX_EVALUATION_TABLE_BYTES {
        side += 1;
    }
    assert!(4 * table(side) > MAX_EVALUATION_TABLE_BYTES);
    {
        let mut live = control.live.write();
        let g = &mut live.evaluation.cartesian;
        (g.x_size, g.y_size, g.z_size, g.z_neg_size) = (side, side, side, 0);
    }
    let err = control
        .build_band_gaintable_full()
        .err()
        .expect("four bands do not fit");
    assert!(err.to_string().contains("budget"), "{err}");
}

/// A layout without crossover renders through the unified table too, its one
/// band merged like a crossover's: the lookup localises the cell once and
/// reads the corner cache. It must render exactly what the band's own
/// evaluator renders — the same bits, in the sample ramp, objects moving.
#[test]
fn a_single_band_renders_the_same_bits_through_the_unified_table() {
    for cartesian in [true, false] {
        let mut unified = build_table_renderer(cartesian, false);
        assert!(unified.speaker_stage.unified_table.is_some(), "{cartesian}");
        let mut per_band = build_table_renderer(cartesian, false);
        per_band.speaker_stage.unified_table = None;
        for r in [&mut unified, &mut per_band] {
            r.control.live.write().options.ramp_mode = RampMode::Sample;
        }
        const OBJECTS: usize = 4;
        for block in 0..24 {
            let events = circling_events(OBJECTS, block, 120);
            let pcm = noise_block(OBJECTS, 40, block);
            let a = unified
                .render_frame(&pcm, OBJECTS, &events, Vec::new(), false)
                .unwrap();
            let b = per_band
                .render_frame(&pcm, OBJECTS, &events, Vec::new(), false)
                .unwrap();
            assert_eq!(a.samples.len(), b.samples.len());
            assert!(
                a.samples.iter().any(|x| x.abs() > 1e-3),
                "block {block} is silent"
            );
            let first = a
                .samples
                .iter()
                .zip(&b.samples)
                .position(|(x, y)| x.to_bits() != y.to_bits());
            assert_eq!(
                first,
                None,
                "cartesian {cartesian}, block {block}: unified {:?} vs per band {:?}",
                first.map(|i| a.samples[i]),
                first.map(|i| b.samples[i])
            );
        }
    }
}

/// One event per object on a slow circle round the listener, each object at
/// its own rate and height: successive `step`s start a new ramp of
/// `ramp_length` samples towards a nearby position.
fn circling_events(n_objects: usize, step: usize, ramp_length: u32) -> Vec<SpatialChannelEvent> {
    (0..n_objects)
        .map(|ch| {
            let degrees = ch as f64 * 37.0 + step as f64 * (0.4 + ch as f64 * 0.3);
            let az = degrees.to_radians();
            SpatialChannelEvent {
                channel_idx: ch,
                is_bed: false,
                gain_db: Some(0.0),
                ramp_length: Some(ramp_length),
                size: Some([0.0, 0.0, 0.0]),
                position: Some([0.9 * az.sin(), 0.9 * az.cos(), (ch % 4) as f64 * 0.3]),
                sample_pos: Some(0),
                object_id: None,
            }
        })
        .collect()
}

/// The per-channel cell caches must never change what is rendered: a renderer
/// whose caches are emptied before every block, so that every block refills
/// them from the table, renders the same bits as one that keeps them — in
/// every ramp mode, on both table geometries, and across a live switch to
/// nearest-cell lookups (which bypass the caches) and back.
#[test]
fn cell_caches_do_not_change_the_render() {
    const N_OBJECTS: usize = 6;
    const BLOCK: usize = 40;
    const BLOCKS_PER_MODE: usize = 15;
    const MODES: [RampMode; 4] = [
        RampMode::Sample,
        RampMode::Frame,
        RampMode::Interp,
        RampMode::Off,
    ];

    let render = |cartesian: bool, keep_caches: bool| -> Vec<u32> {
        let mut r = build_table_renderer(cartesian, true);
        let mut out = Vec::new();
        let mut buf = Vec::new();
        for block in 0..MODES.len() * BLOCKS_PER_MODE {
            {
                let mut live = r.control.live.write();
                live.options.ramp_mode = MODES[block / BLOCKS_PER_MODE];
                // Within each mode: trilinear, then nearest, then trilinear.
                live.evaluation.position_interpolation =
                    !(5..10).contains(&(block % BLOCKS_PER_MODE));
            }
            if !keep_caches {
                for cache in &mut r.speaker_stage.table_caches {
                    cache.invalidate();
                }
            }
            // Objects move on most blocks and hold still on some, so both the
            // ramping and the settled lookups are covered.
            let events = if block % 4 == 3 {
                Vec::new()
            } else {
                circling_events(N_OBJECTS, block, BLOCK as u32)
            };
            let pcm = noise_block(N_OBJECTS, BLOCK, block);
            let frame = r
                .render_frame(&pcm, N_OBJECTS, &events, buf, false)
                .expect("render_frame");
            out.extend(frame.samples.iter().map(|v| v.to_bits()));
            buf = frame.samples;
        }
        assert!(
            r.speaker_stage.table_caches.len() >= N_OBJECTS,
            "every object channel must own a cell cache"
        );
        out
    };

    for cartesian in [true, false] {
        let kept = render(cartesian, true);
        let refilled = render(cartesian, false);
        let per_mode = kept.len() / MODES.len();
        for (m, mode) in MODES.iter().enumerate() {
            let span = m * per_mode..(m + 1) * per_mode;
            assert!(
                kept[span.clone()] == refilled[span.clone()],
                "{mode:?} (cartesian={cartesian}): cached cells changed the render"
            );
            assert!(
                kept[span].iter().any(|&bits| f32::from_bits(bits) != 0.0),
                "{mode:?} (cartesian={cartesian}): the scene rendered silence"
            );
        }
    }
}
