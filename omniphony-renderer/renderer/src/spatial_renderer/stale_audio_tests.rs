//! What a convolution stage must not play on: a room whose replacement could
//! not be loaded, and the stream before a reset. Nor the speaker stage, the
//! sound from before a reset or from before the headphones.

use super::*;
use crate::binaural::HrirSource;
use crate::binaural::brir_stage::test_support::synth_set;
use crate::live_params::{CrossoverType, OutputMode};
use crate::output_correction::{FilterSamples, FilterSource, OutputFilters};

const BLOCK: usize = 40;
const ROOM: &str = "synthetic-7.1.sofa";
const UNREADABLE: &str = "/nonexistent.sofa";

/// Deterministic noise in ±0.5.
fn noise(len: usize, seed: u32) -> Vec<f32> {
    let mut lcg = seed;
    (0..len)
        .map(|_| {
            lcg = lcg.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (lcg >> 8) as f32 / (1u32 << 24) as f32 - 0.5
        })
        .collect()
}

/// One object on the right, in blocks of [`BLOCK`] samples.
fn render(r: &mut SpatialRenderer, pcm: &[f32], placed: &mut bool) -> Vec<f32> {
    let event = [SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(0),
        size: Some([0.0, 0.0, 0.0]),
        position: Some([1.0, 0.0, 0.0]),
        sample_pos: Some(0),
        object_id: None,
    }];
    let mut out = Vec::new();
    for block in pcm.as_chunks::<BLOCK>().0 {
        let events: &[SpatialChannelEvent] = if *placed { &[] } else { &event };
        *placed = true;
        let frame = r.render_frame(block, 1, events, Vec::new(), false).unwrap();
        out.extend_from_slice(&frame.samples);
    }
    out
}

fn offline_renderer() -> SpatialRenderer {
    let layout = crate::speaker_layout::SpeakerLayout::preset("7.1.4").unwrap();
    let mut r = SpatialRenderer::new(crate::test_support::spec(layout)).unwrap();
    r.set_synchronous_stage_builds(true);
    r
}

fn select(r: &SpatialRenderer, source: HrirSource) {
    let mut live = r.control.live.write();
    live.binaural.output_mode = OutputMode::Binaural;
    live.binaural.hrir_source = source;
}

/// Select [`ROOM`] with its set resident, as if it had just been loaded.
fn enter_room(r: &mut SpatialRenderer) {
    select(r, HrirSource::Brir(ROOM.into()));
    let opts = cascade::brir_load_options(&r.control.live.read().binaural);
    let set = synth_set(&[0.0, 30.0, -30.0, 90.0, -90.0, 135.0, -135.0], &[0.0], 400);
    r.brir.install_set_as(ROOM, opts, set, 12);
}

/// A room that cannot be loaded does not leave the one before it playing:
/// the status says no room is loaded, and what is heard is what a renderer
/// that never had one plays.
#[test]
fn a_room_that_cannot_be_loaded_ends_the_one_before_it() {
    let (before, after) = (noise(60 * BLOCK, 1), noise(200 * BLOCK, 2));

    let mut r = offline_renderer();
    enter_room(&mut r);
    let mut placed = false;
    let in_room = render(&mut r, &before, &mut placed);
    assert!(in_room.iter().any(|&v| v != 0.0), "the room sounds");
    assert!(r.control.binaural_brir_status().loaded.is_some());
    select(&r, HrirSource::Brir(UNREADABLE.into()));
    let got = render(&mut r, &after, &mut placed);

    let mut roomless = offline_renderer();
    select(&roomless, HrirSource::Brir(UNREADABLE.into()));
    let mut placed = false;
    render(&mut roomless, &before, &mut placed);
    let want = render(&mut roomless, &after, &mut placed);

    let status = r.control.binaural_brir_status();
    assert_eq!(status.path, UNREADABLE);
    assert!(status.loaded.is_none() && status.error.is_some());
    // Past what either renderer still held of `before`.
    let settled = got.len() / 2;
    let difference = got[settled..]
        .iter()
        .zip(&want[settled..])
        .fold(0.0f32, |m, (a, b)| m.max((a - b).abs()));
    assert!(
        want[settled..].iter().any(|&v| v.abs() > 0.01) && difference < 1e-5,
        "{difference} away from the render without a room"
    );
    assert!(!r.brir.is_ready());
    assert_eq!(
        r.output_latency_samples(),
        roomless.output_latency_samples()
    );
}

