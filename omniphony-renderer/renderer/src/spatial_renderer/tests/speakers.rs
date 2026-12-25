//! The controls of one output: gain, mute, delay, correction filter, and the
//! test signals and sweeps that single it out.

use super::*;

/// Render one object between two speakers on the plain 7.1.4 layout, after
/// `setup` has set the per-speaker live params, and return each speaker's
/// signal over the blocks after a settling run (identical input every time).
fn per_speaker_streams(setup: impl Fn(&RendererControl)) -> Vec<Vec<f32>> {
    const BLOCK: usize = 480;
    const SETTLE: usize = 20;
    const KEEP: usize = 10;
    let mut r = renderer_for_layout(SpeakerLayout::preset("7.1.4").unwrap());
    let control = r.renderer_control();
    setup(&control);
    control.mark_speaker_params_dirty();
    let event = SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(0),
        size: Some([0.0, 0.0, 0.0]),
        position: Some([-0.4, 1.0, 0.0]),
        sample_pos: Some(0),
        object_id: None,
    };
    let mut streams: Vec<Vec<f32>> = Vec::new();
    for block in 0..SETTLE + KEEP {
        let pcm = noise_block(1, BLOCK, block);
        let events = if block == 0 {
            std::slice::from_ref(&event)
        } else {
            &[]
        };
        let out = r.render_frame(&pcm, 1, events, Vec::new(), false).unwrap();
        let n = out.n_channels;
        streams.resize(n, Vec::new());
        if block >= SETTLE {
            for (spk, stream) in streams.iter_mut().enumerate() {
                stream.extend(out.samples.iter().skip(spk).step_by(n).copied());
            }
        }
    }
    streams
}

/// The output stage's per-speaker controls — gain, mute, delay — act on
/// their speaker and on nothing else. Measured against the same render with
/// no override: the object lands on two speakers, and each control is set on
/// the louder one while the other must come out bit-identical.
#[test]
fn per_speaker_gain_mute_and_delay_shape_only_their_speaker() {
    let reference = per_speaker_streams(|_| {});
    let mut by_energy: Vec<usize> = (0..reference.len()).collect();
    by_energy.sort_by(|&a, &b| energy(&reference[b]).total_cmp(&energy(&reference[a])));
    let (target, other) = (by_energy[0], by_energy[1]);
    assert!(
        energy(&reference[other]) > 1e-3 * energy(&reference[target]),
        "the object must land on two speakers for the comparison to mean anything"
    );
    let set = |f: fn(&mut crate::live_params::SpeakerLiveParams)| {
        per_speaker_streams(move |control| {
            f(control.live.write().speakers.entry(target).or_default())
        })
    };
    let untouched = |streams: &[Vec<f32>], what: &str| {
        for (spk, stream) in streams.iter().enumerate() {
            if spk != target {
                assert_eq!(stream, &reference[spk], "{what} changed speaker {spk}");
            }
        }
    };

    let halved = set(|p| p.gain = 0.5);
    untouched(&halved, "a gain");
    for (got, want) in halved[target].iter().zip(&reference[target]) {
        assert!(
            (got - 0.5 * want).abs() <= 1e-6,
            "gain 0.5: {got} vs {want}"
        );
    }

    let muted = set(|p| {
        p.gain = 0.5;
        p.muted = true;
    });
    untouched(&muted, "a mute");
    assert!(
        muted[target].iter().all(|&s| s == 0.0),
        "a muted speaker is silent"
    );

    // 1 ms at 48 kHz: the speaker's signal, 48 samples later.
    let delayed = set(|p| p.delay_ms = 1.0);
    untouched(&delayed, "a delay");
    let shift = 48;
    for (n, (got, want)) in delayed[target][shift..]
        .iter()
        .zip(&reference[target])
        .enumerate()
    {
        assert!(
            (got - want).abs() <= 1e-5,
            "delay: sample {n}: {got} vs {want}"
        );
    }
    assert!(energy(&delayed[target]) > 0.5 * energy(&reference[target]));
}

/// The test signal must reach only the speaker under test.
///
/// A speaker test that bleeds into its neighbours is worse than none: the whole
/// point is to answer "is THIS the speaker I think it is".
#[test]
fn speaker_test_reaches_only_the_speaker_under_test() {
    let mut r = crossover_renderer();
    let frames = 512;
    let pcm = vec![0.0f32; frames]; // silent programme, so anything heard is the test
    let target = 1usize;

    r.control.live.write().speaker_test = Some(crate::live_params::SpeakerTest {
        speaker_idx: target,
        level: 0.1,
        isolation: crate::live_params::TestIsolation::TestOnly,
    });

    let out = r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
    let n = out.n_channels;
    for spk in 0..n {
        let energy: f32 = (0..frames).map(|f| out.samples[f * n + spk].abs()).sum();
        if spk == target {
            assert!(
                energy > 0.0,
                "the speaker under test must receive the signal"
            );
        } else {
            assert_eq!(
                energy, 0.0,
                "speaker {spk} must stay silent during the test"
            );
        }
    }
}

