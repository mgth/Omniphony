//! What a convolution stage must not play on: a room whose replacement could
//! not be loaded, and the stream before a reset.

use super::*;
use crate::binaural::HrirSource;
use crate::binaural::brir_stage::test_support::synth_set;
use crate::live_params::OutputMode;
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