/// The HRTF stage that takes over from the lost room starts from silence: it
/// last ran before the room, and what it held then is not played now.
#[test]
fn the_stage_that_takes_over_from_a_lost_room_starts_from_silence() {
    let mut r = offline_renderer();
    select(&r, HrirSource::SafKemar);
    {
        let mut live = r.control.live.write();
        live.binaural.mode = crate::live_params::BinauralMode::Cascaded;
        live.binaural.reverb.enabled = true;
        live.binaural.reverb.level = 0.5;
        live.binaural.reverb.rt60_s = 1.0;
    }
    let mut placed = false;
    render(&mut r, &noise(60 * BLOCK, 3), &mut placed);
    enter_room(&mut r);
    render(&mut r, &noise(60 * BLOCK, 4), &mut placed);
    select(&r, HrirSource::Brir(UNREADABLE.into()));
    let out = render(&mut r, &vec![0.0; 300 * BLOCK], &mut placed);
    let loudest = out.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    assert_eq!(loudest, 0.0, "silence in, the old sound out");
}

/// And it fades in from where its sound starts, rather than at full level.
#[test]
fn the_stage_that_takes_over_from_a_lost_room_fades_in() {
    let mut r = offline_renderer();
    enter_room(&mut r);
    let mut placed = false;
    let steady = |blocks: usize| vec![0.5f32; blocks * BLOCK];
    render(&mut r, &steady(60), &mut placed);
    select(&r, HrirSource::Brir(UNREADABLE.into()));
    let out = render(&mut r, &steady(200), &mut placed);
    assert!(!r.brir.is_ready());
    // Per sample, both ears.
    let level: Vec<f32> = out
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[l, r]| l.abs().max(r.abs()))
        .collect();
    let settled = level[level.len() - 1];
    assert!(settled > 0.05, "silent at {settled}");
    // The first tenth of the 5 ms ramp, from where the sound starts.
    let sound = r.output_latency_samples();
    let start = level[..sound + 24].iter().fold(0.0f32, |m, v| m.max(*v));
    assert!(start < 0.15 * settled, "starts at {start} of {settled}");
    let end = level[sound + 480..].iter().fold(f32::MAX, |m, v| m.min(*v));
    assert!(end > 0.9 * settled, "{end} of {settled} after the ramp");
}

/// A room still loaded behind an HRTF source is given up without a cut: the
/// HRTF stage was playing already, and what it holds is the sound going on.
#[test]
fn giving_up_a_room_that_was_not_playing_does_not_cut_the_sound() {
    let play = |loaded_behind: bool| {
        let mut r = offline_renderer();
        if loaded_behind {
            enter_room(&mut r);
        }
        select(&r, HrirSource::SafKemar);
        {
            let mut live = r.control.live.write();
            live.binaural.mode = crate::live_params::BinauralMode::Cascaded;
            live.binaural.reverb.enabled = true;
            live.binaural.reverb.level = 0.5;
            live.binaural.reverb.rt60_s = 1.0;
        }
        let mut placed = false;
        render(&mut r, &noise(60 * BLOCK, 7), &mut placed);
        assert_eq!(r.brir.is_ready(), loaded_behind);
        select(&r, HrirSource::Brir(UNREADABLE.into()));
        let out = render(&mut r, &vec![0.0; 100 * BLOCK], &mut placed);
        assert!(!r.brir.is_ready());
        out
    };
    let out = play(true);
    assert!(out.iter().any(|&v| v != 0.0), "the reverb rings on");
    assert_eq!(out, play(false));
}

