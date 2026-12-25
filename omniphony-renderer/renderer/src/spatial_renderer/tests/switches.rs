//! Changes of output mode, layout and sample rate while a stream plays, and
//! the width of the frames around them.

use super::*;

/// Regression for the shared-`ChannelState` width hazard: `RampMode::Interp`
/// caches per-band gains sized to the mixing layout; switching the active mix
/// stage between the physical layout (12) and the virtual cascade layout (13)
/// must re-seed them instead of indexing stale widths (which used to be an
/// out-of-bounds panic risk). Round-trips speaker → cascaded binaural →
/// speaker with a live object under Interp and checks output stays sane.
#[test]
fn interp_survives_speaker_cascade_width_switch() {
    let mut r = build_cascade_test_renderer(LiveEvaluationMode::PrecomputedCartesian, false);
    {
        let ctrl = r.control.clone();
        let mut live = ctrl.live.write();
        live.options.ramp_mode = crate::live_params::RampMode::Interp;
        live.binaural.mode = crate::live_params::BinauralMode::Cascaded;
    }
    let pcm: Vec<f32> = (0..40).map(|i| (i * 7 % 13) as f32 / 13.0 - 0.5).collect();
    let event = vec![SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(40),
        size: Some([0.0, 0.0, 0.0]),
        position: Some([0.4, 0.6, 0.2]),
        sample_pos: Some(0),
        object_id: None,
    }];

    let set_mode = |r: &mut SpatialRenderer, mode: crate::live_params::OutputMode| {
        r.control.live.write().binaural.output_mode = mode;
    };
    // Seed interp state on the 12-wide speaker path.
    let out = r.render_frame(&pcm, 1, &event, Vec::new(), false).unwrap();
    assert_eq!(out.samples.len(), 40 * 12);
    // Switch to the 13-wide cascade, render, and back — must not panic and
    // must keep producing signal. A mode change is deliberately not instant:
    // the old path keeps rendering while it fades out (see `OutputModeFade`),
    // so pump frames until the new width appears.
    set_mode(&mut r, crate::live_params::OutputMode::Binaural);
    let out = render_until_width(&mut r, &pcm, 40 * 2);
    assert_eq!(out.samples.len(), 40 * 2, "cascade output must be stereo");
    set_mode(&mut r, crate::live_params::OutputMode::SpeakerArray);
    let out = render_until_width(&mut r, &pcm, 40 * 12);
    assert_eq!(out.samples.len(), 40 * 12);
    assert!(
        out.samples.iter().any(|s| s.abs() > 1e-6),
        "speaker output must survive the round-trip"
    );
}

/// A headphone request made before the first frame (a config read after the
/// renderer was built) is the width the host is told, and the width that
/// frame comes out at: the first render takes the request without a fade, so
/// sizing the sink for the speakers lost the opening block to a rebuild.
#[test]
fn width_before_the_first_frame_is_the_width_it_renders_at() {
    let mut r = renderer_for_layout(SpeakerLayout::preset("7.1.4").unwrap());
    assert_eq!(r.output_channel_count(), 12);
    r.control.live.write().binaural.output_mode = crate::live_params::OutputMode::Binaural;
    assert_eq!(r.output_channel_count(), 2, "the width the host sizes from");
    assert!(!r.output_is_speaker_array());
    assert_eq!(r.output_channel_names(), ["FL", "FR"]);
    let pcm = vec![0.25f32; 40];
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
    let out = r.render_frame(&pcm, 1, &event, Vec::new(), false).unwrap();
    assert_eq!(out.n_channels, 2, "the width the first frame renders at");
    // From then on a request goes through the fade: the width stays the
    // rendered one until the fade swaps the chains.
    r.control.live.write().binaural.output_mode = crate::live_params::OutputMode::SpeakerArray;
    assert_eq!(r.output_channel_count(), 2);
}

/// Render until the output-mode cross-fade has settled at `expect_samples`.
///
/// A live mode change is deferred: the outgoing path keeps rendering while it
/// ramps to silence, so the new channel width only appears a few blocks later
/// (see `OutputModeFade`). Every frame in between is still self-consistent —
/// that is the invariant the fade protects — so this just pumps until the width
/// changes, and fails loudly rather than looping forever.
fn render_until_width(
    r: &mut SpatialRenderer,
    pcm: &[f32],
    expect_samples: usize,
) -> RenderedFrame {
    for _ in 0..64 {
        let out = r.render_frame(pcm, 1, &[], Vec::new(), false).unwrap();
        assert_eq!(
            out.samples.len(),
            out.n_channels * (pcm.len() / 1),
            "every frame must describe its own geometry, mid-fade included"
        );
        if out.samples.len() == expect_samples {
            return out;
        }
    }
    panic!("output-mode cross-fade never settled at {expect_samples} samples");
}

