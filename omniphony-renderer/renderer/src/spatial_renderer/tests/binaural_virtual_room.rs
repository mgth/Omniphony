//! The headphone render through virtual speakers (the cascade).

use super::*;

/// The cascaded stage must build its virtual topology lazily on the first
/// active frame, produce stereo, and preserve lateralization: a hard-right
/// object pans onto right-side virtual speakers, whose HRIRs favour the
/// right ear.
#[test]
fn cascaded_binaural_builds_stage_and_lateralizes() {
    let mut r = build_cascade_test_renderer(LiveEvaluationMode::PrecomputedCartesian, false);
    {
        let mut live = r.control.live.write();
        live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
        live.binaural.mode = crate::live_params::BinauralMode::Cascaded;
    }

    let mut lcg: u32 = 0x1234_5678;
    let mut noise_block = move || -> Vec<f32> {
        (0..40)
            .map(|_| {
                lcg = lcg.wrapping_mul(1664525).wrapping_add(1013904223);
                (lcg >> 8) as f32 / (1u32 << 24) as f32 - 0.5
            })
            .collect()
    };
    let pcm = noise_block();
    let event = vec![SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(40),
        size: Some([0.0, 0.0, 0.0]),
        position: Some([1.0, 0.0, 0.0]),
        sample_pos: Some(0),
        object_id: None,
    }];

    let first = r.render_frame(&pcm, 1, &event, Vec::new(), false).unwrap();
    assert_eq!(
        first.samples.len(),
        40 * 2,
        "cascaded binaural output must be stereo"
    );
    let (_, buses) = r.virtual_bus().expect("cascaded from the first frame");
    assert_eq!(
        buses, 12,
        "the virtual room must mirror the app layout (7.1.4 = 12 speakers)"
    );
    assert_eq!(
        r.speaker_stage
            .virtual_speakers
            .bin_direct
            .iter()
            .filter(|d| d.is_direct())
            .count(),
        1,
        "exactly the LFE entry must bypass the HRTF as a direct bus"
    );
    assert!(
        r.speaker_stage
            .virtual_speakers
            .bin_direct
            .contains(&crate::binaural::ChannelFeed::Lfe),
        "and it is fed as the LFE"
    );

    let (mut e_l, mut e_r) = (0.0f32, 0.0f32);
    for i in 0..30 {
        let pcm = noise_block();
        let out = r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
        if i >= 26 {
            for s in out.samples.chunks_exact(2) {
                e_l += s[0] * s[0];
                e_r += s[1] * s[1];
            }
        }
    }
    assert!(e_l + e_r > 0.0, "cascaded binaural output is silent");
    assert!(
        e_r > 1.5 * e_l,
        "hard-right object not lateralized through the cascade: E_L={e_l} E_R={e_r}"
    );
}

