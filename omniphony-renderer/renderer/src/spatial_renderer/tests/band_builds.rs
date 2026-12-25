//! When the speaker bands are built, on which thread, from which topology, and
//! what a build that fails, panics or lands late leaves behind.

use super::*;

/// The same panic on a build the calling thread makes itself — at start-up
/// ([`SpatialRenderer::prepare_speaker_stage`]) or in synchronous mode
/// (offline renders) — is an error the caller gets, not a panic through the
/// engine or the render thread.
#[test]
fn a_band_build_that_panics_on_the_calling_thread_is_an_error() {
    use std::sync::atomic::Ordering;
    let mut r = build_table_renderer(true, false);
    let control = r.renderer_control();
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(FLAKY_BUILDS));
    control.register_backend(Box::new(FlakyFactory(Arc::clone(&mode))));
    control.live.write().backend_id = "flaky".to_string();
    control.bump_geometry_generation();
    let plan = control.prepare_topology_rebuild().expect("plan");
    let topology = plan
        .build_topology_reusing(Some(&control.active_topology()))
        .expect("topology");
    mode.store(FLAKY_PANICS, Ordering::Relaxed);
    control.publish_topology(topology);

    let prepared =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| r.prepare_speaker_stage()))
            .expect("no panic out of prepare_speaker_stage");
    let error = format!("{:#}", prepared.expect_err("the build failed"));
    assert!(error.contains("backend bug"), "{error}");

    r.set_synchronous_stage_builds(true);
    let pcm = vec![0.25f32; 40];
    let rendered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        r.render_frame(&pcm, 1, &[], Vec::new(), false).map(|_| ())
    }))
    .expect("no panic out of a synchronous render");
    let error = format!("{:#}", rendered.expect_err("the build failed"));
    assert!(error.contains("backend bug"), "{error}");
}

/// A band set the worker cannot build — its backend fails, or panics — is
/// answered all the same: the stage stops waiting, keeps the bands it has,
/// does not ask again every frame, and the reason reaches the control for the
/// clients. The worker survives the panic and builds the next set, which
/// takes the error back.
#[test]
fn a_band_build_that_fails_on_the_worker_is_reported_and_not_awaited() {
    use std::sync::atomic::Ordering;
    let mut r = build_table_renderer(true, false);
    let control = r.renderer_control();
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(FLAKY_BUILDS));
    control.register_backend(Box::new(FlakyFactory(Arc::clone(&mode))));
    control.live.write().backend_id = "flaky".to_string();

    let pcm = vec![0.25f32; 40];
    // A speaker edit: the recompute builds and publishes the topology while
    // the backend still works, then the band build meets `then`.
    let publish_then = |then: u8| {
        mode.store(FLAKY_BUILDS, Ordering::Relaxed);
        control.bump_geometry_generation();
        let plan = control.prepare_topology_rebuild().expect("plan");
        let topology = plan
            .build_topology_reusing(Some(&control.active_topology()))
            .expect("topology");
        mode.store(then, Ordering::Relaxed);
        control.publish_topology(topology);
    };
    // The flaky backend, working: its bands are installed.
    publish_then(FLAKY_BUILDS);
    settle(&mut r, &pcm);
    assert!(!r.speaker_stage_rebuild_failed());
    let builds = r.speaker_stage_builds();
    assert_eq!(control.take_band_build_error(), None);

    for (then, reason) in [(FLAKY_FAILS, "no hull"), (FLAKY_PANICS, "backend bug")] {
        publish_then(then);
        settle(&mut r, &pcm);
        assert!(r.speaker_stage_rebuild_failed());
        assert_eq!(
            r.speaker_stage_builds(),
            builds,
            "the previous bands keep rendering"
        );
        let error = control.take_band_build_error().expect("reported");
        assert!(error.contains(reason), "{error}");
        // Not asked again while the key stays on it.
        for _ in 0..4 {
            r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
            assert!(!r.speaker_stage_rebuild_pending());
        }
        assert!(r.speaker_stage_rebuild_failed());
        assert_eq!(control.take_band_build_error(), None);
    }

    // The worker outlived the panic: the next edit is built and installed.
    publish_then(FLAKY_BUILDS);
    settle(&mut r, &pcm);
    assert!(!r.speaker_stage_rebuild_failed());
    assert_eq!(r.speaker_stage_builds(), builds + 1);
    assert_eq!(
        control.take_band_build_error().as_deref(),
        Some(""),
        "the error is taken back"
    );
}

