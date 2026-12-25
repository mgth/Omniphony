//! The LFE and the beds against the crossover: which speaker each band of a
//! channel or an object reaches.

use super::*;

/// The parametrable virtual bed mixes direct and virtualized channels in one
/// frame: `bed_indices` is full-length and carries `usize::MAX` for a channel
/// that must be VBAP-panned (object) even though its index is within
/// `num_beds`. This guards the render-loop generalisation from positional
/// (`idx < num_beds`) to sentinel-aware routing: channel 0 (sentinel) must
/// spread via VBAP while channel 1 (bed id 3 = LFE, a non-prefix bed) routes
/// one-hot to the LFE speaker.
#[test]
fn virtual_bed_mixes_direct_and_virtualized_channels() {
    fn build() -> SpatialRenderer {
        let layout = SpeakerLayout::preset("7.1.4").unwrap();
        SpatialRenderer::new(test_support::spec(layout)).unwrap()
    }

    // LFE is speaker index 3 in the 7.1.4 preset (spatialize:false).
    const LFE_SPK: usize = 3;
    let num_speakers = 12;
    let sample_length = 4;

    // Per-speaker summed |energy| across the block.
    let energy = |out: &[f32]| -> Vec<f32> {
        let mut e = vec![0.0f32; num_speakers];
        for s in 0..sample_length {
            for (spk, slot) in e.iter_mut().enumerate() {
                *slot += out[s * num_speakers + spk].abs();
            }
        }
        e
    };

    // Routing: channel 0 = virtual (object), channel 1 = direct LFE.
    let beds = [
        ChannelRoute::Virtual,
        ChannelRoute::Direct(bridge_api::RChannelLabel::LFE),
    ];

    // Pass A: only the object channel (0) carries signal.
    let mut ra = build();
    ra.configure_channel_routing(&beds);
    let pcm_a: Vec<f32> = (0..sample_length).flat_map(|_| [0.6f32, 0.0]).collect();
    let events_a = vec![
        SpatialChannelEvent {
            channel_idx: 0,
            is_bed: false,
            gain_db: Some(0.0),
            ramp_length: Some(0),
            size: Some([0.0, 0.0, 0.0]),
            position: Some([0.0, 1.0, 0.0]), // front-centre object
            sample_pos: Some(0),
            object_id: None,
        },
        SpatialChannelEvent {
            channel_idx: 1,
            is_bed: true,
            gain_db: Some(0.0),
            ramp_length: Some(0),
            size: None,
            position: None,
            sample_pos: Some(0),
            object_id: None,
        },
    ];
    let ea = energy(
        &ra.render_frame(&pcm_a, 2, &events_a, Vec::new(), false)
            .unwrap()
            .samples,
    );
    assert!(
        ea.iter().sum::<f32>() > 0.0,
        "object channel must produce output"
    );
    assert!(
        ea[LFE_SPK] < 1e-6,
        "front object must not leak into the non-spatialized LFE speaker (got {})",
        ea[LFE_SPK]
    );

    // Pass B: only the bed channel (1) carries signal → one-hot at the LFE.
    let mut rb = build();
    rb.configure_channel_routing(&beds);
    let pcm_b: Vec<f32> = (0..sample_length).flat_map(|_| [0.0f32, 0.6]).collect();
    let eb = energy(
        &rb.render_frame(&pcm_b, 2, &events_a, Vec::new(), false)
            .unwrap()
            .samples,
    );
    assert!(eb[LFE_SPK] > 0.0, "bed channel must reach the LFE speaker");
    for (spk, e) in eb.iter().enumerate() {
        if spk != LFE_SPK {
            assert!(
                *e < 1e-6,
                "bed routing must be one-hot; speaker {spk} got {e}"
            );
        }
    }
}

