//! The LFE and the direct channels in headphones, in every binaural render.

use super::*;

/// In binaural mode a bed mapped to a `spatialize: false` speaker (the LFE)
/// keeps its direct-routing intent (issue #156): both ears receive the
/// identical dry feed — the LFE band's low-pass at the LFE level (#891), no
/// HRIR, no ITD, no head-pose effect — instead of being HRTF-spatialized at
/// the sub's direction.
#[test]
fn binaural_lfe_bed_feeds_both_ears_equally_and_dry() {
    let layout = SpeakerLayout::preset("7.1.4").unwrap();
    let mut r = SpatialRenderer::new(test_support::spec(layout)).unwrap();
    // Channel 0 = direct LFE → the LFE speaker (index 3, spatialize:false).
    r.configure_channel_routing(&[ChannelRoute::Direct(bridge_api::RChannelLabel::LFE)]);
    {
        let mut live = r.control.live.write();
        live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
    }

    let n = 40;
    let mut pcm = vec![0.0f32; n];
    pcm[0] = 0.8; // impulse: any post-render tail would expose a convolver
    let event = vec![SpatialChannelEvent {
        channel_idx: 0,
        is_bed: true,
        gain_db: Some(0.0),
        ramp_length: Some(0),
        size: None,
        position: None,
        sample_pos: Some(0),
        object_id: None,
    }];
    // Warm up the per-channel gain slew (channels fade in over
    // GAIN_SLEW_SECS from silence) with one long silent block, so the
    // asserted block runs at settled gain.
    let warmup = vec![0.0f32; 4096];
    r.render_frame(&warmup, 1, &event, Vec::new(), false)
        .unwrap();
    let out = r
        .render_frame(&pcm, 1, &event, Vec::new(), false)
        .unwrap()
        .samples;

    assert_eq!(out.len(), n * 2);
    // Delayed by the HRTF stage's lookahead, like the spatialized channels
    // it plays with — the latency `output_latency_samples` reports.
    let at = r.output_latency_samples() * 2;
    assert_eq!(at, crate::binaural::itd_delay::LOOKAHEAD * 2);
    // The impulse's low-pass at the LFE level, both ears alike: anything
    // else (an HRIR, an ITD) would show as a difference.
    let gain = r.binaural.lfe_ear_gain();
    let mut lp = crate::binaural::lfe::LfeFilter::new(48_000);
    let feed: Vec<f32> = (0..n)
        .map(|i| lp.process(if i == 0 { 0.8 } else { 0.0 }) * gain)
        .collect();
    for (t, f) in out.as_chunks::<2>().0.iter().enumerate() {
        let want = t.checked_sub(at / 2).map_or(0.0, |k| feed[k]);
        assert!(
            (f[0] - want).abs() < 1e-6 && f[0] == f[1],
            "sample {t}: {f:?}, the LFE feed {want} in both ears expected"
        );
    }
}

/// An LFE-routed bed must bypass the virtual pan onto the direct bus and keep
/// the LFE policy: both ears equal, at the LFE level over the set's bass
/// (+10 dB in band, which a steady input sits in), no HRTF colouration.
#[test]
fn cascaded_lfe_routes_direct_to_both_ears() {
    let mut r = build_cascade_test_renderer(LiveEvaluationMode::PrecomputedCartesian, false);
    {
        let mut live = r.control.live.write();
        live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
        live.binaural.mode = crate::live_params::BinauralMode::Cascaded;
    }
    r.configure_channel_routing(&[ChannelRoute::Direct(bridge_api::RChannelLabel::LFE)]);

    let event = vec![SpatialChannelEvent {
        channel_idx: 0,
        is_bed: true,
        gain_db: Some(0.0),
        ramp_length: Some(0),
        size: None,
        position: None,
        sample_pos: Some(0),
        object_id: None,
    }];
    const IN: f32 = 0.5;
    let pcm = vec![IN; 40];
    let mut out = Vec::new();
    // Render past the 20 ms gain slew (24 blocks of 40 samples) and the
    // low-pass's settling.
    for i in 0..150 {
        let ev: &[SpatialChannelEvent] = if i == 0 { &event } else { &[] };
        out = r
            .render_frame(&pcm, 1, ev, Vec::new(), false)
            .unwrap()
            .samples;
    }
    // The low-pass passes DC at unity, to the f32 rounding of its
    // coefficients (a few 1e-4 that low: 0.005 dB).
    let expected = IN * r.binaural.lfe_ear_gain();
    for s in out.chunks_exact(2) {
        assert!(
            (s[0] - s[1]).abs() < 1e-6,
            "LFE must feed both ears equally: L={} R={}",
            s[0],
            s[1]
        );
        assert!(
            (s[0] - expected).abs() < 1e-3 * expected,
            "LFE must land at its level, dry: got {} expected {expected}",
            s[0]
        );
    }
}

