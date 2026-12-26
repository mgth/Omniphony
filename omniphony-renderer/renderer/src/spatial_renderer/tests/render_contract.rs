//! What building a renderer and calling `render_frame` guarantee: defaults,
//! limits, hostile input, and the state of the calling thread.

use super::*;

#[test]
fn test_renderer_creation() {
    let layout = SpeakerLayout::preset("7.1.4").unwrap();
    let renderer = SpatialRenderer::new(RendererSpec {
        table_mode: VbapTableMode::Polar,
        vbap_position_interpolation: false,
        preferred_evaluation_mode: PreferredEvaluationMode::PrecomputedPolar,
        initial_evaluation_mode: LiveEvaluationMode::PrecomputedPolar,
        cartesian_default_x_size: 31,
        cartesian_default_y_size: 31,
        cartesian_default_z_size: 15,
        cartesian_default_z_neg_size: 15,
        ..test_support::spec(layout)
    });

    assert!(renderer.is_ok());

    let renderer = renderer.unwrap();
    assert_eq!(renderer.num_speakers(), 12);
}

/// After claiming the FP environment, subnormal arithmetic must flush to
/// zero on this thread (issue #154) — without FTZ/DAZ the product below
/// stays a nonzero subnormal.
#[test]
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn render_thread_flushes_denormals() {
    ensure_denormals_flushed();
    // MIN_POSITIVE is the smallest *normal*; dividing it makes a subnormal.
    let tiny = std::hint::black_box(f32::MIN_POSITIVE) / std::hint::black_box(4.0f32);
    let prod = std::hint::black_box(tiny) * std::hint::black_box(1.0f32);
    assert_eq!(
        prod, 0.0,
        "subnormals must flush to zero on the render thread (got {prod:e})"
    );
}