/// Locks the documented subwoofer bass-management recipe: flip the LFE to
/// `spatialize: true` with `freq_high: 120` while every other spatialized
/// speaker carries `freq_low: 120`. The sub is then alone in the `[0, 120)`
/// band, so the single-speaker degenerate rule routes the low band of every
/// object to it; the bands above exclude it entirely; and the stream's own
/// LFE bed channel keeps its direct one-hot feed (bed routing is keyed on
/// the speaker name, not on `spatialize`).
#[test]
fn spatialized_lfe_alone_in_low_band_routes_object_bass() {
    const CUTOFF: f32 = 120.0;
    const LFE_SPK: usize = 3; // 7.1.4 preset order
    fn build() -> SpatialRenderer {
        let mut layout = SpeakerLayout::preset("7.1.4").unwrap();
        for (idx, sp) in layout.speakers.iter_mut().enumerate() {
            if idx == LFE_SPK {
                sp.spatialize = true;
                sp.freq_high = Some(CUTOFF);
            } else {
                sp.freq_low = Some(CUTOFF);
            }
        }
        SpatialRenderer::new(test_support::spec(layout)).unwrap()
    }

    let num_speakers = 12;
    let sample_length = 9_600; // 200 ms — lets the 20 Hz tone settle
    let sample_rate = 48_000.0f32;

    // Per-speaker RMS over the second half of the block (filter steady state).
    let rms = |out: &[f32]| -> Vec<f32> {
        let half = sample_length / 2;
        let mut e = vec![0.0f32; num_speakers];
        for s in half..sample_length {
            for (spk, slot) in e.iter_mut().enumerate() {
                let v = out[s * num_speakers + spk];
                *slot += v * v;
            }
        }
        e.iter().map(|x| (x / half as f32).sqrt()).collect()
    };

    // A front-centre object playing a sine at `freq`.
    let render_tone = |freq: f32| -> Vec<f32> {
        let mut r = build();
        let pcm: Vec<f32> = (0..sample_length)
            .map(|i| 0.5 * (2.0 * std::f32::consts::PI * freq * i as f32 / sample_rate).sin())
            .collect();
        let events = vec![SpatialChannelEvent {
            channel_idx: 0,
            is_bed: false,
            gain_db: Some(0.0),
            ramp_length: Some(0),
            size: Some([0.0, 0.0, 0.0]),
            position: Some([0.0, 1.0, 0.0]),
            sample_pos: Some(0),
            object_id: None,
        }];
        rms(&r
            .render_frame(&pcm, 1, &events, Vec::new(), false)
            .unwrap()
            .samples)
    };

    // Deep bass: the sub must carry the tone and the mains must be genuinely
    // relieved of it — the LR4 high-pass rejects 20 Hz (fc/6) by ~60 dB.
    // Absolute levels include the renderer's distance attenuation for this
    // object position (identical across both tones), so the thresholds below
    // are calibrated with ample margin rather than derived from the input.
    let low = render_tone(20.0);
    assert!(
        low[LFE_SPK] > 0.08,
        "sub must carry the 20 Hz object tone, got RMS {}",
        low[LFE_SPK]
    );
    let max_main = low
        .iter()
        .enumerate()
        .filter(|(spk, _)| *spk != LFE_SPK)
        .map(|(_, e)| *e)
        .fold(0.0f32, f32::max);
    assert!(
        low[LFE_SPK] > 1.5 * max_main,
        "sub must dominate at 20 Hz: sub {} vs loudest main {}",
        low[LFE_SPK],
        max_main
    );
    assert!(
        max_main < 0.02,
        "mains must be relieved of the 20 Hz band (24 dB/oct high-pass), loudest main RMS {max_main}"
    );

    // Treble: the sub is out of the upper bands and the low-pass rejects
    // 4 kHz by >100 dB — it must stay silent.
    let high = render_tone(4_000.0);
    assert!(
        high[LFE_SPK] < 1e-4,
        "sub must not receive a 4 kHz object tone, got RMS {}",
        high[LFE_SPK]
    );
    assert!(
        high.iter().sum::<f32>() > 0.05,
        "the 4 kHz tone must reach the mains"
    );

    // The stream's own LFE bed channel still routes one-hot to the sub even
    // though the speaker is now spatialized.
    let mut r = build();
    let beds = [
        ChannelRoute::Virtual,
        ChannelRoute::Direct(bridge_api::RChannelLabel::LFE),
    ];
    r.configure_channel_routing(&beds);
    let bed_len = 8usize;
    let pcm: Vec<f32> = (0..bed_len).flat_map(|_| [0.0f32, 0.6]).collect();
    let events = vec![
        SpatialChannelEvent {
            channel_idx: 0,
            is_bed: false,
            gain_db: Some(0.0),
            ramp_length: Some(0),
            size: Some([0.0, 0.0, 0.0]),
            position: Some([0.0, 1.0, 0.0]),
            sample_pos: Some(0),
            object_id: None,
        },
        SpatialChannelEvent {
            channel_idx: 1,
            is_bed: true,
            gain_db: Some(0.0),
            ramp_length: Some(0),
            size: None,
            position: None,
            sample_pos: Some(0),
            object_id: None,
        },
    ];
    let out = r
        .render_frame(&pcm, 2, &events, Vec::new(), false)
        .unwrap()
        .samples;
    let mut e = vec![0.0f32; num_speakers];
    for s in 0..bed_len {
        for (spk, slot) in e.iter_mut().enumerate() {
            *slot += out[s * num_speakers + spk].abs();
        }
    }
    assert!(
        e[LFE_SPK] > 0.0,
        "the LFE bed channel must still reach the spatialized sub"
    );
    for (spk, v) in e.iter().enumerate() {
        if spk != LFE_SPK {
            assert!(
                *v < 1e-6,
                "LFE bed routing must stay one-hot with spatialize:true; speaker {spk} got {v}"
            );
        }
    }
}