/// A rendered frame must describe its own geometry, so a live output-mode flip
/// cannot make the caller mis-read it.
///
/// The engine used to pair `rendered.samples` with a freshly-read
/// `output_channel_count()`. The OSC listener flips that mode on another
/// thread, so a switch to speakers landing after a binaural render published
/// "12 channels" for 2-channel data; the host then copied `n_frames * 12`
/// floats out of a buffer holding a sixth of that, reading adjacent heap and
/// playing it as PCM. Only on the way back to speakers, because that is the
/// direction where the count grows.
#[test]
fn rendered_frame_reports_the_geometry_it_produced() {
    let mut renderer = SpatialRenderer::new(RendererSpec {
        vbap_position_interpolation: false,
        ..test_support::spec(SpeakerLayout::preset("7.1.4").unwrap())
    })
    .unwrap();

    let frames = 40;
    let pcm: Vec<f32> = (0..frames)
        .map(|i| (i * 7 % 13) as f32 / 13.0 - 0.5)
        .collect();
    let event = vec![SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(frames as u32),
        size: Some([0.0, 0.0, 0.0]),
        position: Some([0.3, -0.2, 0.4]),
        sample_pos: Some(0),
        object_id: None,
    }];

    let speakers = renderer.num_speakers();
    assert!(
        speakers > 2,
        "7.1.4 must have more channels than a stereo pair"
    );

    let spk = renderer
        .render_frame(&pcm, 1, &event, Vec::new(), false)
        .unwrap();
    assert_eq!(
        spk.n_channels, speakers,
        "speaker render reports its own width"
    );
    assert_eq!(spk.samples.len(), frames * spk.n_channels);

    renderer.control.live.write().binaural.output_mode = crate::live_params::OutputMode::Binaural;

    // The switch is deferred by the cross-fade, so the width changes a few
    // blocks later. `render_until_width` asserts the geometry invariant on every
    // frame it pumps, mid-fade ones included.
    let bin = render_until_width(&mut renderer, &pcm, frames * 2);
    assert_eq!(bin.n_channels, 2, "binaural render is a stereo ear pair");
    assert_eq!(bin.samples.len(), frames * bin.n_channels);

    // The regression: flipping back to speakers after the render must not
    // retroactively change what this frame says about itself.
    renderer.control.live.write().binaural.output_mode =
        crate::live_params::OutputMode::SpeakerArray;
    assert_eq!(
        bin.n_channels, 2,
        "a completed binaural frame must keep reporting 2 channels even though \
         the live mode now says speakers — this is exactly the mismatch that \
         made the host read past the end of the buffer"
    );
    assert_eq!(bin.samples.len(), frames * bin.n_channels);
}

/// What Studio does to a playing renderer: the layout swapped for one with
/// fewer, then more speakers, and the stream's sample rate changed. The
/// output keeps the width it was opened with: a smaller layout fills its
/// first channels, a larger one is refused with a reason for the clients and
/// the previous layout keeps playing (its gains would land past the stage's
/// gain sets). Every frame stays finite and the renderer keeps sounding; a
/// per-speaker setting left on a speaker the new layout does not have is
/// ignored, not a crash.
#[test]
fn a_playing_renderer_survives_layout_and_sample_rate_changes() {
    const FRAMES: usize = 480;
    const WIDTH: usize = 12;
    let mut r = renderer_for_layout(SpeakerLayout::preset("7.1.4").unwrap());
    let control = r.renderer_control();
    let event = SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(0),
        size: Some([0.0, 0.0, 0.0]),
        position: Some([0.3, 0.8, 0.2]),
        sample_pos: Some(0),
        object_id: None,
    };
    let mut block = 0;
    // Render until a frame sounds on channels `from..used` and on none past
    // `used`, checking every frame on the way. (The object sounds on a
    // height speaker of 7.1.4, channel 9: `from` 6 tells 7.1.4 from 5.1.)
    // The bands are built on a worker thread: wait for it by the clock, not
    // by a count of blocks, so a slow runner is not reported as a failure.
    const PATIENCE: std::time::Duration = std::time::Duration::from_secs(20);
    let mut play_until = |r: &mut SpatialRenderer, from: usize, used: usize| {
        let deadline = std::time::Instant::now() + PATIENCE;
        while std::time::Instant::now() < deadline {
            // The object's metadata in every block, as a stream carries it: a
            // sample-rate change is a new stream and resets what it knew.
            let events = std::slice::from_ref(&event);
            let frame = r
                .render_frame(&noise_block(1, FRAMES, block), 1, events, Vec::new(), false)
                .unwrap();
            block += 1;
            assert_eq!(
                frame.n_channels, WIDTH,
                "the output keeps the width it was opened with"
            );
            assert_eq!(frame.samples.len(), FRAMES * WIDTH);
            assert!(
                frame.samples.iter().all(|s| s.is_finite()),
                "non-finite output"
            );
            let energy = |c: usize| {
                frame
                    .samples
                    .iter()
                    .skip(c)
                    .step_by(WIDTH)
                    .map(|x| x * x)
                    .sum::<f32>()
            };
            if (from..used).any(|c| energy(c) > 0.0) && (used..WIDTH).all(|c| energy(c) == 0.0) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("the renderer never settled on channels {from}..{used}");
    };
    let publish = |preset: &str| {
        control.with_editable_layout(|l| *l = SpeakerLayout::preset(preset).unwrap());
        control.bump_geometry_generation();
        let plan = control.prepare_topology_rebuild().expect("plan");
        let topology = plan
            .build_topology_reusing(Some(&control.active_topology()))
            .expect("topology");
        control.publish_topology(topology);
    };
    play_until(&mut r, 6, WIDTH);

    // A setting for the last 7.1.4 speaker, which 5.1 does not have.
    control.live.write().speakers.entry(11).or_default().gain = 0.0;
    control.mark_speaker_params_dirty();
    publish("5.1");
    play_until(&mut r, 0, 6);
    assert_eq!(control.take_band_build_error(), None);

    // Wider than the output: refused, the 5.1 bands keep playing.
    publish("9.1.6");
    // The 5.1 bands stay installed meanwhile, so every block settles at once:
    // wait for the worker's reply, with the 5.1 output checked on the way.
    let deadline = std::time::Instant::now() + PATIENCE;
    let error = loop {
        play_until(&mut r, 0, 6);
        if let Some(error) = control.take_band_build_error() {
            break error;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the wider layout is refused with a reason"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    assert!(
        error.contains("16 speakers") && error.contains("restart"),
        "{error}"
    );
    play_until(&mut r, 0, 6);

    // Back to a layout that fits: built, and the error taken back.
    publish("7.1.4");
    control.live.write().speakers.remove(&11);
    control.mark_speaker_params_dirty();
    play_until(&mut r, 6, WIDTH);
    assert_eq!(control.take_band_build_error().as_deref(), Some(""));

    for rate in [44_100, 96_000, 48_000] {
        r.set_sample_rate(rate).expect("sample rate");
        play_until(&mut r, 6, WIDTH);
    }
}

/// A mode change must be ramped, not stepped.
///
/// The binaural and speaker paths are independent DSP chains; swapping them
/// mid-sample steps the waveform and clicks. The switch therefore fades the
/// outgoing path to silence, changes mode at the bottom, and fades the incoming
/// one back up. This pins both halves: the last block of the old width must end
/// near silence, and the first block of the new width must start there.
#[test]
fn an_output_mode_change_is_ramped_not_stepped() {
    let mut r = SpatialRenderer::new(RendererSpec {
        vbap_position_interpolation: false,
        ..test_support::spec(SpeakerLayout::preset("7.1.4").unwrap())
    })
    .unwrap();

    // Steady input, so any envelope in the output is the fade and not the
    // programme.
    let frames = 40;
    let pcm: Vec<f32> = vec![0.5; frames];
    let event = vec![SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(frames as u32),
        size: Some([0.0, 0.0, 0.0]),
        position: Some([0.3, -0.2, 0.4]),
        sample_pos: Some(0),
        object_id: None,
    }];

    let speakers = r.num_speakers();
    // Settle on the speaker path and confirm it is actually producing signal.
    let mut last = r.render_frame(&pcm, 1, &event, Vec::new(), false).unwrap();
    for _ in 0..4 {
        last = r.render_frame(&pcm, 1, &event, Vec::new(), false).unwrap();
    }
    let steady_peak = last.samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(
        steady_peak > 1e-3,
        "speaker path must produce signal to fade"
    );

    r.control.live.write().binaural.output_mode = crate::live_params::OutputMode::Binaural;

    // Pump until the width flips, keeping the final old-width block.
    let mut last_old = None;
    let mut first_new = None;
    for _ in 0..64 {
        let out = r.render_frame(&pcm, 1, &event, Vec::new(), false).unwrap();
        if out.n_channels == speakers {
            last_old = Some(out);
        } else {
            first_new = Some(out);
            break;
        }
    }
    let last_old = last_old.expect("expected blocks on the outgoing width");
    let first_new = first_new.expect("the cross-fade never reached the new width");

    let tail_peak = last_old.samples[last_old.samples.len() - speakers..]
        .iter()
        .fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(
        tail_peak < steady_peak * 0.2,
        "the outgoing path must ramp to near silence before the mode changes \
         (tail {tail_peak:.5} vs steady {steady_peak:.5})"
    );

    // The incoming path is behind its input: on to the block its sound
    // starts in, `sound` samples from the switch.
    let sound = r.output_latency_samples();
    let mut incoming = first_new.samples;
    while incoming.len() < 2 * (sound + frames) {
        let out = r.render_frame(&pcm, 1, &event, Vec::new(), false).unwrap();
        incoming.extend(out.samples);
    }
    let peak = |s: &[f32]| s.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    let head_peak = peak(&incoming[..2 * (sound + 1)]);
    let new_peak = peak(&incoming[..2 * (sound + frames)]);
    assert!(new_peak > 1e-3, "the incoming path must produce signal");
    assert!(
        head_peak <= new_peak * 0.5,
        "the incoming path must start from silence, not at full level \
         (head {head_peak:.5} vs block peak {new_peak:.5})"
    );
}