/// The speakers through a correction filter of `taps` on every output.
fn corrected_renderer(taps: usize) -> SpatialRenderer {
    let r = offline_renderer();
    let filter: Vec<f32> = noise(taps, 5)
        .iter()
        .enumerate()
        .map(|(i, v)| v * (-(i as f32) / (taps as f32 / 3.0)).exp())
        .collect();
    let samples = Arc::new(FilterSamples::new(48_000, filter, 48_000).unwrap());
    r.control.live.write().output_filters =
        OutputFilters::new(vec![Some(FilterSource::Samples(samples)); 12]);
    r
}

/// A new segment of a stream that goes on does not cut the sound the
/// correction filters still hold: they play it out as if nothing had changed.
#[test]
fn a_new_segment_lets_the_output_correction_play_out() {
    let play_out = |segment: bool| {
        let mut r = corrected_renderer(12_000);
        let mut placed = false;
        render(&mut r, &noise(500 * BLOCK, 6), &mut placed);
        if segment {
            r.begin_segment();
        }
        render(&mut r, &vec![0.0; 800 * BLOCK], &mut placed)
    };
    let out = play_out(true);
    assert!(out[..12 * 6_000].iter().any(|&v| v != 0.0));
    assert_eq!(out, play_out(false));
}

/// After a reset, silence in is silence out on the corrected speakers too:
/// nothing of the previous stream comes out of the correction filters,
/// whether from the head block or from the longest tail segment.
#[test]
fn a_reset_leaves_nothing_in_the_output_correction() {
    for taps in [64, 12_000] {
        let mut r = corrected_renderer(taps);
        let mut placed = false;
        let sound = render(&mut r, &noise(500 * BLOCK, 6), &mut placed);
        assert!(sound.iter().any(|&v| v != 0.0), "the stream sounds");
        let latency = r.output_latency_samples();
        r.reset_runtime_state();
        let out = render(&mut r, &vec![0.0; 800 * BLOCK], &mut placed);
        let loudest = out.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert_eq!(loudest, 0.0, "{taps} taps: the previous stream rings on");
        assert_eq!(r.output_latency_samples(), latency);
    }
}

/// Speakers from 80 Hz up through `crossover`, or full range without one,
/// each `delay_ms` late. Channel 0 goes straight to the left speaker,
/// channel 1 is an object.
fn speaker_renderer(crossover: Option<CrossoverType>, delay_ms: f32) -> SpatialRenderer {
    let mut layout = crate::speaker_layout::SpeakerLayout::preset("7.1.4").unwrap();
    if crossover.is_some() {
        for speaker in layout.speakers.iter_mut().filter(|s| s.spatialize) {
            speaker.freq_low = Some(80.0);
        }
    }
    let mut r = SpatialRenderer::new(crate::test_support::spec(layout)).unwrap();
    r.set_synchronous_stage_builds(true);
    r.configure_channel_routing(&[ChannelRoute::Direct(bridge_api::RChannelLabel::L)]);
    {
        let mut live = r.control.live.write();
        live.options.crossover_type = crossover.unwrap_or(CrossoverType::Lr4);
        for speaker in 0..12 {
            live.speakers.entry(speaker).or_default().delay_ms = delay_ms;
        }
    }
    r.control
        .speaker_params_generation
        .fetch_add(1, std::sync::atomic::Ordering::Release);
    r.prepare_speaker_stage().unwrap();
    r
}

/// Which of the two channels of a [`speaker_renderer`] plays.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Plays {
    Bed,
    Object,
}