/// The signal must be band-limited to what the speaker reproduces.
///
/// Measured by how fast the waveform moves, not by how much energy it carries.
/// Total energy is the wrong discriminator here and was tried first: pink noise
/// carries equal energy per octave, so a sub covering 2-3 octaves and a tweeter
/// covering 3.6 land within a factor of 1.4 of each other even when the filter
/// works perfectly — a threshold tight enough to catch a bug would also fail on
/// correct output.
///
/// The mean sample-to-sample step, normalised by amplitude, separates them
/// cleanly instead: a signal low-passed at 80 Hz barely changes between
/// consecutive samples at 48 kHz, while one high-passed at 2 kHz changes a lot.
/// A regression that skipped band assignment would send identical full-range
/// noise to both and the two figures would converge.
#[test]
fn speaker_test_is_limited_to_the_speakers_bands() {
    let frames = 4096;
    let pcm = vec![0.0f32; frames];

    let slew_ratio_for = |idx: usize| -> f32 {
        let mut r = crossover_renderer();
        r.control.live.write().speaker_test = Some(crate::live_params::SpeakerTest {
            speaker_idx: idx,
            level: 0.1,
            isolation: crate::live_params::TestIsolation::TestOnly,
        });
        let out = r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
        let n = out.n_channels;
        let ch: Vec<f32> = (0..frames).map(|f| out.samples[f * n + idx]).collect();
        let amp: f32 = ch.iter().map(|s| s.abs()).sum::<f32>() / frames as f32;
        let step: f32 =
            ch.windows(2).map(|w| (w[1] - w[0]).abs()).sum::<f32>() / (frames - 1) as f32;
        assert!(amp > 0.0, "speaker {idx} produced no signal");
        step / amp
    };

    let sub = slew_ratio_for(0);
    let top = slew_ratio_for(2);
    assert!(
        sub < top * 0.25,
        "the sub's band must move far more slowly than the tweeter's \
         (sub {sub:.4}, top {top:.4})"
    );
}

/// A direct (non-spatialized) speaker must still produce a test signal when a
/// crossover is active.
///
/// Band membership is computed over spatialized speakers only, so a direct
/// speaker appears in no band; the original band-summing injection summed
/// nothing for it and the test was silent. A direct speaker that declares no
/// frequency range plays the test unfiltered (programme audio reaches it by
/// bypassing the filter bank, and nothing says what to cut) — asserted by
/// comparing its slew ratio against the sub's: identical low-passed noise on
/// both would mean the fallback did not engage.
#[test]
fn speaker_test_reaches_a_direct_speaker_despite_the_crossover() {
    let frames = 4096;
    let pcm = vec![0.0f32; frames];

    // The fixture is the 7.1.4 preset: speaker 3 is the LFE, the preset's one
    // non-spatialized speaker.
    assert!(!SpeakerLayout::preset("7.1.4").unwrap().speakers[3].spatialize);

    let channel_for = |idx: usize| -> Vec<f32> {
        let mut r = crossover_renderer();
        r.control.live.write().speaker_test = Some(crate::live_params::SpeakerTest {
            speaker_idx: idx,
            level: 0.1,
            isolation: crate::live_params::TestIsolation::TestOnly,
        });
        let out = r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
        let n = out.n_channels;
        (0..frames).map(|f| out.samples[f * n + idx]).collect()
    };

    let direct = channel_for(3);
    let amp: f32 = direct.iter().map(|s| s.abs()).sum::<f32>() / frames as f32;
    assert!(
        amp > 0.0,
        "the direct (non-spatialized) speaker must produce a test signal"
    );

    // Unfiltered, not accidentally low-passed: full-range noise slews far
    // faster than the sub's 80 Hz band.
    let sub = channel_for(0);
    let slew = |ch: &[f32]| -> f32 {
        let amp: f32 = ch.iter().map(|s| s.abs()).sum::<f32>() / ch.len() as f32;
        let step: f32 =
            ch.windows(2).map(|w| (w[1] - w[0]).abs()).sum::<f32>() / (ch.len() - 1) as f32;
        step / amp
    };
    assert!(
        slew(&direct) > slew(&sub) * 4.0,
        "the direct speaker's test must be full-range, not band-limited \
         (direct {:.4}, sub {:.4})",
        slew(&direct),
        slew(&sub)
    );
}