/// A headphone renderer (see [`headphone_renderer`]) after half a second of
/// silence, its two channels (the LFE's bed, an object straight ahead) placed
/// and faded in.
fn settled_headphones(render: &str) -> SpatialRenderer {
    settled(headphone_renderer(render))
}

/// See [`settled_headphones`].
fn settled(mut r: SpatialRenderer) -> SpatialRenderer {
    let event = |channel_idx: usize, is_bed: bool| SpatialChannelEvent {
        channel_idx,
        is_bed,
        gain_db: Some(0.0),
        ramp_length: Some(0),
        size: (!is_bed).then_some([0.0, 0.0, 0.0]),
        position: (!is_bed).then_some([0.0, 1.0, 0.0]),
        sample_pos: Some(0),
        object_id: None,
    };
    for i in 0..50 {
        let events = [event(0, true), event(1, false)];
        let events = if i == 0 { &events[..] } else { &[] };
        r.render_frame(&[0.0; 960], 2, events, Vec::new(), false)
            .unwrap();
    }
    r
}

/// Choosing a room and going back to the HRTFs, or the reverse, plays nothing
/// of what was heard before the first choice. A stage is not called while the
/// other one renders, so it holds the last milliseconds it was fed; they came
/// out at full level when it was taken up again.
#[test]
fn a_headphone_stage_taken_up_again_replays_nothing() {
    use crate::binaural::HrirSource;
    let peak = |r: &mut SpatialRenderer, pcm: &[f32]| {
        let out = r.render_frame(pcm, 2, &[], Vec::new(), false).unwrap();
        assert_eq!(out.samples.len(), pcm.len(), "stereo, one frame per frame");
        out.samples.iter().fold(0.0f32, |m, v| m.max(v.abs()))
    };
    let silence = [0.0f32; 960];
    let mut impulse = silence;
    // On the object, at the very end of the block: all of it is still due.
    impulse[959] = 1.0;
    for hrtf_first in [true, false] {
        // A room with an echo, still heard once the stage is past its latency.
        let mut room = vec![0.0f32; 512];
        (room[0], room[400]) = (1.0, 0.5);
        let mut r = settled(headphone_renderer_in("brir", room));
        let room = r.control.live.read().binaural.hrir_source.clone();
        let (first, second) = if hrtf_first {
            (HrirSource::default(), room)
        } else {
            (room, HrirSource::default())
        };
        let choose = |r: &SpatialRenderer, source: &HrirSource| {
            r.control.live.write().binaural.hrir_source = source.clone();
        };
        choose(&r, &first);
        for _ in 0..4 {
            peak(&mut r, &silence);
        }
        // It is due in the next block, if nothing else is chosen...
        peak(&mut r, &impulse);
        let due = peak(&mut r, &silence);
        assert!(due > 0.05, "hrtf first: {hrtf_first}: the impulse at {due}");
        for _ in 0..4 {
            peak(&mut r, &silence);
        }
        // ...and gone for good if something is. The block after the choice is
        // the last the stage renders, faded out by its end.
        choose(&r, &second);
        peak(&mut r, &impulse);
        for _ in 0..4 {
            peak(&mut r, &silence);
        }
        choose(&r, &first);
        for block in 0..4 {
            let replayed = peak(&mut r, &silence);
            assert!(
                replayed < 1e-6,
                "hrtf first: {hrtf_first}: {replayed} replayed in block {block}"
            );
        }
    }
}