/// A layout wider than the 24 speakers the renderer's gain sets used to hold
/// (#745) builds and renders like any other: domes of 25 to 256 speakers, 80
/// and 128 among them, from gain tables (cartesian, polar) and from gains
/// computed live, in every ramp mode, with and without a crossover. An object
/// taken to each speaker in turn reaches every speaker of the layout, and
/// what each speaker plays is the object's signal at the gain the renderer
/// reports for it.
#[test]
fn a_layout_wider_than_24_speakers_renders() {
    use crate::test_support::{dome_direction, dome_layout};
    const BLOCK: usize = 64;
    let cartesian = LiveEvaluationMode::PrecomputedCartesian;
    let polar = LiveEvaluationMode::PrecomputedPolar;
    let realtime = LiveEvaluationMode::Realtime;
    for (n, crossover, ramp_mode, evaluation) in [
        (25, false, RampMode::Frame, cartesian),
        (32, false, RampMode::Sample, realtime),
        (64, true, RampMode::Interp, cartesian),
        (80, false, RampMode::Frame, polar),
        (80, true, RampMode::Sample, cartesian),
        (128, false, RampMode::Interp, realtime),
        (128, true, RampMode::Frame, polar),
        (128, true, RampMode::Sample, cartesian),
        (256, true, RampMode::Sample, cartesian),
    ] {
        let context = |step: usize| {
            format!(
                "{n} speakers, crossover {crossover}, {ramp_mode:?}, {evaluation:?}, step {step}"
            )
        };
        let mut layout = dome_layout(n);
        if crossover {
            // Band-limited speakers: the objects go through the crossover
            // and the unified table. Everything above ear level, as in a
            // room whose height speakers are the small ones.
            for speaker in &mut layout.speakers {
                speaker.freq_low = match speaker.elevation {
                    e if e > 40.0 => Some(200.0),
                    e if e > 10.0 => Some(80.0),
                    _ => None,
                };
            }
        }
        let polar_table = evaluation == polar;
        let base = test_support::spec(layout);
        let mut r = SpatialRenderer::new(RendererSpec {
            // The dome has a ring below the floor.
            allow_negative_z: true,
            // A unit room: an object in the direction of a speaker is at
            // that speaker, not where the room ratios would take it.
            room_ratio: [1.0, 1.0, 1.0],
            room_ratio_rear: 1.0,
            room_ratio_lower: 1.0,
            table_mode: if polar_table {
                VbapTableMode::Polar
            } else {
                base.table_mode
            },
            // A 2° polar grid: at 1° a single band of 128 speakers is past
            // the table budget (`MAX_EVALUATION_TABLE_BYTES`), which is
            // about the grid, not about the width of the layout.
            az_res_deg: 2,
            el_res_deg: 2,
            preferred_evaluation_mode: if polar_table {
                PreferredEvaluationMode::PrecomputedPolar
            } else {
                PreferredEvaluationMode::PrecomputedCartesian
            },
            initial_evaluation_mode: evaluation,
            ..base
        })
        .unwrap_or_else(|e| panic!("{}: {e:#}", context(0)));
        r.set_synchronous_stage_builds(true);
        let control = r.renderer_control();
        control.live.write().options.ramp_mode = ramp_mode;
        if evaluation == realtime {
            // As a host does when its config asks for it: the mode, then the
            // topology rebuilt for it.
            control.live.write().set_evaluation_mode(realtime);
            let topology = control
                .prepare_topology_rebuild()
                .expect("rebuild plan")
                .build_topology()
                .unwrap_or_else(|e| panic!("{}: {e:#}", context(0)));
            control.publish_topology(topology);
        }
        let pcm = noise_block(1, BLOCK, n);
        // The object, in the direction of loudspeaker `speaker`.
        let at = |speaker: usize| {
            let (azimuth, elevation) = dome_direction(speaker, n);
            let (x, y, z) = crate::spatial_vbap::spherical_to_adm(azimuth, elevation, 1.0);
            [SpatialChannelEvent {
                channel_idx: 0,
                is_bed: false,
                gain_db: Some(0.0),
                ramp_length: Some(0),
                size: Some([0.0; 3]),
                position: Some([x as f64, y as f64, z as f64]),
                sample_pos: Some(0),
                object_id: None,
            }]
        };
        // Let the object's gain slew settle at unity before anything is
        // measured: a quarter of a second.
        let mut samples = Vec::new();
        for block in 0..48_000 / 4 / BLOCK {
            let events = at(0);
            let events: &[SpatialChannelEvent] = if block == 0 { &events } else { &[] };
            samples = r
                .render_frame(&pcm, 1, events, samples, false)
                .expect("render")
                .samples;
        }
        assert_eq!(
            control.active_topology().backend.evaluation_mode().as_str(),
            evaluation.as_str(),
            "{}",
            context(0)
        );
        let mut heard = vec![false; n];
        for step in 0..n {
            let events = at(step);
            let mut frame = r
                .render_frame(&pcm, 1, &events, samples, true)
                .expect("render");
            // Two more blocks on that position: the gains hold across the
            // last one in every ramp mode.
            for _ in 0..2 {
                frame = r
                    .render_frame(&pcm, 1, &[], frame.samples, true)
                    .expect("render");
            }
            assert_eq!(frame.n_channels, n, "{}", context(step));
            assert_eq!(frame.samples.len(), BLOCK * n, "{}", context(step));
            let (_, gains) = frame
                .object_gains
                .iter()
                .find(|(channel, _)| *channel == 0)
                .unwrap_or_else(|| panic!("{}: no metered gains", context(step)));
            assert_eq!(gains.len(), n, "{}", context(step));
            assert!(
                gains.iter().all(|gain| gain.is_finite() && *gain >= 0.0),
                "{}: {gains:?}",
                context(step)
            );
            // The object is on that speaker: it plays there.
            assert!(
                gains[step] > 0.0,
                "{}: no gain on the speaker the object is at: {gains:?}",
                context(step)
            );
            for (speaker, heard) in heard.iter_mut().enumerate() {
                let peak = frame
                    .samples
                    .chunks_exact(n)
                    .map(|sample| sample[speaker].abs())
                    .fold(0.0f32, f32::max);
                assert!(peak.is_finite(), "{}", context(step));
                // A speaker plays if and only if the object has gain on it.
                assert_eq!(
                    peak > 0.0,
                    gains[speaker] > 0.0,
                    "{}: speaker {speaker} peaks at {peak} with gain {}",
                    context(step),
                    gains[speaker]
                );
                *heard |= peak > 0.0;
                if !crossover {
                    // One band, no delay, unit master gain: the speaker's
                    // signal is the object's, times its gain.
                    for (sample, input) in frame.samples.chunks_exact(n).zip(&pcm) {
                        assert!(
                            (sample[speaker] - input * gains[speaker]).abs() <= 1e-5,
                            "{}: speaker {speaker} plays {} for {input} at gain {}",
                            context(step),
                            sample[speaker],
                            gains[speaker]
                        );
                    }
                }
            }
            samples = frame.samples;
        }
        let silent: Vec<usize> = (0..n).filter(|speaker| !heard[*speaker]).collect();
        assert!(
            silent.is_empty(),
            "{}: speakers {silent:?} never played",
            context(n)
        );
    }
}