/// A build starts from the last bands made, by the worker or by the calling
/// thread: a crossover change on their topology samples no table. Bands the
/// calling thread builds while the worker is on another set are the last ones,
/// though the worker's build ends after them. Started from older bands it
/// would render the same, after sampling every band again.
#[test]
fn a_build_starts_from_the_last_bands_made() {
    use crate::live_params::CrossoverType;
    use std::sync::atomic::Ordering;
    let mut r = build_table_renderer(true, true);
    let control = r.renderer_control();
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(FLAKY_BUILDS));
    control.register_backend(Box::new(FlakyFactory(Arc::clone(&mode))));
    control.live.write().backend_id = "flaky".to_string();
    let republish = || {
        control.bump_geometry_generation();
        let topology = control
            .prepare_topology_rebuild()
            .expect("plan")
            .build_topology_reusing(Some(&control.active_topology()))
            .expect("topology");
        control.publish_topology(topology);
    };
    let wait = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    };
    let pcm = vec![0.25f32; 40];
    let engines = |r: &SpatialRenderer| -> Vec<_> {
        let bands = &r.speaker_stage.render_bands;
        bands.iter().map(|b| b.engine().cloned().unwrap()).collect()
    };
    // The other crossover, by the worker: it takes `last` over.
    let assert_takes_over =
        |r: &mut SpatialRenderer, last: &[Arc<crate::render_backend::PreparedRenderEngine>]| {
            let builds = r.speaker_stage_builds();
            let mut live = control.live.write();
            live.options.crossover_type = match live.options.crossover_type {
                CrossoverType::Lr4 => CrossoverType::Fir,
                CrossoverType::Fir => CrossoverType::Lr4,
            };
            drop(live);
            settle(r, &pcm);
            assert_eq!(r.speaker_stage_builds(), builds + 1);
            let shared = engines(r);
            assert_eq!(shared.len(), last.len());
            assert!(shared.iter().zip(last).all(|(a, b)| Arc::ptr_eq(a, b)));
        };
    republish();
    settle(&mut r, &pcm);
    let built = engines(&r);
    assert!(built.len() > 1, "a crossover");
    assert_takes_over(&mut r, &built);

    // The worker held on one topology, the next built here and seeded.
    let answered = r.speaker_stage.worker_answered();
    mode.store(FLAKY_WAITS, Ordering::Relaxed);
    republish();
    r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
    wait("the worker never started", &|| {
        mode.load(Ordering::Relaxed) == FLAKY_WAITING
    });
    republish();
    r.prepare_speaker_stage().expect("built here");
    let seeded = engines(&r);
    mode.store(FLAKY_BUILDS, Ordering::Relaxed);
    wait("the worker never answered", &|| {
        r.speaker_stage.worker_answered() > answered
    });

    assert_takes_over(&mut r, &seeded);
}

/// In cascaded binaural mode the virtual speakers stand where the installed
/// bands place them. After a speaker move the bands of the previous layout
/// render on until the worker's set lands, and for good if it cannot be built:
/// the geometry binauralised must be theirs all that time, not the published
/// one, or gains computed for one placement feed sources standing at another.
#[test]
fn the_cascade_geometry_follows_the_installed_bands() {
    use std::sync::atomic::Ordering;
    let mut r = build_cascade_test_renderer(LiveEvaluationMode::PrecomputedCartesian, false);
    {
        let mut live = r.control.live.write();
        live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
        live.binaural.mode = crate::live_params::BinauralMode::Cascaded;
    }
    let control = r.renderer_control();
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(FLAKY_BUILDS));
    control.register_backend(Box::new(FlakyFactory(Arc::clone(&mode))));
    control.live.write().backend_id = "flaky".to_string();

    let pcm = vec![0.25f32; 40];
    // A speaker moved in Studio: the recompute publishes the topology while
    // the backend still works, then the band build meets `then`.
    let publish_move_then = |then: u8| {
        mode.store(FLAKY_BUILDS, Ordering::Relaxed);
        control.with_editable_layout(|layout| layout.speakers[0].x -= 0.05);
        control.bump_geometry_generation();
        let plan = control.prepare_topology_rebuild().expect("plan");
        let topology = plan
            .build_topology_reusing(Some(&control.active_topology()))
            .expect("topology");
        mode.store(then, Ordering::Relaxed);
        control.publish_topology(topology);
    };
    let positions = |r: &SpatialRenderer| r.speaker_stage.virtual_speakers.bin_pos.clone();
    let engine =
        |r: &SpatialRenderer| Arc::clone(r.speaker_stage.render_bands[0].engine().expect("engine"));

    r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
    let (first_positions, first_engine) = (positions(&r), engine(&r));

    // A move the worker builds. On the frame after the publish the previous
    // bands still render, onto virtual speakers that have not moved.
    publish_move_then(FLAKY_BUILDS);
    r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
    assert!(r.speaker_stage_rebuild_pending());
    assert!(Arc::ptr_eq(&first_engine, &engine(&r)));
    assert_eq!(positions(&r), first_positions);
    // They move with the bands.
    settle(&mut r, &pcm);
    assert!(!Arc::ptr_eq(&first_engine, &engine(&r)));
    let moved = positions(&r);
    assert_ne!(moved, first_positions);

    // A move whose bands cannot be built: neither changes.
    let moved_engine = engine(&r);
    publish_move_then(FLAKY_FAILS);
    settle(&mut r, &pcm);
    assert!(r.speaker_stage_rebuild_failed());
    r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
    assert!(Arc::ptr_eq(&moved_engine, &engine(&r)));
    assert_eq!(positions(&r), moved);

    // The next move that builds brings both to the published layout.
    publish_move_then(FLAKY_BUILDS);
    settle(&mut r, &pcm);
    assert!(!Arc::ptr_eq(&moved_engine, &engine(&r)));
    let published = &control.active_topology().speaker_layout.speakers[0];
    assert_eq!(positions(&r)[0][0], published.x as f64);
}

