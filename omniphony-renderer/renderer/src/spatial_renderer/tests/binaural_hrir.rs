//! The headphone render on HRTFs alone: direction, distance, level, ear
//! controls, and the set it is built on.

use super::*;

/// Regression: in binaural mode the object position ramps MUST advance.
/// The VBAP mix loop that normally drives `advance_ramp` is bypassed, so the
/// binaural branch advances them itself; before that fix every object stayed
/// at the ramp default [0,0,0] — dead centre, and rotation-invariant (the
/// zero vector ignores the head pose) — which rendered as near-mono audio
/// that did not react to head tracking.
#[test]
fn binaural_object_ramp_advances_and_lateralizes() {
    let layout = SpeakerLayout::preset("7.1.4").unwrap();
    let mut r = SpatialRenderer::new(test_support::spec(layout)).unwrap();
    r.control.live.write().binaural.output_mode = crate::live_params::OutputMode::Binaural;

    // One object channel ramping from the default [0,0,0] to hard right.
    // Broadband pseudo-noise input: head-shadow ILD is a high-frequency
    // phenomenon, so a DC input would show almost no ear asymmetry.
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
        "binaural output must be stereo"
    );

    // Let the ramp finish and the ITD delay lines / HRIR tails settle, then
    // measure ear energies over a few blocks.
    let (mut e_l, mut e_r) = (0.0f32, 0.0f32);
    for i in 0..PAST_HEADPHONE_LATENCY + 4 {
        let pcm = noise_block();
        let out = r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
        if i >= PAST_HEADPHONE_LATENCY {
            for s in out.samples.chunks_exact(2) {
                e_l += s[0] * s[0];
                e_r += s[1] * s[1];
            }
        }
    }

    let pos = r
        .channel_states
        .get(0)
        .expect("channel state")
        .ramp
        .current_position;
    assert!(
        pos[0] > 0.99,
        "object ramp did not advance in binaural mode: current_position = {pos:?}"
    );
    assert!(e_l + e_r > 0.0, "binaural output is silent");
    assert!(
        e_r > 1.5 * e_l,
        "hard-right object not lateralized: E_L={e_l} E_R={e_r}"
    );
}

/// Renders one object at `position` on headphones for a few blocks, after
/// `configure` set the binaural live params up, and returns every sample.
fn render_binaural_object(
    position: [f64; 3],
    configure: impl FnOnce(&mut crate::live_params::BinauralLiveParams),
) -> Vec<f32> {
    let layout = SpeakerLayout::preset("7.1.4").unwrap();
    let mut r = SpatialRenderer::new(test_support::spec(layout)).unwrap();
    {
        let mut live = r.control.live.write();
        live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
        configure(&mut live.binaural);
    }
    let mut lcg: u32 = 0x2468_ace1;
    let mut noise_block = move || -> Vec<f32> {
        (0..64)
            .map(|_| {
                lcg = lcg.wrapping_mul(1664525).wrapping_add(1013904223);
                (lcg >> 8) as f32 / (1u32 << 24) as f32 - 0.5
            })
            .collect()
    };
    let event = vec![SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(0),
        size: Some([0.0, 0.0, 0.0]),
        position: Some(position),
        sample_pos: Some(0),
        object_id: None,
    }];
    let mut out = Vec::new();
    // Six blocks of sound, after the three the headphone latency takes.
    for i in 0..9 {
        let events: &[SpatialChannelEvent] = if i == 0 { &event } else { &[] };
        let pcm = noise_block();
        out.extend(
            r.render_frame(&pcm, 1, events, Vec::new(), false)
                .unwrap()
                .samples,
        );
    }
    out
}