/// `pcm` on one channel of a [`speaker_renderer`], silence on the other.
/// Both are placed on the first block when `place` says so. Returns the
/// samples of the blocks rendered `width` channels wide.
fn play(r: &mut SpatialRenderer, pcm: &[f32], who: Plays, place: bool, width: usize) -> Vec<f32> {
    let event = |channel_idx: usize| SpatialChannelEvent {
        channel_idx,
        is_bed: channel_idx == 0,
        gain_db: Some(0.0),
        ramp_length: Some(0),
        size: (channel_idx == 1).then_some([0.0; 3]),
        position: (channel_idx == 1).then_some([1.0, 0.0, 0.0]),
        sample_pos: Some(0),
        object_id: None,
    };
    let placing = [event(0), event(1)];
    let mut out = Vec::new();
    for (i, block) in pcm.as_chunks::<BLOCK>().0.iter().enumerate() {
        let events = if place && i == 0 { &placing[..] } else { &[] };
        let frames: Vec<f32> = block
            .iter()
            .flat_map(|&v| match who {
                Plays::Bed => [v, 0.0],
                Plays::Object => [0.0, v],
            })
            .collect();
        let frame = r
            .render_frame(&frames, 2, events, Vec::new(), false)
            .unwrap();
        if frame.n_channels == width {
            out.extend_from_slice(&frame.samples);
        }
    }
    out
}

fn loudest(out: &[f32]) -> f32 {
    out.iter().fold(0.0f32, |m, v| m.max(v.abs()))
}

/// What the speaker stage can hold: the crossover, the speaker delay and the
/// channel it holds the sound of. An LR4 crossover delays no bed. A linear-phase
/// one delays it by the wait of the fade-in on the speakers, which would hide
/// what it holds: the speaker delay brings that out later.
const HELD: [(Option<CrossoverType>, f32, Plays); 5] = [
    (None, 10.0, Plays::Bed),
    (None, 10.0, Plays::Object),
    (Some(CrossoverType::Fir), 10.0, Plays::Bed),
    (Some(CrossoverType::Fir), 0.0, Plays::Object),
    (Some(CrossoverType::Lr4), 0.0, Plays::Object),
];

/// After a seek, silence in is silence out on the speakers: nothing of the
/// previous stream comes out of the speaker delays, the crossover, or the
/// delay that keeps a bed in step with it. All of it was still due: a new
/// segment of a stream that goes on plays it.
#[test]
fn a_reset_leaves_nothing_in_the_speaker_stage() {
    for (crossover, delay_ms, who) in HELD {
        let after = |seek: bool| {
            let mut r = speaker_renderer(crossover, delay_ms);
            let before = play(&mut r, &noise(500 * BLOCK, 8), who, true, 12);
            assert!(loudest(&before) > 0.1, "the stream sounds");
            if seek {
                r.reset_runtime_state();
            } else {
                r.begin_segment();
            }
            loudest(&play(&mut r, &[0.0; 300 * BLOCK], who, true, 12))
        };
        let case = format!("{crossover:?}, {delay_ms} ms, {who:?}");
        assert!(after(false) > 1e-4, "{case}: nothing was due");
        assert_eq!(after(true), 0.0, "{case}: the previous stream plays on");
    }
}

/// A new segment of a stream that goes on cuts nothing of what the speaker
/// stage holds: it comes out to the bit as without the new segment.
#[test]
fn a_new_segment_lets_the_speaker_stage_play_out() {
    for (crossover, delay_ms, who) in HELD {
        let play_out = |segment: bool| {
            let mut r = speaker_renderer(crossover, delay_ms);
            play(&mut r, &noise(500 * BLOCK, 9), who, true, 12);
            if segment {
                r.begin_segment();
            }
            play(&mut r, &[0.0; 300 * BLOCK], who, true, 12)
        };
        let case = format!("{crossover:?}, {delay_ms} ms, {who:?}");
        let out = play_out(true);
        assert!(loudest(&out) > 1e-4, "{case}: nothing was due");
        assert!(out == play_out(false), "{case}: the segment changed it");
    }
}

fn set_output(r: &SpatialRenderer, mode: OutputMode) {
    r.control.live.write().binaural.output_mode = mode;
}