/// The band gain models are recorded under the geometry generation of the
/// topology they are cut from, not the one the control has reached when they
/// are built. An edit made after a topology was published and before its
/// bands were built (the worker was busy, or simply the frame had not come)
/// has bumped the control already: recorded under that generation, the bands
/// of the old layout would be reused as they are for the topology of that
/// edit, and the last speaker move would never reach the audio.
#[test]
fn bands_built_after_a_later_edit_are_not_reused_for_it() {
    let mut r = build_table_renderer(true, false);
    let control = r.renderer_control();
    let band_model = |r: &SpatialRenderer| {
        r.speaker_stage.render_bands[0]
            .engine()
            .expect("band engine")
            .decorated_model()
            .expect("model")
    };
    let recompute = || {
        let plan = control.prepare_topology_rebuild().expect("plan");
        plan.build_topology_reusing(Some(&control.active_topology()))
            .expect("topology")
    };

    // A first edit, published.
    control.bump_geometry_generation();
    control.publish_topology(recompute());
    // A second one lands before the stage has built the bands of the first.
    control.bump_geometry_generation();
    r.prepare_speaker_stage().unwrap();
    let first_edit = band_model(&r);

    // Its own topology: the bands are built anew.
    control.publish_topology(recompute());
    r.prepare_speaker_stage().unwrap();
    assert!(
        !Arc::ptr_eq(&first_edit, &band_model(&r)),
        "the bands of the second edit reuse the gain model of the first"
    );

    // Whereas an evaluation-only recompute, at the same generation, does
    // reuse it.
    let second_edit = band_model(&r);
    control.publish_topology(recompute());
    r.prepare_speaker_stage().unwrap();
    assert!(Arc::ptr_eq(&second_edit, &band_model(&r)));
}

/// A sample-rate change rebuilds everything timed in samples, the crossover
/// bank among it, but takes the band engines over: a gain table does not
/// depend on the rate. A host that prepared the stage before it knew the
/// stream's rate (the CLI always does) would otherwise sample every table a
/// second time, on the first frame.
#[test]
fn a_sample_rate_change_takes_the_band_engines_over() {
    let mut r = build_table_renderer(true, true);
    let engines = |r: &SpatialRenderer| -> Vec<_> {
        r.speaker_stage
            .render_bands
            .iter()
            .map(|band| Arc::clone(band.engine().expect("band engine")))
            .collect()
    };
    let before = engines(&r);
    assert!(before.len() > 1, "a crossover layout");
    let builds = r.speaker_stage_builds();
    let sampled = crate::backend_registry::tables_sampled_on_this_thread();

    r.set_sample_rate(96_000).unwrap();
    assert!(
        r.speaker_stage.crossover_filter_bank.is_none(),
        "the stage is rebuilt by the next frame"
    );
    let pcm = vec![0.0f32; 40];
    r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();

    assert_eq!(r.speaker_stage_builds(), builds + 1);
    assert_eq!(
        crate::backend_registry::tables_sampled_on_this_thread(),
        sampled,
        "no gain table is sampled again"
    );
    let after = engines(&r);
    assert_eq!(before.len(), after.len());
    assert!(
        before.iter().zip(&after).all(|(a, b)| Arc::ptr_eq(a, b)),
        "the band engines are the same"
    );
    assert!(r.speaker_stage.unified_table.is_some());
    assert!(r.speaker_stage.crossover_filter_bank.is_some());
    assert_eq!(
        r.control
            .crossover_info()
            .expect("crossover info")
            .sample_rate,
        96_000,
        "the bank is built for the new rate"
    );
}

/// Synchronous stage builds (offline renders): a source change is live on the
/// frame that requests it, and the setting survives the stage rebuild a
/// sample-rate change does. Without it the build is the worker's, held here:
/// the frame does not wait for it and still renders the old grid.
#[test]
fn synchronous_stage_builds_land_on_the_requesting_frame() {
    let first_frame_pending = |synchronous: bool| {
        let mut r = build_cascade_test_renderer(LiveEvaluationMode::PrecomputedCartesian, false);
        r.set_synchronous_stage_builds(synchronous);
        r.set_sample_rate(44_100).unwrap();
        {
            let mut live = r.control.live.write();
            live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
            live.binaural.hrir_source = crate::binaural::HrirSource::Synthetic;
        }
        let _held = r.binaural.hold_builds();
        let pcm = vec![0.0f32; 40];
        r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
        r.binaural_rebuild_pending()
    };
    assert!(
        !first_frame_pending(true),
        "a synchronous build is live on the frame that asked for it"
    );
    assert!(
        first_frame_pending(false),
        "the live path hands the build to the worker"
    );
}