/// With the sphere reading on (#773), the direct path hears an object where
/// the reading puts it: the room's front-left corner sounds exactly like the
/// speaker the cube reading has at −30° on the front wall, and no longer like
/// the cube's own corner at −45°. The distance cues are part of "exactly":
/// reflections and reverb are on, and the corner is on the room's surface
/// like the wall speaker. They used to measure the read point with the cube
/// norm, which put the corner at 0.87 of the wall speaker's distance (#892).
#[test]
fn binaural_sphere_reading_hears_a_room_corner_where_its_speaker_stands() {
    let with_cues = |sphere: bool| {
        move |binaural: &mut crate::live_params::BinauralLiveParams| {
            binaural.sphere_coordinates = sphere;
            binaural.reflections.enabled = true;
            binaural.reverb.enabled = true;
            binaural.air_absorption = true;
            binaural.unit_scale_m = 8.0;
        }
    };
    let corner = [-1.0, 1.0, 0.0];
    let read = omniphony_geometry::f64::sphere_reading(corner);
    let (azimuth, elevation, radius) =
        omniphony_geometry::f64::to_spherical(read[0], read[1], read[2]);
    assert!((azimuth + 30.0).abs() < 1e-9 && elevation.abs() < 1e-9);
    assert!(
        (radius - 1.0).abs() < 1e-9,
        "the corner is heard at {radius}"
    );
    let wall_speaker = [-(30.0f64.to_radians().tan()), 1.0, 0.0];

    let sphere = render_binaural_object(corner, with_cues(true));
    let cube_wall_speaker = render_binaural_object(wall_speaker, with_cues(false));
    let cube_at_the_read_point = render_binaural_object(read, with_cues(false));
    let cube = render_binaural_object(corner, with_cues(false));
    assert!(sphere.iter().any(|x| x.abs() > 1e-6), "silent render");
    let gap = sphere
        .iter()
        .zip(&cube_wall_speaker)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0f32, f32::max);
    assert!(
        gap < 1e-5,
        "the corner is not heard as the wall speaker at -30 deg: max sample gap {gap}"
    );
    assert_ne!(
        sphere, cube_at_the_read_point,
        "the cues measured the read point with the cube norm"
    );
    assert_ne!(sphere, cube, "the option changed nothing");
}

/// The sphere reading's distance metric covers only what the reading
/// returns: a bed routed straight to its speaker keeps the cube's distance
/// cue, while an object in the same frame is heard on the sphere. With the
/// metric switched for the whole frame, the left bed (at (-1, 1, 0) in the
/// 7.1.4) moved from distance 1 to √2 by turning the reading on (#892).
#[test]
fn binaural_sphere_reading_keeps_a_direct_beds_distance() {
    let pcm: Vec<f32> = (0..2 * 480)
        .map(|i| ((i * 7919) % 211) as f32 / 211.0 - 0.5)
        .collect();
    let render = |sphere: bool, object: [f64; 3]| {
        let mut r = renderer_for_layout(SpeakerLayout::preset("7.1.4").unwrap());
        r.configure_channel_routing(&[ChannelRoute::Direct(bridge_api::RChannelLabel::L)]);
        {
            let mut live = r.control.live.write();
            live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
            live.binaural.sphere_coordinates = sphere;
            live.binaural.reflections.enabled = true;
            live.binaural.reverb.enabled = true;
            live.binaural.air_absorption = true;
            live.binaural.unit_scale_m = 8.0;
        }
        let events = [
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
                size: Some([0.0; 3]),
                position: Some(object),
                sample_pos: Some(0),
                object_id: None,
            },
        ];
        let mut out = Vec::new();
        for block in 0..6 {
            let ev: &[SpatialChannelEvent] = if block == 0 { &events } else { &[] };
            out.extend(
                r.render_frame(&pcm, 2, ev, Vec::new(), false)
                    .unwrap()
                    .samples,
            );
        }
        out
    };
    // The corner object is heard where the −30° front-wall speaker stands,
    // and the bed where it always was: the whole frame matches the cube
    // render with the object on that wall.
    let wall_speaker = [-(30.0f64.to_radians().tan()), 1.0, 0.0];
    let sphere = render(true, [-1.0, 1.0, 0.0]);
    let cube = render(false, wall_speaker);
    assert!(sphere.iter().any(|x| x.abs() > 1e-6), "silent render");
    let gap = sphere
        .iter()
        .zip(&cube)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0f32, f32::max);
    assert!(gap < 1e-5, "max sample gap {gap}");
}