/// Another way to render the headphones (through the virtual room or not, in
/// a measured room or not) is taken up like another output mode: what played
/// fades out, on the bands it had, and what comes fades in. The new stage
/// starts silent, so without the first ramp the sound stopped dead.
#[test]
fn a_change_of_headphone_render_is_faded_not_cut() {
    use crate::binaural::HrirSource;
    use crate::live_params::{BinauralMode, CrossoverType};
    const BLOCK: usize = 48;
    // Every render after every other one.
    const RENDERS: [&str; 7] = [
        "direct", "cascaded", "brir", "cascaded", "direct", "brir", "direct",
    ];
    // Blocks between two changes, tens of them so that each comes at the same
    // point of the tone, near a peak; and the gap allowed, about two ramps
    // and the longest latency.
    for (setup, first, every, gap) in [
        ("the user's layout", 63, 40, 480),
        ("the room's layout", 68, 40, 480),
        ("a bed, the room's layout", 68, 40, 480),
        ("bass limits, FIR crossover", 203, 200, 6_000),
    ] {
        // The room with the user's layout, or on its own loudspeakers.
        let mut r = match setup {
            "the user's layout" => headphone_renderer("brir"),
            "bass limits, FIR crossover" => {
                let r = brir_layout_test_renderer_on(layout_from_80_hz(), true);
                r.control.live.write().options.crossover_type = CrossoverType::Fir;
                r
            }
            _ => brir_layout_test_renderer(true),
        };
        r.set_synchronous_stage_builds(true);
        let is_bed = setup.starts_with("a bed");
        if is_bed {
            r.configure_channel_routing(&[ChannelRoute::Direct(bridge_api::RChannelLabel::L)]);
        }
        let channels = if setup == "the user's layout" { 2 } else { 1 };
        let room = r.control.live.read().binaural.hrir_source.clone();
        let choose = |r: &SpatialRenderer, render: &str| {
            let mut live = r.control.live.write();
            live.binaural.hrir_source = match render {
                "brir" => room.clone(),
                _ => HrirSource::Synthetic,
            };
            live.binaural.mode = match render {
                "direct" => BinauralMode::Direct,
                _ => BinauralMode::Cascaded,
            };
        };
        choose(&r, RENDERS[0]);
        let mut out: Vec<f32> = Vec::new();
        for block in 0..first + every * (RENDERS.len() - 1) {
            if block >= first && (block - first).is_multiple_of(every) {
                choose(&r, RENDERS[1 + (block - first) / every]);
            }
            let mut pcm = vec![0.0f32; channels * BLOCK];
            for (i, frame) in pcm.chunks_mut(channels).enumerate() {
                let t = (block * BLOCK + i) as f32;
                frame[channels - 1] = 0.5 * (std::f32::consts::TAU * t / 480.0).sin();
            }
            let event = [SpatialChannelEvent {
                channel_idx: channels - 1,
                is_bed,
                gain_db: Some(0.0),
                ramp_length: Some(0),
                size: (!is_bed).then_some([0.0, 0.0, 0.0]),
                position: (!is_bed).then_some([-0.7, 0.7, 0.0]),
                sample_pos: Some(0),
                object_id: None,
            }];
            let events = if block == 0 { &event[..] } else { &[] };
            let frame = r
                .render_frame(&pcm, channels, events, Vec::new(), false)
                .unwrap();
            out.extend(frame.samples.iter().step_by(2));
        }
        let peak = |s: &[f32]| s.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        for (change, renders) in RENDERS.windows(2).enumerate() {
            let what = format!("{} to {}, {setup}", renders[0], renders[1]);
            let at = (first + change * every) * BLOCK;
            let sound = &out[at - 960..at + every * BLOCK];
            let before = peak(&sound[..960]);
            let after = peak(&sound[sound.len() - 960..]);
            assert!(before > 0.01 && after > 0.01, "{what}: {before}, {after}");
            // A cut is a corner of the order of the level itself. A 5 ms
            // ramp's is 4e-3 of it, and up to 6e-2 where the response of the
            // head or of the room sets in some samples into the ramp.
            let corner = sound
                .windows(3)
                .fold(0.0f32, |m, w| m.max((w[0] - 2.0 * w[1] + w[2]).abs()));
            assert!(
                corner < 0.1 * before.max(after),
                "{what}: a corner of {corner} in a tone of {before}, then {after}"
            );
            // And not for longer than two ramps and the longest latency.
            let (mut run, mut longest) = (0usize, 0usize);
            for v in &sound[960..] {
                run = if v.abs() < 1e-6 { run + 1 } else { 0 };
                longest = longest.max(run);
            }
            assert!(longest < gap, "{what}: silent for {longest} samples");
        }
    }
}