/// Back on the speakers after direct headphones, which do without the
/// speaker stage: nothing of what the speakers last played comes out.
#[test]
fn speakers_taken_up_after_direct_headphones_replay_nothing() {
    for (crossover, delay_ms, who) in HELD {
        let mut r = speaker_renderer(crossover, delay_ms);
        // Loud to the end of the fade-out, which the stage still renders.
        play(&mut r, &noise(500 * BLOCK, 10), who, true, 12);
        set_output(&r, OutputMode::Binaural);
        let heard = play(&mut r, &noise(20 * BLOCK, 11), who, false, 2);
        assert!(!heard.is_empty(), "the headphones took over");
        play(&mut r, &[0.0; 300 * BLOCK], who, false, 2);
        set_output(&r, OutputMode::SpeakerArray);
        let out = play(&mut r, &[0.0; 300 * BLOCK], who, false, 12);
        assert!(!out.is_empty(), "the speakers took over");
        assert_eq!(
            loudest(&out),
            0.0,
            "{crossover:?}, {delay_ms} ms, {who:?}: the old sound came back"
        );
    }
}

/// And they fade in from where their sound starts, past the latency of the
/// linear-phase crossover: a ramp that ran meanwhile would let it in at full
/// level. A crossover replaced during that wait starts it again.
#[test]
fn speakers_taken_up_after_direct_headphones_fade_in_where_their_sound_starts() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum During {
        Nothing,
        /// Another crossover lands, its filters empty.
        NewBank,
        /// The speakers' bands land after the headphones', on the same filters.
        SpeakerBands,
    }
    // 1 kHz, all of it above the speakers' 80 Hz.
    let tone = |blocks: usize| -> Vec<f32> {
        (0..blocks * BLOCK)
            .map(|i| 0.5 * (std::f32::consts::TAU * i as f32 / 48.0).cos())
            .collect()
    };
    for during in [During::Nothing, During::NewBank, During::SpeakerBands] {
        let mut r = speaker_renderer(Some(CrossoverType::Fir), 0.0);
        play(&mut r, &tone(50), Plays::Object, true, 12);
        set_output(&r, OutputMode::Binaural);
        play(&mut r, &tone(100), Plays::Object, false, 2);
        set_output(&r, OutputMode::SpeakerArray);
        let mut out = Vec::new();
        while out.is_empty() {
            out = play(&mut r, &tone(1), Plays::Object, false, 12);
        }
        let mut waited = play(&mut r, &tone(20), Plays::Object, false, 12);
        assert!(r.output_latency_samples() > 21 * BLOCK, "still waiting");
        match during {
            During::Nothing => {}
            During::NewBank => {
                assert_eq!(loudest(&out).max(loudest(&waited)), 0.0);
                out.clear();
                waited.clear();
                let serial = r.speaker_stage.bank_serial();
                r.control
                    .live
                    .write()
                    .options
                    .crossover_fir_transition_ratio *= 1.5;
                out = play(&mut r, &tone(1), Plays::Object, false, 12);
                assert_ne!(r.speaker_stage.bank_serial(), serial);
            }
            // As the frames before left it, were those the headphones' bands.
            During::SpeakerBands => r.speaker_path_held = true,
        }
        out.extend(waited);
        out.extend(play(&mut r, &tone(400), Plays::Object, false, 12));
        let level: Vec<f32> = out.as_chunks::<12>().0.iter().map(|f| loudest(f)).collect();
        let settled = loudest(&level[level.len() - 48..]);
        assert!(settled > 0.1, "{during:?}: silent at {settled}");
        // The first tenth of the 5 ms ramp, from where the sound starts.
        let sound = r.output_latency_samples();
        let start = loudest(&level[..sound + 24]);
        assert!(
            start < 0.15 * settled,
            "{during:?}: starts at {start} of {settled}"
        );
        let end = loudest(&level[sound + 240..sound + 288]);
        assert!(
            end > 0.9 * settled,
            "{during:?}: {end} of {settled} after the ramp"
        );
    }
}