/// A point source sitting exactly on a virtual speaker direction must render
/// (near-)identically through the cascade and the direct per-object path:
/// realtime VBAP is one-hot there, so the cascade collapses to the same
/// single HRIR pair the direct path convolves.
#[test]
fn cascaded_matches_direct_at_virtual_speaker_direction() {
    // cascade-12 "FL": azimuth −45°, elevation 0 — [−√2/2, √2/2, 0] in ADM.
    let pos = [
        -std::f64::consts::FRAC_1_SQRT_2,
        std::f64::consts::FRAC_1_SQRT_2,
        0.0,
    ];
    let render = |cascaded: bool| -> Vec<f32> {
        let mut r = build_cascade_test_renderer(LiveEvaluationMode::Realtime, true);
        {
            let mut live = r.control.live.write();
            live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
            live.binaural.mode = if cascaded {
                crate::live_params::BinauralMode::Cascaded
            } else {
                crate::live_params::BinauralMode::Direct
            };
        }
        let event = vec![SpatialChannelEvent {
            channel_idx: 0,
            is_bed: false,
            gain_db: Some(0.0),
            ramp_length: Some(0),
            size: Some([0.0, 0.0, 0.0]),
            position: Some(pos),
            sample_pos: Some(0),
            object_id: None,
        }];
        // Deterministic pseudo-noise, same seed for both runs.
        let mut lcg: u32 = 0xBEEF_CAFE;
        let mut out = Vec::new();
        for i in 0..40 {
            let pcm: Vec<f32> = (0..40)
                .map(|_| {
                    lcg = lcg.wrapping_mul(1664525).wrapping_add(1013904223);
                    (lcg >> 8) as f32 / (1u32 << 24) as f32 - 0.5
                })
                .collect();
            let ev: &[SpatialChannelEvent] = if i == 0 { &event } else { &[] };
            let f = r.render_frame(&pcm, 1, ev, Vec::new(), false).unwrap();
            // Compare well after the gain slew (20 ms ≈ 24 blocks) and the
            // HRIR fade-in have settled.
            if i >= 30 {
                out.extend_from_slice(&f.samples);
            }
        }
        out
    };

    let direct = render(false);
    let cascaded = render(true);
    assert_eq!(direct.len(), cascaded.len());
    let energy: f32 = direct.iter().map(|x| x * x).sum();
    assert!(energy > 0.0, "silent baseline");
    let err: f32 = direct
        .iter()
        .zip(&cascaded)
        .map(|(a, b)| (a - b) * (a - b))
        .sum();
    assert!(
        err <= energy * 1e-4,
        "cascade must collapse to the direct render at a virtual speaker \
         direction: relative error {}",
        (err / energy).sqrt()
    );
}

/// Third-octave band power (dB) of an interleaved stereo response, both ears
/// summed, for each centre in `centres_hz`.
fn stereo_band_levels_db(stereo: &[f32], sample_rate: u32, centres_hz: &[f64]) -> Vec<f64> {
    let frames = stereo.len() / 2;
    let len = frames.next_power_of_two();
    let mut planner = realfft::RealFftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(len);
    let mut power = vec![0.0f64; len / 2 + 1];
    for ear in 0..2 {
        let mut buf = fft.make_input_vec();
        for (d, s) in buf.iter_mut().zip(stereo.as_chunks::<2>().0) {
            *d = s[ear] as f64;
        }
        let mut spec = fft.make_output_vec();
        fft.process(&mut buf, &mut spec).unwrap();
        for (p, c) in power.iter_mut().zip(&spec) {
            *p += c.norm_sqr();
        }
    }
    let bin_hz = sample_rate as f64 / len as f64;
    centres_hz
        .iter()
        .map(|&fc| {
            let lo = ((fc / 2f64.powf(1.0 / 6.0)) / bin_hz).ceil() as usize;
            let hi = ((fc * 2f64.powf(1.0 / 6.0)) / bin_hz).floor() as usize;
            let sum: f64 = power[lo..=hi].iter().sum();
            10.0 * (sum + 1e-30).log10()
        })
        .collect()
}