/// The speakers chosen at any point of a change of headphone render: what is
/// still heard on the headphones is never cut, not even when the choice comes
/// between the two ramps.
#[test]
fn leaving_the_headphones_during_a_change_of_render_cuts_nothing() {
    use crate::live_params::OutputMode;
    const BLOCK: usize = 48;
    // The block the room is chosen in, near a peak of the tone.
    const CHANGE: usize = 63;
    let mut r = settled_headphones("cascaded");
    r.set_synchronous_stage_builds(true);
    let hrtf = r.control.live.read().binaural.hrir_source.clone();
    let with_room = headphone_renderer("brir");
    let room = with_room.control.live.read().binaural.hrir_source.clone();
    r.brir = with_room.brir;
    for wait in 0..16 {
        // Back on the headphones, without the room.
        {
            let mut live = r.control.live.write();
            live.binaural.hrir_source = hrtf.clone();
            live.binaural.output_mode = OutputMode::Binaural;
        }
        let mut left: Vec<f32> = Vec::new();
        let mut speakers = false;
        for block in 0..CHANGE + 50 {
            if block == CHANGE {
                r.control.live.write().binaural.hrir_source = room.clone();
            }
            if block == CHANGE + wait {
                r.control.live.write().binaural.output_mode = OutputMode::SpeakerArray;
            }
            let mut pcm = [0.0f32; 2 * BLOCK];
            for (i, frame) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let t = (block * BLOCK + i) as f32;
                frame[1] = 0.5 * (std::f32::consts::TAU * t / 480.0).sin();
            }
            let out = r.render_frame(&pcm, 2, &[], Vec::new(), false).unwrap();
            speakers = out.samples.len() != pcm.len();
            if speakers && block >= CHANGE {
                break;
            }
            if block >= CHANGE - 20 {
                left.extend(out.samples.iter().step_by(2));
            }
        }
        assert!(speakers, "wait {wait}: still on headphones");
        // Silent where it ends, as the speakers take over.
        left.extend([0.0; 2]);
        let peak = left.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!(peak > 0.05, "wait {wait}: {peak}");
        let corner = left
            .windows(3)
            .fold(0.0f32, |m, w| m.max((w[0] - 2.0 * w[1] + w[2]).abs()));
        assert!(
            corner < 0.1 * peak,
            "wait {wait}: a corner of {corner} in a tone of {peak}"
        );
    }
}

/// Headphones to speakers and back before the fade-out is over: the headphone
/// stage never stopped, so its sound comes back at the bottom of the ramp and
/// not a latency later.
#[test]
fn flipping_back_during_the_fade_out_adds_no_silence() {
    use crate::live_params::OutputMode;
    for render in ["direct", "cascaded", "brir"] {
        let mut r = settled_headphones(render);
        let mut t = 0usize;
        let mut play = |r: &mut SpatialRenderer, frames: usize| -> Vec<f32> {
            let mut pcm = vec![0.0f32; 2 * frames];
            for frame in pcm.as_chunks_mut::<2>().0 {
                frame[1] = 0.5 * (std::f32::consts::TAU * t as f32 / 48.0).sin();
                t += 1;
            }
            let out = r.render_frame(&pcm, 2, &[], Vec::new(), false).unwrap();
            assert_eq!(out.samples.len(), pcm.len(), "still headphones");
            out.samples.iter().step_by(2).copied().collect()
        };
        for _ in 0..4 {
            play(&mut r, 480);
        }
        let set = |r: &SpatialRenderer, mode| r.control.live.write().binaural.output_mode = mode;
        set(&r, OutputMode::SpeakerArray);
        let mut left = play(&mut r, 48);
        set(&r, OutputMode::Binaural);
        for _ in 0..40 {
            left.extend(play(&mut r, 48));
        }
        let peak = left[960..].iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!(peak > 0.05, "{render}: no sound after the flip: {peak}");
        let (mut run, mut longest) = (0usize, 0usize);
        for v in &left {
            run = if v.abs() < 1e-6 { run + 1 } else { 0 };
            longest = longest.max(run);
        }
        assert!(longest < 48, "{render}: silent for {longest} samples");
    }
}

/// A headphone path that fades in after a switch from the speakers does so
/// from where its sound starts: it is behind its input by its latency, most
/// of the fade's own length, and a ramp that ran meanwhile would let the
/// sound in at nearly full level.
#[test]
fn a_headphone_path_fades_in_where_its_sound_starts() {
    let event = SpatialChannelEvent {
        channel_idx: 1,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(0),
        size: Some([0.0, 0.0, 0.0]),
        position: Some([0.0, 1.0, 0.0]),
        sample_pos: Some(0),
        object_id: None,
    };
    // A steady level on the object, nothing on the LFE.
    let pcm = [0.0f32, 0.5].repeat(40);
    for render in ["direct", "cascaded", "brir"] {
        let mut r = headphone_renderer(render);
        let set_mode =
            |r: &SpatialRenderer, mode| r.control.live.write().binaural.output_mode = mode;
        set_mode(&r, crate::live_params::OutputMode::SpeakerArray);
        let block = |r: &mut SpatialRenderer, i: usize| {
            let events = std::slice::from_ref(&event);
            let events = if i == 0 { events } else { &[] };
            r.render_frame(&pcm, 2, events, Vec::new(), false).unwrap()
        };
        for i in 0..50 {
            block(&mut r, i);
        }
        set_mode(&r, crate::live_params::OutputMode::Binaural);
        let mut left = Vec::new();
        for i in 1..200 {
            let out = block(&mut r, i);
            if out.n_channels == 2 {
                left.extend(out.samples.iter().step_by(2).map(|v| v.abs()));
            }
        }
        let settled = left[left.len() - 1];
        assert!(settled > 0.1, "{render}: silent at {settled}");
        // The first tenth of the 5 ms ramp, from where the sound starts.
        let sound = r.output_latency_samples();
        let start = left[..sound + 24].iter().fold(0.0f32, |m, v| m.max(*v));
        assert!(
            start < 0.15 * settled,
            "{render}: the sound starts at {start} of {settled}"
        );
        let end = left[sound + 480..].iter().fold(f32::MAX, |m, v| m.min(*v));
        assert!(
            end > 0.9 * settled,
            "{render}: {end} of {settled} after the ramp"
        );
    }
}