/// With the linear-phase FIR crossover selected, every path through the
/// speaker stage carries the same constant delay: an impulse fed to a direct
/// (bed) channel and one fed to an object channel must land at the same
/// output sample index. The object path is delayed by the FIR bank itself;
/// the bed path bypasses the bank and relies on the compensating
/// `IntegerDelay` — this test fails if that compensation is missing or wrong.
#[test]
fn fir_crossover_keeps_beds_aligned_with_objects() {
    let mut r = crossover_renderer();
    r.control.live.write().options.crossover_type = crate::live_params::CrossoverType::Fir;
    // Channel 0: direct LFE bed (7.1.4 speaker 3). Channel 1: trailing object.
    r.configure_channel_routing(&[ChannelRoute::Direct(bridge_api::RChannelLabel::LFE)]);
    const LFE_SPK: usize = 3;
    const IMPULSE_AT: usize = 2_000; // past the gain slew (20 ms = 960 samples)

    let events = vec![
        SpatialChannelEvent {
            channel_idx: 0,
            is_bed: true,
            gain_db: Some(0.0),
            ramp_length: Some(0),
            size: None,
            position: None,
            sample_pos: Some(0),
            object_id: None,
        },
        SpatialChannelEvent {
            channel_idx: 1,
            is_bed: false,
            gain_db: Some(0.0),
            ramp_length: Some(0),
            size: Some([0.0, 0.0, 0.0]),
            position: Some([0.0, 1.0, 0.0]),
            sample_pos: Some(0),
            object_id: None,
        },
    ];

    // Render in host-sized frames rather than one huge block: the gain slew
    // is constant-rate but block-granular, so a single 16k-sample frame would
    // still be ramping at the impulse and scale it down.
    let frame_len = 1_024;
    let sample_length = 16 * frame_len;
    let mut pcm = vec![0.0f32; sample_length * 2];
    pcm[IMPULSE_AT * 2] = 1.0; // bed channel
    pcm[IMPULSE_AT * 2 + 1] = 1.0; // object channel

    let mut samples = Vec::with_capacity(sample_length * 12);
    let mut n = 0;
    for f in 0..sample_length / frame_len {
        let ev: &[SpatialChannelEvent] = if f == 0 { &events } else { &[] };
        let out = r
            .render_frame(
                &pcm[f * frame_len * 2..(f + 1) * frame_len * 2],
                2,
                ev,
                Vec::new(),
                false,
            )
            .unwrap();
        n = out.n_channels;
        samples.extend_from_slice(&out.samples);
    }
    let out = RenderedFrame {
        samples,
        n_channels: n,
        object_gains: Vec::new(),
        object_band_gains: Vec::new(),
        object_band_sq: Vec::new(),
        object_test_position: None,
        object_test_level: None,
        crossover_time_ms: 0.0,
    };

    let latency = r
        .speaker_stage
        .crossover_filter_bank
        .as_ref()
        .expect("crossover layout must build a bank")
        .latency_samples();
    assert!(latency > 0, "the FIR engine must report its latency");
    assert!(
        IMPULSE_AT + latency < sample_length,
        "test frame too short for the bank latency ({latency})"
    );
    // The host-facing accessor must report the same figure the mix used —
    // this is what liborender forwards to mpv for A/V sync compensation.
    assert_eq!(
        r.output_latency_samples(),
        latency,
        "output_latency_samples must reflect the rendered path"
    );

    // Arrival time = argmax of per-sample magnitude, per path.
    let argmax = |value_at: &dyn Fn(usize) -> f32| -> usize {
        (0..sample_length)
            .max_by(|&a, &b| value_at(a).total_cmp(&value_at(b)))
            .unwrap()
    };
    let bed_at = |s: usize| out.samples[s * n + LFE_SPK].abs();
    let obj_at = |s: usize| -> f32 {
        (0..n)
            .filter(|&spk| spk != LFE_SPK)
            .map(|spk| out.samples[s * n + spk].abs())
            .sum()
    };

    let bed_peak = argmax(&bed_at);
    let obj_peak = argmax(&obj_at);
    assert_eq!(
        bed_peak,
        IMPULSE_AT + latency,
        "bed impulse must be delayed by exactly the bank latency"
    );
    assert_eq!(
        obj_peak,
        IMPULSE_AT + latency,
        "object impulse must arrive at the bank latency"
    );
    // The bed path is a pure delay: the impulse must come through at unity.
    let v = out.samples[bed_peak * n + LFE_SPK];
    assert!(
        (v - 1.0).abs() < 1e-3,
        "bed impulse must survive the compensation delay at unity gain, got {v}"
    );
}