/// Headphones have no bass limit (#891): in the virtual room a speaker's
/// `freq_low` must not cut the bass. With every speaker of the layout
/// declared from 80 Hz up and the LFE not spatialized, the crossover's low
/// band had no speaker — a coverage gap — and the cascade dropped it
/// (−42 dB at 30 Hz). A source on a virtual speaker direction must render
/// with the bass of the direct per-object path, the 1 kHz band as reference.
#[test]
fn cascade_keeps_the_bass_below_the_speakers_freq_low() {
    const BLOCK: usize = 480;
    const PRIME: usize = 10; // 100 ms: past the gain slew and HRIR fade-in
    const TAIL: usize = 34; // ~340 ms of response after the impulse
    // FL of 7.1.4: one-hot under realtime VBAP.
    let pos = [-1.0, 1.0, 0.0];
    let mut layout = SpeakerLayout::preset("7.1.4").unwrap();
    for s in layout.speakers.iter_mut().filter(|s| s.spatialize) {
        s.freq_low = Some(80.0);
    }
    let render = |cascaded: bool| -> Vec<f32> {
        let mut r = SpatialRenderer::new(RendererSpec {
            distance_model: DistanceModel::None,
            room_ratio: [1.0, 1.0, 1.0],
            room_ratio_rear: 1.0,
            room_ratio_lower: 1.0,
            initial_evaluation_mode: LiveEvaluationMode::Realtime,
            ..test_support::spec(layout.clone())
        })
        .unwrap();
        r.set_synchronous_stage_builds(true);
        {
            let mut live = r.control.live.write();
            live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
            live.binaural.mode = if cascaded {
                crate::live_params::BinauralMode::Cascaded
            } else {
                crate::live_params::BinauralMode::Direct
            };
        }
        let event = vec![SpatialChannelEvent {
            channel_idx: 0,
            is_bed: false,
            gain_db: Some(0.0),
            ramp_length: Some(0),
            size: Some([0.0, 0.0, 0.0]),
            position: Some(pos),
            sample_pos: Some(0),
            object_id: None,
        }];
        let mut out = Vec::new();
        for i in 0..PRIME + TAIL {
            let mut pcm = vec![0.0f32; BLOCK];
            if i == PRIME {
                pcm[0] = 1.0;
            }
            let ev: &[SpatialChannelEvent] = if i == 0 { &event } else { &[] };
            let f = r.render_frame(&pcm, 1, ev, Vec::new(), false).unwrap();
            if i >= PRIME {
                out.extend_from_slice(&f.samples);
            }
        }
        out
    };
    const CENTRES: [f64; 6] = [31.5, 40.0, 50.0, 63.0, 80.0, 1000.0];
    let direct = stereo_band_levels_db(&render(false), 48_000, &CENTRES);
    let cascaded = stereo_band_levels_db(&render(true), 48_000, &CENTRES);
    let reference = cascaded[5] - direct[5];
    for (i, fc) in CENTRES[..5].iter().enumerate() {
        let deviation = cascaded[i] - direct[i] - reference;
        assert!(
            deviation.abs() <= 1.5,
            "cascade at {fc} Hz is {deviation:+.1} dB off the direct render \
             (1 kHz-normalised); every band: direct {direct:.1?}, cascade {cascaded:.1?}"
        );
    }
}

/// Master gain must scale the cascaded output exactly like every other path
/// (applied once, on the final stereo — never inside the virtual mix too).
#[test]
fn cascaded_binaural_follows_master_gain() {
    let pcm: Vec<f32> = (0..40).map(|i| (i * 7 % 13) as f32 / 13.0 - 0.5).collect();
    let event = vec![SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(40),
        size: Some([0.0, 0.0, 0.0]),
        position: Some([0.5, 1.0, 0.0]),
        sample_pos: Some(0),
        object_id: None,
    }];

    let render = |master: f32| -> Vec<f32> {
        let mut r = build_cascade_test_renderer(LiveEvaluationMode::PrecomputedCartesian, false);
        {
            let mut live = r.control.live.write();
            live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
            live.binaural.mode = crate::live_params::BinauralMode::Cascaded;
            live.master_gain = master;
        }
        let mut out = Vec::new();
        for i in 0..PAST_HEADPHONE_LATENCY {
            let ev: &[SpatialChannelEvent] = if i == 0 { &event } else { &[] };
            out = r
                .render_frame(&pcm, 1, ev, Vec::new(), false)
                .unwrap()
                .samples;
        }
        out
    };

    let unity = render(1.0);
    let double = render(2.0);
    assert!(unity.iter().any(|x| x.abs() > 1e-6), "silent baseline");
    for (a, b) in unity.iter().zip(&double) {
        assert!(
            (b - a * 2.0).abs() <= a.abs() * 1e-4 + 1e-6,
            "master gain must scale the cascade exactly once: {a} vs {b}"
        );
    }
}