/// What a decoder or a bridge hands `render_frame` is not to be trusted: no
/// channel, a buffer that is not a whole number of frames, an event for a
/// channel that does not exist (up to the last index), a position, size or
/// gain that is NaN or infinite, a ramp of four billion samples. Each is answered with an error
/// or with finite output — never a panic, never NaN on a speaker — and the
/// renderer renders normally afterwards. (Non-finite PCM is not among them:
/// the engine hands over integer PCM from the bridge ABI, finite by
/// construction, and checking every sample here would cost the hot loop.)
#[test]
fn hostile_render_inputs_never_panic_or_reach_the_output_as_nan() {
    let mut r = renderer_for_layout(SpeakerLayout::preset("7.1.4").unwrap());
    let object = |position: [f64; 3]| SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(0),
        size: Some([0.0, 0.0, 0.0]),
        position: Some(position),
        sample_pos: Some(0),
        object_id: None,
    };
    let nan = f64::NAN;
    let inf = f64::INFINITY;
    let mut events: Vec<(&str, Vec<SpatialChannelEvent>)> = vec![
        ("NaN position", vec![object([nan, nan, nan])]),
        ("infinite position", vec![object([inf, -inf, inf])]),
        ("huge position", vec![object([1e30, -1e30, 1e30])]),
        (
            "NaN size",
            vec![SpatialChannelEvent {
                size: Some([f32::NAN; 3]),
                ..object([0.0, 1.0, 0.0])
            }],
        ),
        (
            "NaN gain",
            vec![SpatialChannelEvent {
                gain_db: Some(f32::NAN),
                ..object([0.0, 1.0, 0.0])
            }],
        ),
        (
            "infinite gain",
            vec![SpatialChannelEvent {
                gain_db: Some(f32::INFINITY),
                ..object([0.0, 1.0, 0.0])
            }],
        ),
        (
            "endless ramp",
            vec![SpatialChannelEvent {
                ramp_length: Some(u32::MAX),
                ..object([1.0, 0.0, 0.0])
            }],
        ),
        (
            "far sample position",
            vec![SpatialChannelEvent {
                sample_pos: Some(u64::MAX),
                ..object([0.0, 1.0, 0.0])
            }],
        ),
        (
            "unknown channel",
            vec![SpatialChannelEvent {
                channel_idx: 99,
                ..object([0.0, 1.0, 0.0])
            }],
        ),
        (
            "channel one billion",
            vec![SpatialChannelEvent {
                channel_idx: 1_000_000_000,
                ..object([0.0, 1.0, 0.0])
            }],
        ),
        (
            "last channel index",
            vec![SpatialChannelEvent {
                channel_idx: usize::MAX,
                ..object([0.0, 1.0, 0.0])
            }],
        ),
    ];
    events.push(("no event", Vec::new()));
    let buffers: Vec<(&str, Vec<f32>, usize)> = vec![
        ("one channel", noise_block(1, 480, 0), 1),
        ("empty", Vec::new(), 1),
        ("no channel", noise_block(1, 480, 1), 0),
        ("partial frame", noise_block(1, 7, 2), 2),
    ];
    for (what_events, evs) in &events {
        for (what_pcm, pcm, channels) in &buffers {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                r.render_frame(pcm, *channels, evs, Vec::new(), false)
            }));
            let case = format!("{what_events} / {what_pcm}");
            let Ok(result) = outcome else {
                panic!("{case}: render_frame panicked");
            };
            if let Ok(frame) = result {
                assert!(
                    frame.samples.iter().all(|s| s.is_finite()),
                    "{case}: non-finite output"
                );
            }
        }
    }
    // And the renderer is still a renderer.
    let after = r
        .render_frame(
            &noise_block(1, 480, 9),
            1,
            &[object([0.0, 1.0, 0.0])],
            Vec::new(),
            false,
        )
        .expect("a normal frame after the hostile ones");
    assert!(after.samples.iter().all(|s| s.is_finite()));
    assert!(
        after.samples.iter().any(|&s| s != 0.0),
        "it still renders sound"
    );
}