/// A direct speaker that declares a frequency range gets a band-limited test,
/// even though it belongs to no crossover band.
///
/// Programme audio bypasses the filter bank on its way to a direct speaker,
/// but `freq_low`/`freq_high` still describe what it can reproduce — a
/// direct-routed sub must not be fed full-range noise. The injection builds a
/// dedicated LR4 split at the speaker's own edges instead. Asserted like
/// `speaker_test_is_limited_to_the_speakers_bands`: a direct sub cut at 80 Hz
/// must slew like the spatialized sub's band, far below the tweeter's.
#[test]
fn a_direct_speakers_test_honours_its_declared_frequency_range() {
    let frames = 4096;
    let pcm = vec![0.0f32; frames];

    let channel_for = |idx: usize, freq_high: Option<f32>| -> Vec<f32> {
        let mut layout = SpeakerLayout::preset("7.1.4").unwrap();
        layout.speakers[0].freq_low = None;
        layout.speakers[0].freq_high = Some(80.0);
        layout.speakers[1].freq_low = Some(80.0);
        layout.speakers[1].freq_high = Some(2000.0);
        layout.speakers[2].freq_low = Some(2000.0);
        layout.speakers[2].freq_high = None;
        // Speaker 3 is the LFE, the preset's one non-spatialized speaker.
        assert!(!layout.speakers[3].spatialize);
        layout.speakers[3].freq_high = freq_high;
        let mut r = renderer_for_layout(layout);
        r.control.live.write().speaker_test = Some(crate::live_params::SpeakerTest {
            speaker_idx: idx,
            level: 0.1,
            isolation: crate::live_params::TestIsolation::TestOnly,
        });
        let out = r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
        let n = out.n_channels;
        (0..frames).map(|f| out.samples[f * n + idx]).collect()
    };

    let slew = |ch: &[f32]| -> f32 {
        let amp: f32 = ch.iter().map(|s| s.abs()).sum::<f32>() / ch.len() as f32;
        assert!(amp > 0.0, "speaker produced no test signal");
        let step: f32 =
            ch.windows(2).map(|w| (w[1] - w[0]).abs()).sum::<f32>() / (ch.len() - 1) as f32;
        step / amp
    };

    let direct_sub = slew(&channel_for(3, Some(80.0)));
    let spatial_sub = slew(&channel_for(0, None));
    let top = slew(&channel_for(2, None));

    assert!(
        direct_sub < top * 0.25,
        "a direct speaker cut at 80 Hz must be band-limited, not full-range \
         (direct sub {direct_sub:.4}, top {top:.4})"
    );
    assert!(
        direct_sub < spatial_sub * 2.0 && spatial_sub < direct_sub * 2.0,
        "the direct sub's band must move like the spatialized sub's \
         (direct sub {direct_sub:.4}, spatialized sub {spatial_sub:.4})"
    );
}

/// A test at full scale must not put a single sample past full scale.
///
/// This is the regression guard for the bug that shipped in the original test
/// signal: the level was applied straight to a unit-RMS generator, so it set the
/// *RMS* and the peaks landed a crest factor above it — a -6 dBFS test measured
/// peaks up to +5.9 dBFS on a live 7.1.4 render, which clips on real hardware.
/// Nothing caught it, because a running test deliberately suppresses peak
/// tracking so it cannot drive the auto-gain.
///
/// Asserted at level 1.0 (full scale) rather than a comfortable level so the
/// margin under test is zero: at any lower level a bug of this size could hide.
/// Every speaker is checked, sub through tweeter, because the clamp sits after
/// the band sum and each speaker sums a different set of bands.
#[test]
fn a_full_scale_test_signal_never_exceeds_full_scale() {
    let frames = 8192;
    let pcm = vec![0.0f32; frames];

    for idx in 0..3 {
        let mut r = crossover_renderer();
        r.control.live.write().speaker_test = Some(crate::live_params::SpeakerTest {
            speaker_idx: idx,
            level: 1.0,
            isolation: crate::live_params::TestIsolation::TestOnly,
        });

        let mut peak = 0.0f32;
        let mut heard = 0.0f32;
        // Several blocks: the generator carries state across them, and a long
        // run is exactly where the crest of pink noise grows.
        for _ in 0..8 {
            let out = r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
            for s in &out.samples {
                peak = peak.max(s.abs());
                heard += s.abs();
            }
        }

        assert!(heard > 0.0, "speaker {idx} produced no test signal");
        assert!(
            peak <= 1.0,
            "speaker {idx}: a full-scale test peaked at {peak} — anything above \
             1.0 clips on a real device"
        );
    }
}