/// The sphere reading is the direct path's alone: the virtual room pans
/// through the speaker stage and keeps the room model.
#[test]
fn binaural_sphere_reading_leaves_the_virtual_room_alone() {
    let cascaded = |sphere: bool| {
        move |binaural: &mut crate::live_params::BinauralLiveParams| {
            binaural.mode = crate::live_params::BinauralMode::Cascaded;
            binaural.sphere_coordinates = sphere;
        }
    };
    let corner = [-1.0, 1.0, 1.0];
    let off = render_binaural_object(corner, cascaded(false));
    let on = render_binaural_object(corner, cascaded(true));
    assert!(off.iter().any(|x| x.abs() > 1e-6), "silent render");
    assert_eq!(on, off);
}

/// Regression: the master gain must scale the binaural output exactly like
/// it scales the speaker path (it used to be applied only in the VBAP
/// branch, so the master control was inert on headphones).
#[test]
fn binaural_output_follows_master_gain() {
    fn build() -> SpatialRenderer {
        let layout = SpeakerLayout::preset("7.1.4").unwrap();
        SpatialRenderer::new(test_support::spec(layout)).unwrap()
    }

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
        let mut r = build();
        {
            let mut live = r.control.live.write();
            live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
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
            "master gain not applied: {a} vs {b}"
        );
    }
}

/// The binaural ears carry dedicated live params (they used to ride the
/// first two speaker slots, which now belong to the virtual FL/FR rows in
/// cascaded mode): muting ear 0 must silence the left ear and leave the
/// right ear untouched.
#[test]
fn binaural_ear_mute_uses_dedicated_ear_params() {
    let layout = SpeakerLayout::preset("7.1.4").unwrap();
    let mut r = SpatialRenderer::new(test_support::spec(layout)).unwrap();
    {
        let mut live = r.control.live.write();
        live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
        live.binaural.ears[0].muted = true;
    }

    let pcm: Vec<f32> = (0..40).map(|i| (i * 7 % 13) as f32 / 13.0 - 0.5).collect();
    let event = vec![SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(40),
        size: Some([0.0, 0.0, 0.0]),
        position: Some([0.0, 1.0, 0.0]),
        sample_pos: Some(0),
        object_id: None,
    }];
    let mut out = Vec::new();
    for i in 0..PAST_HEADPHONE_LATENCY {
        let ev: &[SpatialChannelEvent] = if i == 0 { &event } else { &[] };
        out = r
            .render_frame(&pcm, 1, ev, Vec::new(), false)
            .unwrap()
            .samples;
    }
    let e_l: f32 = out.iter().step_by(2).map(|x| x * x).sum();
    let e_r: f32 = out.iter().skip(1).step_by(2).map(|x| x * x).sum();
    assert!(e_l == 0.0, "left ear not silenced: {e_l}");
    assert!(e_r > 1e-6, "right ear should still play: {e_r}");
}