/// The monitoring cadences fall back to the *host's* default, not to a literal
/// living in whichever code path happens to re-seed them.
///
/// This is a regression test for a shipped bug: the CLI host booted its meters
/// at 50 Hz, but the shared runtime seed — replayed wholesale by the live
/// profile switch — carried the embedded host's 10 Hz. Switching profile on the
/// CLI therefore dropped the cadence to a fifth, silently, with the only symptom
/// being Studio's meters going choppy.
#[test]
fn cadences_fall_back_to_the_host_default() {
    let layout = SpeakerLayout::preset("7.1.4").unwrap();
    let renderer = SpatialRenderer::new(RendererSpec {
        table_mode: VbapTableMode::Cartesian {
            x_size: 9,
            y_size: 9,
            z_size: 5,
            z_neg_size: 5,
        },
        vbap_position_interpolation: false,
        cartesian_default_x_size: 9,
        cartesian_default_y_size: 9,
        cartesian_default_z_size: 5,
        cartesian_default_z_neg_size: 5,
        ..test_support::spec(layout)
    })
    .unwrap();
    let control = renderer.renderer_control();

    // An embedded host declares a slower cadence, then seeds from a config
    // that says nothing about it.
    control.set_cadence_defaults_hz(10.0, 10.0);
    control.seed_cadences_from_config(None, None);
    assert_eq!(control.meter_rate_hz(), 10.0);
    assert_eq!(control.diag_rate_hz(), 10.0);

    // A host that wants faster monitoring keeps it across a re-seed — this is
    // the assertion that used to fail, because the re-seed carried 10 Hz.
    control.set_cadence_defaults_hz(50.0, 50.0);
    control.seed_cadences_from_config(None, None);
    assert_eq!(control.meter_rate_hz(), 50.0);
    assert_eq!(control.diag_rate_hz(), 50.0);

    // A config that does declare a cadence still wins over the host default.
    control.seed_cadences_from_config(Some(25.0), Some(4.0));
    assert_eq!(control.meter_rate_hz(), 25.0);
    assert_eq!(control.diag_rate_hz(), 4.0);

    // And the declared default survives a config-driven seed, so the *next*
    // profile switch still lands on the host's value rather than the last
    // config's.
    control.seed_cadences_from_config(None, None);
    assert_eq!(control.meter_rate_hz(), 50.0);
    assert_eq!(control.diag_rate_hz(), 50.0);
}

/// A donated buffer is cleared and resized, so handing back a *used* one is
/// identical to handing over a fresh one.
///
/// The embedded host relies on this to pool its output buffers instead of
/// allocating one per rendered block. If `render_frame` ever appended to the
/// donated buffer rather than clearing it, or trusted its existing length, the
/// symptom would be stale audio from two frames ago rather than a crash — so it
/// is worth pinning rather than assuming.
#[test]
fn a_recycled_output_buffer_renders_identically_to_a_fresh_one() {
    fn build() -> SpatialRenderer {
        SpatialRenderer::new(RendererSpec {
            table_mode: VbapTableMode::Cartesian {
                x_size: 9,
                y_size: 9,
                z_size: 5,
                z_neg_size: 5,
            },
            vbap_position_interpolation: false,
            cartesian_default_x_size: 9,
            cartesian_default_y_size: 9,
            cartesian_default_z_size: 5,
            cartesian_default_z_neg_size: 5,
            ..test_support::spec(SpeakerLayout::preset("7.1.4").unwrap())
        })
        .unwrap()
    }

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

    let fresh = build()
        .render_frame(&pcm, 1, &event, Vec::new(), false)
        .unwrap();

    // Deliberately hostile: non-zero content, and a length that is both wrong
    // and longer than what this frame needs.
    let dirty = vec![-7.5f32; fresh.samples.len() * 3 + 11];
    let recycled = build().render_frame(&pcm, 1, &event, dirty, false).unwrap();

    assert_eq!(
        recycled.samples.len(),
        fresh.samples.len(),
        "the donated buffer must be resized to this frame, not left long"
    );
    assert_eq!(
        recycled.samples, fresh.samples,
        "no sample of the previous contents may survive into the render"
    );
}