/// Clearing the test must stop it, and must not leave the speaker attenuated or
/// the programme suppressed.
#[test]
fn clearing_the_test_restores_normal_output() {
    let mut r = crossover_renderer();
    let frames = 256;
    let pcm = vec![0.0f32; frames];

    r.control.live.write().speaker_test = Some(crate::live_params::SpeakerTest {
        speaker_idx: 1,
        level: 0.1,
        isolation: crate::live_params::TestIsolation::TestOnly,
    });
    let during = r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
    let n = during.n_channels;
    let heard: f32 = (0..frames).map(|f| during.samples[f * n + 1].abs()).sum();
    assert!(heard > 0.0, "the test must be audible while it runs");

    r.control.live.write().speaker_test = None;
    let after = r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
    let silent: f32 = after.samples.iter().map(|s| s.abs()).sum();
    assert_eq!(
        silent, 0.0,
        "with the test cleared and a silent programme the output must be silent"
    );
}

/// A correction filter on one output convolves that speaker's feed after the
/// mix, and every output moves by the stage's latency, which the renderer
/// reports to the host: a bed impulse on the LFE speaker comes out through
/// the filter (half the level, two samples later) one block late.
#[test]
fn output_correction_filters_its_speaker_and_reports_its_latency() {
    const LFE_SPK: usize = 3;
    const IMPULSE_AT: usize = 2_000;
    let dir =
        std::env::temp_dir().join(format!("orender-correction-render-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("lfe.wav");
    std::fs::write(
        &path,
        crate::output_correction::test_wav(48_000, &[0.0, 0.0, 0.5]),
    )
    .unwrap();
    let render = |filtered: bool| -> (Vec<f32>, usize, usize) {
        let mut r = crossover_renderer();
        r.set_synchronous_stage_builds(true);
        r.configure_channel_routing(&[ChannelRoute::Direct(bridge_api::RChannelLabel::LFE)]);
        if filtered {
            let mut sources = vec![None; LFE_SPK + 1];
            sources[LFE_SPK] = Some(crate::output_correction::FilterSource::File(
                path.to_string_lossy().into(),
            ));
            r.control.live.write().output_filters =
                crate::output_correction::OutputFilters::new(sources);
        }
        let events = [SpatialChannelEvent {
            channel_idx: 0,
            is_bed: true,
            gain_db: Some(0.0),
            ramp_length: Some(0),
            size: None,
            position: None,
            sample_pos: Some(0),
            object_id: None,
        }];
        let frame_len = 1_024;
        let mut pcm = vec![0.0f32; 8 * frame_len];
        pcm[IMPULSE_AT] = 1.0;
        let mut samples = Vec::new();
        let mut n = 0;
        for f in 0..8 {
            let ev: &[SpatialChannelEvent] = if f == 0 { &events } else { &[] };
            let out = r
                .render_frame(
                    &pcm[f * frame_len..(f + 1) * frame_len],
                    1,
                    ev,
                    Vec::new(),
                    false,
                )
                .unwrap();
            n = out.n_channels;
            samples.extend_from_slice(&out.samples);
        }
        (samples, n, r.output_latency_samples())
    };
    let (dry, n, dry_latency) = render(false);
    let (wet, _, wet_latency) = render(true);
    let _ = std::fs::remove_dir_all(&dir);
    let block_latency = crate::output_correction::CORRECTION_BLOCK - 1;
    assert_eq!(wet_latency, dry_latency + block_latency);
    let peak = |s: &[f32]| {
        (0..s.len() / n)
            .map(|i| (i, s[i * n + LFE_SPK]))
            .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
            .unwrap()
    };
    let (dry_at, dry_value) = peak(&dry);
    let (wet_at, wet_value) = peak(&wet);
    assert!(dry_value.abs() > 0.1, "the bed reaches the LFE speaker");
    assert_eq!(wet_at, dry_at + block_latency + 2);
    assert!(
        (wet_value - 0.5 * dry_value).abs() < 1e-5,
        "{wet_value} vs {dry_value}"
    );
}

/// A bass-managed measurement sweep (protocol 8) plays as a source at its
/// speaker's position, through the crossover: with the documented
/// bass-management recipe, the subwoofer plays the sweep's low band and the
/// speaker the rest, the other speakers next to nothing. The same sweep sent
/// straight to the speaker (the protocol's default) never reaches the sub.
#[test]
fn a_bass_managed_sweep_plays_through_the_subwoofer_like_programme_audio() {
    use crate::measurement::{Configuration, Route, Signal};
    use std::sync::atomic::Ordering;
    const CUTOFF: f32 = 120.0;
    const LFE_SPK: usize = 3;
    const FL: usize = 0;
    let render = |positioned: bool| -> Vec<(f64, f64)> {
        let mut layout = SpeakerLayout::preset("7.1.4").unwrap();
        for (idx, sp) in layout.speakers.iter_mut().enumerate() {
            if idx == LFE_SPK {
                sp.spatialize = true;
                sp.freq_high = Some(CUTOFF);
            } else {
                sp.freq_low = Some(CUTOFF);
            }
        }
        let mut r = SpatialRenderer::new(test_support::spec(layout)).unwrap();
        let control = r.renderer_control();
        // A first frame settles the topology the signal is prepared for.
        r.render_frame(&[0.0; 1024], 1, &[], Vec::new(), false)
            .unwrap();
        let topology = control.active_topology();
        let speaker = &topology.speaker_layout.speakers[FL];
        let route = if positioned {
            Route::Source([speaker.x as f64, speaker.y as f64, speaker.z as f64])
        } else {
            Route::Direct(FL)
        };
        let now = std::time::Instant::now();
        let signal = Signal::prepare_routes(
            omniphony_osc_contract::measurement::Sweep {
                duration_ms: 1000,
                peak_dbfs: -20.0,
                start_hz: 20.0,
                end_hz: 2000.0,
            },
            FL,
            &[route],
            Configuration {
                sample_rate: 48_000,
                width: topology.speaker_layout.speakers.len(),
                speaker_generation: control.speaker_params_generation.load(Ordering::Acquire),
                geometry_generation: control.geometry_generation.load(Ordering::Acquire),
                master_gain_bits: control.live.read().master_gain.to_bits(),
            },
            now,
        )
        .unwrap();
        control.measurement.install(signal.clone());
        control
            .measurement
            .renew(now, std::time::Duration::from_secs(30));
        let mut energy = vec![(0.0, 0.0); 12];
        // Low and high halves of the sweep, by time (a log sweep from 20 Hz
        // to 2 kHz passes 120 Hz near 39 % of its length).
        let sweep_start = 48_000 / 4;
        let split = sweep_start + 48_000 * 39 / 100;
        let mut frame = 0;
        while signal.state() != omniphony_osc_contract::measurement::SignalState::Completed {
            let out = r
                .render_frame(&[0.0; 1024], 1, &[], Vec::new(), false)
                .unwrap();
            assert_eq!(out.n_channels, 12);
            for (i, f) in out.samples.as_chunks::<12>().0.iter().enumerate() {
                for (spk, &v) in f.iter().enumerate() {
                    let e = (v as f64) * (v as f64);
                    if frame + i < split - 4_800 {
                        energy[spk].0 += e;
                    } else if frame + i > split + 4_800 {
                        energy[spk].1 += e;
                    }
                }
            }
            frame += 1024;
            assert!(frame < 48_000 * 3, "the sweep completes");
        }
        control.measurement.end();
        energy
    };
    let direct = render(false);
    assert!(direct[FL].0 > 1.0 && direct[FL].1 > 1.0, "{direct:?}");
    assert_eq!(
        direct[LFE_SPK],
        (0.0, 0.0),
        "a direct sweep skips the crossover"
    );

    let managed = render(true);
    // Below the cutoff the sub carries the sweep, above it the speaker does.
    assert!(
        managed[LFE_SPK].0 > 10.0 * managed[FL].0,
        "low band: sub {} vs speaker {}",
        managed[LFE_SPK].0,
        managed[FL].0
    );
    assert!(
        managed[FL].1 > 100.0 * managed[LFE_SPK].1,
        "high band: speaker {} vs sub {}",
        managed[FL].1,
        managed[LFE_SPK].1
    );
    // The upper band reaches the speaker at the sweep's level, and no other.
    assert!(
        (managed[FL].1 / direct[FL].1 - 1.0).abs() < 0.1,
        "{} vs {}",
        managed[FL].1,
        direct[FL].1
    );
    for (spk, e) in managed.iter().enumerate() {
        if spk != FL && spk != LFE_SPK {
            assert!(e.1 < 1e-3 * managed[FL].1, "speaker {spk}: {e:?}");
        }
    }
}