/// A layout edited while the speakers play is the one the headphones come
/// back on, in the HRTF's virtual room and in a BRIR's. Neither follows the
/// layout while they are off, and the edits free the topology they last
/// followed: its address may go to the one they come back on, which must
/// count as another layout all the same.
#[test]
fn headphones_come_back_on_the_layout_edited_without_them() {
    use crate::binaural::brir_stage::test_support::synth_set;
    use crate::live_params::{BinauralMode, OutputMode};

    let pcm = vec![0.25f32; 40];
    for room in [false, true] {
        let mut r = build_cascade_test_renderer(LiveEvaluationMode::Realtime, false);
        let control = r.renderer_control();
        control.live.write().binaural.mode = BinauralMode::Cascaded;
        if room {
            control.live.write().binaural.hrir_source =
                crate::binaural::HrirSource::Brir("synthetic (installed below)".into());
            let set = synth_set(&[30.0, -30.0, 0.0, 90.0, -90.0, 150.0, -150.0], &[0.0], 400);
            r.brir.install_set(set, 12);
        }
        let listen_on = |r: &mut SpatialRenderer, mode: OutputMode| {
            control.live.write().binaural.output_mode = mode;
            // Past the cross-fade of the output modes.
            for _ in 0..20 {
                r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
            }
            settle(r, &pcm);
        };
        let mut serials = vec![r.speaker_stage.layout_serial()];
        for round in 0..8 {
            listen_on(&mut r, OutputMode::Binaural);
            let front: Vec<f64> = r.speaker_stage.virtual_speakers.bin_pos[..2]
                .iter()
                .map(|p| p[0])
                .collect();
            let (x, emitters) = if round % 2 == 0 {
                ([-1.0, 1.0], [Some(0), Some(1)])
            } else {
                ([1.0, -1.0], [Some(1), Some(0)])
            };
            assert_eq!(front, x, "room {room}, round {round}");
            if room {
                assert_eq!(r.brir.bus_emitters()[..2], emitters, "round {round}");
            }
            let followed = Arc::as_ptr(&control.active_topology()) as usize;

            // The front pair trades places, and the layout is published a few
            // times, until its topology has the address of the one followed
            // last if the allocator gives it back.
            listen_on(&mut r, OutputMode::SpeakerArray);
            control.with_editable_layout(|layout| {
                for speaker in &mut layout.speakers[..2] {
                    speaker.x = -speaker.x;
                }
            });
            control.bump_geometry_generation();
            for _ in 0..4 {
                let topology = control
                    .prepare_topology_rebuild()
                    .expect("plan")
                    .build_topology_reusing(Some(&control.active_topology()))
                    .expect("topology");
                control.publish_topology(topology);
                settle(&mut r, &pcm);
                let serial = r.speaker_stage.layout_serial();
                assert!(!serials.contains(&serial), "room {room}, round {round}");
                serials.push(serial);
                if Arc::as_ptr(&control.active_topology()) as usize == followed {
                    break;
                }
            }
        }
        // Other bands for the same layout leave the headphones' as it is.
        let (serial, builds) = (r.speaker_stage.layout_serial(), r.speaker_stage_builds());
        control.live.write().options.crossover_type = crate::live_params::CrossoverType::Fir;
        settle(&mut r, &pcm);
        assert_ne!(r.speaker_stage_builds(), builds);
        assert_eq!(r.speaker_stage.layout_serial(), serial);
    }
}

/// The 7.1.4 layout with every spatializable speaker declared from 80 Hz
/// up: the speaker room has a coverage gap below 80 Hz.
fn layout_from_80_hz() -> SpeakerLayout {
    let mut layout = SpeakerLayout::preset("7.1.4").unwrap();
    for s in layout.speakers.iter_mut().filter(|s| s.spatialize) {
        s.freq_low = Some(80.0);
    }
    layout
}