/// Binaural mode must carry the speaker path's overload policy (issue #149):
/// the clip flag always fires above 0 dBFS (with the ear in the first two
/// speaker slots, the same slots the headphone L/R rows ride), and auto-gain
/// folds the correction into the shared master gain.
#[test]
fn binaural_clipping_flags_ear_and_auto_gain_reduces_master() {
    fn build() -> SpatialRenderer {
        let layout = SpeakerLayout::preset("7.1.4").unwrap();
        SpatialRenderer::new(test_support::spec(layout)).unwrap()
    }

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

    let hot = |auto_gain: bool| -> SpatialRenderer {
        let r = build();
        let mut live = r.control.live.write();
        live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
        // Hot enough that the HRIR-summed stereo bus exceeds 0 dBFS.
        live.master_gain = 16.0;
        live.options.auto_gain = auto_gain;
        drop(live);
        r
    };
    let frames = |r: &mut SpatialRenderer, n: usize| {
        for i in 0..n {
            let ev: &[SpatialChannelEvent] = if i == 0 { &event } else { &[] };
            r.render_frame(&pcm, 1, ev, Vec::new(), false).unwrap();
        }
    };
    let render = |auto_gain: bool| -> SpatialRenderer {
        let mut r = hot(auto_gain);
        frames(&mut r, PAST_HEADPHONE_LATENCY);
        r
    };

    // Auto-gain off: the flag must still fire (UI indicators), the master
    // gain must stay untouched.
    let r = render(false);
    let clip = r.control.take_clip_pending();
    assert!(
        matches!(clip, Some(0) | Some(1)),
        "clip flag not raised for an ear slot: {clip:?}"
    );
    assert!(!r.auto_gain_triggered(), "auto-gain fired while disabled");
    assert_eq!(r.control.live.read().master_gain, 16.0);

    // Auto-gain on: correction folded into the master gain, trigger visible.
    let r = render(true);
    assert!(
        matches!(r.control.take_clip_pending(), Some(0) | Some(1)),
        "clip flag not raised with auto-gain on"
    );
    assert!(r.auto_gain_triggered(), "auto-gain did not trigger");
    let master = r.control.live.read().master_gain;
    assert!(
        master < 16.0,
        "master gain not reduced by auto-gain: {master}"
    );

    // A control write in progress (#670): the render thread does not wait
    // for it — on one thread, waiting would never end — it skips the fold,
    // and a clipping frame after the write folds instead.
    let mut r = hot(true);
    let control = r.renderer_control();
    let held = control.live.write();
    frames(&mut r, PAST_HEADPHONE_LATENCY);
    assert!(
        matches!(r.control.take_clip_pending(), Some(0) | Some(1)),
        "clip flag not raised while a write is held"
    );
    assert!(!r.auto_gain_triggered(), "folded through a held write");
    drop(held);
    frames(&mut r, 1);
    assert!(
        r.auto_gain_triggered(),
        "auto-gain did not fold after the write"
    );
    assert!(r.control.live.read().master_gain < 16.0);
}

/// The hosts seed the config after the renderer exists, so construction
/// builds the HRIR set on the defaults. Once the seed is done,
/// `prepare_speaker_stage` builds the set it asks for: the first frames play
/// the configured set, with no rebuild queued behind them. A sample rate
/// change rebuilds the stage on the live value too.
#[test]
fn the_configured_hrir_set_is_built_before_the_first_frame() {
    let default_eq = crate::live_params::DEFAULT_DIFFUSE_FIELD_EQ;
    let layout = SpeakerLayout::preset("7.1.4").unwrap();
    let mut r = SpatialRenderer::new(test_support::small_grid_spec(layout)).unwrap();
    assert_eq!(r.binaural.grid_diffuse_field_eq(), default_eq);
    {
        // What a config holding the other value seeds.
        let mut live = r.control.live.write();
        live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
        live.binaural.diffuse_field_eq = !default_eq;
    }
    r.prepare_speaker_stage().unwrap();
    assert_eq!(
        r.binaural.grid_diffuse_field_eq(),
        !default_eq,
        "the first frame would play the default set"
    );
    assert!(!r.binaural.rebuild_pending());

    r.set_sample_rate(44_100).unwrap();
    assert_eq!(
        r.binaural.grid_diffuse_field_eq(),
        !default_eq,
        "a rate change rebuilt the set on the default"
    );

    // Another source and head radius than the defaults.
    r.control.live.write().binaural.hrir_source = crate::binaural::HrirSource::Synthetic;
    r.control.live.write().binaural.head_radius_m = 0.07;
    r.prepare_speaker_stage().unwrap();
    assert_eq!(
        r.binaural.grid_source(),
        &crate::binaural::HrirSource::Synthetic
    );
    assert!(!r.binaural.rebuild_pending());
}

/// Speaker output does not convolve HRIRs: preparing its stage builds no
/// HRIR set, whatever the binaural options say.
#[test]
fn speaker_output_builds_no_hrir_set_when_prepared() {
    let layout = SpeakerLayout::preset("7.1.4").unwrap();
    let mut r = SpatialRenderer::new(test_support::small_grid_spec(layout)).unwrap();
    {
        let mut live = r.control.live.write();
        live.binaural.output_mode = crate::live_params::OutputMode::SpeakerArray;
        live.binaural.diffuse_field_eq = !crate::live_params::DEFAULT_DIFFUSE_FIELD_EQ;
        live.binaural.hrir_source = crate::binaural::HrirSource::Synthetic;
    }
    let generation = r.binaural.grid_generation();
    r.prepare_speaker_stage().unwrap();
    assert_eq!(r.binaural.grid_generation(), generation);
}