/// The live option `binaural_lfe_gain_db` sets the LFE's level in every
/// binaural render: the same steady LFE bed at the default +10 dB and at
/// 0 dB comes out 10 dB apart, in the direct, the cascaded and the BRIR
/// render.
#[test]
fn the_binaural_lfe_level_follows_its_option() {
    let event = vec![SpatialChannelEvent {
        channel_idx: 0,
        is_bed: true,
        gain_db: Some(0.0),
        ramp_length: Some(0),
        size: None,
        position: None,
        sample_pos: Some(0),
        object_id: None,
    }];
    #[derive(Debug, Clone, Copy)]
    enum Render {
        Direct,
        Cascaded,
        Brir,
    }
    let level = |render: Render, db: Option<f32>| -> f32 {
        let mut r = build_cascade_test_renderer(LiveEvaluationMode::PrecomputedCartesian, false);
        {
            let mut live = r.control.live.write();
            live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
            match render {
                Render::Direct => {}
                Render::Cascaded => {
                    live.binaural.mode = crate::live_params::BinauralMode::Cascaded;
                }
                Render::Brir => {
                    live.binaural.hrir_source =
                        crate::binaural::HrirSource::Brir("synthetic (installed below)".into());
                }
            }
            if let Some(db) = db {
                live.options.binaural_lfe_gain_db = db;
            }
        }
        if matches!(render, Render::Brir) {
            use crate::binaural::brir_stage::test_support::synth_set;
            let set = synth_set(&[30.0, -30.0, 0.0, 90.0, -90.0, 150.0, -150.0], &[0.0], 400);
            r.brir.install_set(set, 12);
        }
        r.configure_channel_routing(&[ChannelRoute::Direct(bridge_api::RChannelLabel::LFE)]);
        let pcm = vec![0.25f32; 40];
        let mut out = Vec::new();
        for i in 0..150 {
            let ev: &[SpatialChannelEvent] = if i == 0 { &event } else { &[] };
            out = r
                .render_frame(&pcm, 1, ev, Vec::new(), false)
                .unwrap()
                .samples;
        }
        out[out.len() - 2]
    };
    for render in [Render::Direct, Render::Cascaded, Render::Brir] {
        let default = level(render, None);
        let unity = level(render, Some(0.0));
        assert!(unity > 0.05, "{render:?}: the LFE plays: {unity}");
        let ratio_db = 20.0 * (default / unity).log10();
        assert!(
            (ratio_db - crate::binaural::lfe::DEFAULT_GAIN_DB).abs() < 0.01,
            "{render:?}: the default sits {ratio_db:.3} dB over 0 dB"
        );
    }
}

/// Only the LFE gets the LFE's low-pass and level. A main bed kept on a
/// "fixed bed" speaker (the centre with `spatialize` off, which the Studio
/// offers on any speaker) is direct too, but plays dry and full band, at
/// constant power as before #891, in the direct, the cascaded and the BRIR
/// render alike. Before the fix it went through the LFE's 120 Hz low-pass
/// at +10 dB: the dialogue gone, a rumble in its place.
#[test]
fn a_fixed_bed_speaker_plays_dry_not_as_the_lfe() {
    let event = vec![SpatialChannelEvent {
        channel_idx: 0,
        is_bed: true,
        gain_db: Some(0.0),
        ramp_length: Some(0),
        size: None,
        position: None,
        sample_pos: Some(0),
        object_id: None,
    }];
    #[derive(Debug, Clone, Copy)]
    enum Render {
        Direct,
        Cascaded,
        Brir,
    }
    // The centre's peak in each ear, a full-band signal on it: the
    // Nyquist tone, which the LFE's low-pass would take 100 dB down.
    let peaks = |render: Render| -> (f32, f32) {
        let mut layout = SpeakerLayout::preset("7.1.4").unwrap();
        let centre = layout.speakers.iter_mut().find(|s| s.name == "C").unwrap();
        centre.spatialize = false;
        let mut r = SpatialRenderer::new(RendererSpec {
            distance_model: DistanceModel::None,
            initial_evaluation_mode: LiveEvaluationMode::PrecomputedCartesian,
            ..test_support::spec(layout)
        })
        .unwrap();
        {
            let mut live = r.control.live.write();
            live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
            match render {
                Render::Direct => {}
                Render::Cascaded => {
                    live.binaural.mode = crate::live_params::BinauralMode::Cascaded;
                }
                Render::Brir => {
                    live.binaural.hrir_source =
                        crate::binaural::HrirSource::Brir("synthetic (installed below)".into());
                }
            }
        }
        if matches!(render, Render::Brir) {
            use crate::binaural::brir_stage::test_support::synth_set;
            let set = synth_set(&[30.0, -30.0, 0.0, 90.0, -90.0, 150.0, -150.0], &[0.0], 400);
            r.brir.install_set(set, 12);
        }
        r.configure_channel_routing(&[ChannelRoute::Direct(bridge_api::RChannelLabel::C)]);
        let pcm: Vec<f32> = (0..40)
            .map(|i| if i % 2 == 0 { 0.25 } else { -0.25 })
            .collect();
        let mut out = Vec::new();
        for i in 0..150 {
            let ev: &[SpatialChannelEvent] = if i == 0 { &event } else { &[] };
            out = r
                .render_frame(&pcm, 1, ev, Vec::new(), false)
                .unwrap()
                .samples;
        }
        let peak = |ear: usize| {
            out.iter()
                .skip(ear)
                .step_by(2)
                .fold(0.0f32, |m, &v| m.max(v.abs()))
        };
        (peak(0), peak(1))
    };
    let want = 0.25 * std::f32::consts::FRAC_1_SQRT_2;
    for render in [Render::Direct, Render::Cascaded, Render::Brir] {
        let (l, r) = peaks(render);
        for (ear, v) in [("left", l), ("right", r)] {
            assert!(
                (v - want).abs() < 0.02 * want,
                "{render:?}, {ear} ear: the centre at {v}, want {want} (dry, constant power)"
            );
        }
    }
}