/// The virtual room's bands lift the speakers' bass limits, so they are
/// headphone-only like a BRIR set's: on a switch to the speakers, until the
/// speaker layout's own bands are installed, the speaker path is silent
/// rather than sending bass below a speaker's `freq_low` to it. Then the
/// speakers get their crossover back.
#[test]
fn the_speaker_path_is_silent_while_the_virtual_rooms_bands_are_installed() {
    let mut r = SpatialRenderer::new(test_support::spec(layout_from_80_hz())).unwrap();
    {
        let mut live = r.control.live.write();
        live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
        live.binaural.mode = crate::live_params::BinauralMode::Cascaded;
    }
    r.prepare_speaker_stage().unwrap();
    assert!(r.speaker_stage.virtual_room_bands_installed());
    assert_eq!(
        r.speaker_stage.render_bands.len(),
        2,
        "the speakers' edges in the virtual room"
    );
    assert!(
        r.speaker_stage
            .render_bands
            .iter()
            .all(|b| !b.speaker_indices.is_empty()),
        "no coverage gap in the virtual room"
    );

    r.control.live.write().binaural.output_mode = crate::live_params::OutputMode::SpeakerArray;
    let pcm = vec![0.5f32; 40];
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
    let out = r.render_frame(&pcm, 1, &event, Vec::new(), false).unwrap();
    assert!(!out.samples.is_empty());
    assert!(
        r.speaker_stage.virtual_room_bands_installed(),
        "the speaker bands are built on the worker, not on the render thread"
    );
    assert!(
        out.samples.iter().all(|&s| s == 0.0),
        "no virtual-room band reaches a physical speaker"
    );

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let first = loop {
        assert!(
            std::time::Instant::now() < deadline,
            "the speaker bands never landed"
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
        let out = r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
        if !r.speaker_stage.virtual_room_bands_installed() {
            break out.samples;
        }
        assert!(out.samples.iter().all(|&s| s == 0.0));
    };
    assert_eq!(
        r.speaker_stage.render_bands.len(),
        2,
        "the speakers keep their crossover, gap included"
    );
    // The object's gain slewed in behind the silence: the speakers fade in
    // from it rather than start at that level.
    let speakers = r.speaker_stage.num_speakers;
    let frame_energy = |frame: &[f32]| frame.iter().map(|s| s * s).sum::<f32>();
    let opening = frame_energy(&first[..speakers]);
    let closing = frame_energy(&first[first.len() - speakers..]);
    assert!(closing > 0.0, "the speakers play once their bands are back");
    assert!(
        opening <= closing * 1e-3,
        "the speakers start at full level: {opening} vs {closing} at the block's end"
    );
}

/// Speakers → headphones on a layout with bass limits, with blocks shorter
/// than the output-mode fade: the virtual room's bands wait for the fade to
/// hand over to the headphones. Installed mid-fade they would hold the
/// speaker path silent and cut its fade-out short (a click on every
/// speaker); the speakers must ramp down on their own bands instead. Live
/// (the worker answers within the fade) and offline (synchronous builds).
#[test]
fn the_virtual_rooms_bands_wait_for_the_speakers_fade_out() {
    for synchronous in [false, true] {
        let mut r = SpatialRenderer::new(test_support::spec(layout_from_80_hz())).unwrap();
        r.set_synchronous_stage_builds(synchronous);
        let speakers = r.speaker_stage.num_speakers;
        let event = vec![SpatialChannelEvent {
            channel_idx: 0,
            is_bed: false,
            gain_db: Some(0.0),
            ramp_length: Some(0),
            size: Some([0.0, 0.0, 0.0]),
            position: Some([1.0, 0.0, 0.0]),
            sample_pos: Some(0),
            object_id: None,
        }];
        // 300 Hz: above the speakers' 80 Hz, so they play it.
        let mut phase = 0usize;
        let mut block = || -> Vec<f32> {
            (0..40)
                .map(|_| {
                    phase += 1;
                    (2.0 * std::f32::consts::PI * 300.0 * phase as f32 / 48_000.0).sin() * 0.5
                })
                .collect()
        };
        for i in 0..30 {
            let ev: &[SpatialChannelEvent] = if i == 0 { &event } else { &[] };
            r.render_frame(&block(), 1, ev, Vec::new(), false).unwrap();
        }
        let answered = r.speaker_stage.worker_answered();
        {
            let mut live = r.control.live.write();
            live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
            live.binaural.mode = crate::live_params::BinauralMode::Cascaded;
        }
        let mut fade_frames = 0;
        loop {
            let out = r.render_frame(&block(), 1, &[], Vec::new(), false).unwrap();
            if out.samples.len() != 40 * speakers {
                break;
            }
            fade_frames += 1;
            assert!(
                out.samples.iter().any(|&s| s != 0.0),
                "speaker fade-out frame {fade_frames} cut to silence (synchronous: {synchronous})"
            );
            assert!(!r.speaker_stage.virtual_room_bands_installed());
            if !synchronous && fade_frames == 1 {
                // The virtual room's set is ready before the fade is over.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while r.speaker_stage.worker_answered() <= answered {
                    assert!(std::time::Instant::now() < deadline, "no answer");
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            assert!(fade_frames < 100, "the fade never ended");
        }
        assert!(fade_frames >= 2, "blocks shorter than the fade");
        assert!(
            r.speaker_stage.virtual_room_bands_installed(),
            "the headphones take the virtual room's bands as they take over \
             (synchronous: {synchronous})"
        );
    }
}

/// Headphones → speakers on a layout with bass limits, FIR crossover, blocks
/// shorter than the output-mode fade: the speakers' bands wait for the
/// headphones' fade-out too, which would otherwise end on bands with the
/// speakers' coverage gap. The speakers then start on their own bands, with
/// nothing to hold silent, and on the bank the headphones ran: they play
/// from their first frame. Live and offline.
#[test]
fn the_speakers_bands_wait_for_the_headphones_fade_out() {
    for synchronous in [false, true] {
        let mut r = SpatialRenderer::new(test_support::spec(layout_from_80_hz())).unwrap();
        r.set_synchronous_stage_builds(synchronous);
        let speakers = r.speaker_stage.num_speakers;
        {
            let mut live = r.control.live.write();
            live.options.crossover_type = crate::live_params::CrossoverType::Fir;
            live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
            live.binaural.mode = crate::live_params::BinauralMode::Cascaded;
        }
        r.prepare_speaker_stage().unwrap();
        assert!(r.speaker_stage.virtual_room_bands_installed());
        let event = vec![SpatialChannelEvent {
            channel_idx: 0,
            is_bed: false,
            gain_db: Some(0.0),
            ramp_length: Some(0),
            size: Some([0.0, 0.0, 0.0]),
            position: Some([-1.0, 1.0, 0.0]),
            sample_pos: Some(0),
            object_id: None,
        }];
        let mut phase = 0usize;
        let mut block = || -> Vec<f32> {
            (0..40)
                .map(|_| {
                    phase += 1;
                    let t = phase as f32 / 48_000.0;
                    let tau = 2.0 * std::f32::consts::PI;
                    0.25 * ((tau * 50.0 * t).sin() + (tau * 300.0 * t).sin())
                })
                .collect()
        };
        // Past the virtual room's FIR latency (4868 samples).
        for i in 0..150 {
            let ev: &[SpatialChannelEvent] = if i == 0 { &event } else { &[] };
            r.render_frame(&block(), 1, ev, Vec::new(), false).unwrap();
        }
        let answered = r.speaker_stage.worker_answered();
        r.control.live.write().binaural.output_mode = crate::live_params::OutputMode::SpeakerArray;
        let mut fade_frames = 0;
        let first_speaker_frame = loop {
            let out = r.render_frame(&block(), 1, &[], Vec::new(), false).unwrap();
            if out.samples.len() != 40 * 2 {
                break out.samples;
            }
            fade_frames += 1;
            assert!(
                r.speaker_stage.virtual_room_bands_installed(),
                "the speaker bands landed in headphone fade-out frame {fade_frames} \
                 (synchronous: {synchronous})"
            );
            assert!(out.samples.iter().any(|&s| s != 0.0));
            if !synchronous && fade_frames == 1 {
                // The speakers' set is ready before the fade is over.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while r.speaker_stage.worker_answered() <= answered {
                    assert!(std::time::Instant::now() < deadline, "no answer");
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            assert!(fade_frames < 100, "the fade never ended");
        };
        assert!(fade_frames >= 2, "blocks shorter than the fade");
        assert_eq!(first_speaker_frame.len(), 40 * speakers);
        assert!(
            !r.speaker_stage.virtual_room_bands_installed(),
            "the speakers start on their own bands (synchronous: {synchronous})"
        );
        assert_eq!(r.speaker_stage.render_bands.len(), 2);
        // On the bank the headphones ran: its filter memory is full, so the
        // speakers fade in on the programme from their first frame.
        assert!(
            first_speaker_frame.iter().any(|&s| s != 0.0),
            "the speakers' first frame is silent (synchronous: {synchronous})"
        );
    }
}

/// The virtual room keeps the speakers' band edges, so its bands come with
/// the same crossover: across a speaker → headphone → speaker round trip the
/// installed bank and every channel's filter memory stay the same ones. A
/// fresh FIR bank would output nothing reliable for its latency (about
/// 100 ms here), then the programme at once.
#[test]
fn the_crossover_keeps_its_filter_memory_across_a_switch() {
    let mut r = SpatialRenderer::new(test_support::spec(layout_from_80_hz())).unwrap();
    r.control.live.write().options.crossover_type = crate::live_params::CrossoverType::Fir;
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
    let pcm = vec![0.5f32; 40];
    r.prepare_speaker_stage().unwrap();
    r.render_frame(&pcm, 1, &event, Vec::new(), false).unwrap();
    // The object's filter memory, by address: a fresh bank comes with fresh
    // memory (the bank itself sits inline in the stage, so its own address
    // says nothing).
    let memory = |r: &SpatialRenderer| -> *const () {
        match r.speaker_stage.crossover_filter_states[0].as_ref().unwrap() {
            crate::crossover::CrossoverStates::Fir(state) => &**state as *const _ as *const (),
            crate::crossover::CrossoverStates::Lr4(state) => state.as_ptr() as *const (),
        }
    };
    let before = memory(&r);

    let topology = r.control.active_topology();
    let settle = |r: &mut SpatialRenderer, virtual_room: bool| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while r.speaker_stage.virtual_room_bands_installed() != virtual_room {
            assert!(
                std::time::Instant::now() < deadline,
                "the bands never landed"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
            r.speaker_stage
                .refresh_for_topology(&r.control, &topology)
                .unwrap();
        }
    };
    {
        let mut live = r.control.live.write();
        live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
        live.binaural.mode = crate::live_params::BinauralMode::Cascaded;
    }
    // The stage alone: as if the output-mode fade had handed over already.
    r.speaker_stage.hold_band_switch = false;
    settle(&mut r, true);
    assert_eq!(
        memory(&r),
        before,
        "the virtual room's bands brought a fresh bank"
    );
    r.control.live.write().binaural.output_mode = crate::live_params::OutputMode::SpeakerArray;
    settle(&mut r, false);
    assert_eq!(memory(&r), before, "the speaker bands brought a fresh bank");
}

/// A layout without bass limits renders the virtual room on the speaker
/// bands, crossover included: a speaker↔headphone switch rebuilds nothing.
#[test]
fn a_layout_without_bass_limits_keeps_its_bands_across_a_switch() {
    // A spatialized subwoofer up to 120 Hz under full-range mains: two
    // bands, and no `freq_low` anywhere.
    let mut layout = SpeakerLayout::preset("7.1.4").unwrap();
    let lfe = layout.speakers.iter_mut().find(|s| !s.spatialize).unwrap();
    lfe.spatialize = true;
    lfe.freq_high = Some(120.0);
    let mut r = SpatialRenderer::new(test_support::spec(layout)).unwrap();
    r.set_synchronous_stage_builds(true);
    r.prepare_speaker_stage().unwrap();
    let builds = r.speaker_stage_builds;
    {
        let mut live = r.control.live.write();
        live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
        live.binaural.mode = crate::live_params::BinauralMode::Cascaded;
    }
    r.render_frame(&[0.0; 40], 1, &[], Vec::new(), false)
        .unwrap();
    assert!(!r.speaker_stage.virtual_room_bands_installed());
    assert_eq!(r.speaker_stage.render_bands.len(), 2);
    assert_eq!(
        r.speaker_stage_builds, builds,
        "the switch rebuilt the bands"
    );
}
