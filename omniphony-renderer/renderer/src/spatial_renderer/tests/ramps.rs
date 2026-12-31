//! Movement in time: the ramp modes, and the events dated on their own sample.

use super::*;

/// Guard rail: the four ramp modes must stay wired and each keep its own
/// behaviour. `Off` snaps to the target, `Frame` interpolates the gains per
/// sample from the previous block's end to the ramp's position at this
/// block's end, `Sample` interpolates the position per sample, and `Interp`
/// interpolates the gains per sample from the previous block's end. We render
/// TWO blocks per mode with a position change in between (the first block
/// seeds `Interp`'s start gains, so its ramp only shows on the second) and
/// compare the second block: every output must be finite, non-silent, and
/// the modes must not collapse onto one another for a moving object.
#[test]
fn all_four_ramp_modes_render_distinctly() {
    fn build() -> SpatialRenderer {
        let layout = SpeakerLayout::preset("7.1.4").unwrap();
        SpatialRenderer::new(RendererSpec {
            vbap_position_interpolation: true, // position interpolation → trilinear lookup + per-sample motion
            ..test_support::spec(layout)
        })
        .unwrap()
    }

    let pcm = vec![0.5f32; 40];
    let event_at = |position: [f64; 3]| {
        vec![SpatialChannelEvent {
            channel_idx: 0,
            is_bed: false,
            gain_db: Some(0.0),
            ramp_length: Some(40),
            size: Some([0.0, 0.0, 0.0]),
            position: Some(position),
            sample_pos: Some(0),
            object_id: None,
        }]
    };
    let block_a = event_at([-0.7, 0.5, 0.2]);
    let block_b = event_at([0.8, -0.6, 0.5]);

    let render = |mode: RampMode| -> Vec<f32> {
        let mut r = build();
        r.control.live.write().options.ramp_mode = mode;
        // First block establishes a position (and seeds Interp's start gains).
        r.render_frame(&pcm, 1, &block_a, Vec::new(), false)
            .unwrap();
        // Second block moves the object — this is what we compare.
        r.render_frame(&pcm, 1, &block_b, Vec::new(), false)
            .unwrap()
            .samples
    };

    let off = render(RampMode::Off);
    let frame = render(RampMode::Frame);
    let sample = render(RampMode::Sample);
    let interp = render(RampMode::Interp);

    let expected_len = 40 * 12;
    for (name, out) in [
        ("off", &off),
        ("frame", &frame),
        ("sample", &sample),
        ("interp", &interp),
    ] {
        assert_eq!(out.len(), expected_len, "{name}: wrong output length");
        assert!(
            out.iter().all(|x| x.is_finite()),
            "{name}: non-finite output"
        );
        let energy: f32 = out.iter().map(|x| x * x).sum();
        assert!(energy > 0.0, "{name}: produced silence");
    }

    let max_diff = |a: &[f32], b: &[f32]| {
        a.iter()
            .zip(b)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0f32, f32::max)
    };

    assert!(max_diff(&off, &frame) > 1e-3, "Off vs Frame collapsed");
    assert!(max_diff(&off, &sample) > 1e-3, "Off vs Sample collapsed");
    assert!(max_diff(&off, &interp) > 1e-3, "Off vs Interp collapsed");
    assert!(
        max_diff(&frame, &sample) > 1e-3,
        "Frame vs Sample collapsed"
    );
    // Sample (position-space) and Interp (gain-space) interpolate the same
    // endpoints differently, so they diverge mid-block too.
    assert!(
        max_diff(&sample, &interp) > 1e-3,
        "Sample vs Interp collapsed"
    );
}

/// `Frame` evaluates a moving object's gains once per block, where the
/// stream's ramp is on the block's last sample, and interpolates them across
/// the block from the gains the previous block ended on. Its gains used to be
/// held over the block at the block-start position: they stepped at every
/// block boundary, a click per block on any moving object (heard through BRIR
/// rooms on the Kodi port). Now a boundary moves the gains by no more than a
/// sample inside the block does, and each block ends on the ramp's own
/// position — the gains `Sample` has there — not on the target.
#[test]
fn frame_ramp_follows_the_ramp_without_steps_at_block_boundaries() {
    const BLOCK: usize = 64;
    const SPEAKERS: usize = 12;
    const SETTLE_BLOCKS: usize = 20; // past the gain slew's fade-in
    const MOVING_BLOCKS: usize = 8;
    let event = |position: [f64; 3], ramp_length: u32| {
        vec![SpatialChannelEvent {
            channel_idx: 0,
            is_bed: false,
            gain_db: Some(0.0),
            ramp_length: Some(ramp_length),
            size: Some([0.0, 0.0, 0.0]),
            position: Some(position),
            sample_pos: Some(0),
            object_id: None,
        }]
    };
    // A constant input of one: each output sample is the gain it was mixed with.
    let pcm = vec![1.0f32; BLOCK];
    let render = |mode: RampMode| -> Vec<f32> {
        let mut r = SpatialRenderer::new(RendererSpec {
            vbap_position_interpolation: true,
            ..test_support::spec(SpeakerLayout::preset("7.1.4").unwrap())
        })
        .unwrap();
        r.control.live.write().options.ramp_mode = mode;
        let mut out = Vec::new();
        for block in 0..SETTLE_BLOCKS + MOVING_BLOCKS + 2 {
            let events = match block {
                0 => event([-0.8, 0.6, 0.0], 0),
                // The ramp spans six blocks and a half.
                SETTLE_BLOCKS => event([0.8, -0.6, 0.4], (13 * BLOCK / 2) as u32),
                _ => Vec::new(),
            };
            let frame = r.render_frame(&pcm, 1, &events, Vec::new(), false).unwrap();
            if block >= SETTLE_BLOCKS {
                out.extend_from_slice(&frame.samples);
            }
        }
        out
    };
    let frame = render(RampMode::Frame);
    let sample = render(RampMode::Sample);
    fn at(out: &[f32], sample_idx: usize) -> &[f32] {
        &out[sample_idx * SPEAKERS..][..SPEAKERS]
    }
    let step = |out: &[f32], sample_idx: usize| {
        at(out, sample_idx)
            .iter()
            .zip(at(out, sample_idx - 1))
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max)
    };

    // What a sample of the ramp moves the gains by, at most: `Sample`'s path.
    let moving = 1..MOVING_BLOCKS * BLOCK;
    let largest_sample_step = moving
        .clone()
        .map(|i| step(&sample, i))
        .fold(0.0f32, f32::max);
    let largest_boundary = moving
        .filter(|i| i % BLOCK == 0)
        .map(|i| step(&frame, i))
        .fold(0.0f32, f32::max);
    assert!(largest_sample_step > 1e-4, "the object did not move");
    assert!(
        largest_boundary <= 1.5 * largest_sample_step,
        "the gains step at a block boundary: {largest_boundary}, against at most \
         {largest_sample_step} per sample along the ramp"
    );

    let target = at(&frame, (MOVING_BLOCKS + 2) * BLOCK - 1);
    for block in 0..MOVING_BLOCKS {
        let last = (block + 1) * BLOCK - 1;
        for (spk, (f, s)) in at(&frame, last).iter().zip(at(&sample, last)).enumerate() {
            assert!(
                (f - s).abs() < 1e-5,
                "block {block}, speaker {spk}: Frame ends on {f}, the ramp is at {s}"
            );
        }
    }
    let first_end = at(&frame, BLOCK - 1);
    assert!(
        first_end
            .iter()
            .zip(target)
            .any(|(a, b)| (a - b).abs() > 1e-2),
        "Frame reached the target on the ramp's first block"
    );
}

// ── Events dated on their own sample (`schedule.rs`) ────────────────────────

/// One object event on channel 0, dated `offset` samples past the first sample
/// of the block it comes with.
fn dated_move(position: [f64; 3], ramp_length: u32, offset: u64) -> SpatialChannelEvent {
    SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(ramp_length),
        size: Some([0.0, 0.0, 0.0]),
        position: Some(position),
        sample_pos: Some(offset),
        object_id: None,
    }
}

/// A 7.1.4 renderer in `ramp_mode`, on headphones when `binaural`.
fn dated_events_renderer(ramp_mode: RampMode, binaural: bool) -> SpatialRenderer {
    let r =
        SpatialRenderer::new(test_support::spec(SpeakerLayout::preset("7.1.4").unwrap())).unwrap();
    {
        let mut live = r.control.live.write();
        live.options.ramp_mode = ramp_mode;
        if binaural {
            live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
        }
    }
    r
}

const DATED_A: [f64; 3] = [-0.8, 0.6, 0.0];
const DATED_B: [f64; 3] = [0.8, -0.6, 0.4];
const DATED_C: [f64; 3] = [0.1, 0.9, 0.7];

/// A block without a sample changes nothing of what is rendered after it: not
/// a move that starts on the next sample, whose object has gains of its own to
/// start from and not those of the one rendered before it, nor a move under
/// way.
#[test]
fn an_empty_block_changes_no_move() {
    const BLOCK: usize = 64;
    const MOVES_AT: usize = 20; // past the gain slew's fade-in
    let on = |channel_idx, event| SpatialChannelEvent {
        channel_idx,
        ..event
    };
    let render = |empty_before: Option<usize>| {
        let mut r = dated_events_renderer(RampMode::Sample, false);
        let mut out = Vec::new();
        for block in 0..MOVES_AT + 6 {
            if empty_before == Some(block) {
                r.render_frame(&[], 2, &[], Vec::new(), false).unwrap();
            }
            let events = match block {
                0 => vec![
                    on(0, dated_move(DATED_A, 0, 0)),
                    on(1, dated_move(DATED_C, 0, 0)),
                ],
                MOVES_AT => vec![on(1, dated_move(DATED_B, 200, 0))],
                _ => Vec::new(),
            };
            let pcm = [0.25; 2 * BLOCK];
            let frame = r.render_frame(&pcm, 2, &events, Vec::new(), false).unwrap();
            out.extend(frame.samples);
        }
        out
    };
    let straight = render(None);
    for before in [MOVES_AT, MOVES_AT + 1, MOVES_AT + 2] {
        let differ = render(Some(before))
            .iter()
            .zip(&straight)
            .position(|(a, b)| a != b);
        assert_eq!(differ, None, "an empty block before block {before}");
    }
}

/// An object event dated inside its block starts the object's ramp on its own
/// sample, not on the block's first: by the end of the block the ramp has run
/// the samples from there on. And a move that interrupts a ramp starts from
/// where that ramp had got to on the sample before. The same in the
/// per-sample ramp, the per-block one and the headphone path.
#[test]
fn a_mid_block_event_starts_its_ramp_on_its_own_sample() {
    const BLOCK: usize = 64;
    const OFFSET: usize = 23;
    const RAMP: u32 = 200;
    let pcm = vec![0.25f32; BLOCK];
    for (what, mode, binaural) in [
        ("sample", RampMode::Sample, false),
        ("frame", RampMode::Frame, false),
        ("headphones", RampMode::Sample, true),
    ] {
        let mut r = dated_events_renderer(mode, binaural);
        r.render_frame(&pcm, 1, &[dated_move(DATED_A, 0, 0)], Vec::new(), false)
            .unwrap();
        r.render_frame(
            &pcm,
            1,
            &[dated_move(DATED_B, RAMP, OFFSET as u64)],
            Vec::new(),
            false,
        )
        .unwrap();
        let ramp = &r.channel_states[0].ramp;
        assert_eq!(ramp.target_position, DATED_B, "{what}: no move");
        assert_eq!(ramp.start_position, DATED_A, "{what}");
        assert_eq!(
            ramp.remaining_ramp_units,
            Some(u64::from(RAMP) - (BLOCK - OFFSET) as u64),
            "{what}: the ramp must start on sample {OFFSET} of the block"
        );

        // The next block: a move on sample 40 cuts that ramp where it is on
        // sample 39, `BLOCK - OFFSET + 39` samples in.
        r.render_frame(&pcm, 1, &[dated_move(DATED_C, RAMP, 40)], Vec::new(), false)
            .unwrap();
        let ramp = &r.channel_states[0].ramp;
        let run = (BLOCK - OFFSET + 39) as f64 / f64::from(RAMP);
        assert_eq!(
            ramp.start_position,
            crate::ramp_strategy::interpolate_position(DATED_A, DATED_B, run),
            "{what}: the second move must start where the first had got to"
        );
        assert_eq!(ramp.target_position, DATED_C, "{what}");
        assert_eq!(
            ramp.remaining_ramp_units,
            Some(u64::from(RAMP) - (BLOCK - 40) as u64),
            "{what}"
        );
    }
}

/// What a dated event renders is what the same event renders when it arrives
/// with a block that starts on its sample: bit for bit, through a move inside
/// the block and a jump carried two blocks on. Per-sample lookups, and the
/// gain slew settled first, so cutting the timeline into other blocks changes
/// nothing else.
#[test]
fn an_event_dated_on_a_sample_renders_as_one_arriving_on_a_block_starting_there() {
    const SETTLE: usize = 24 * 64; // past the gain slew's fade-in
    const END: usize = SETTLE + 4 * 64;
    // Absolute sample → the input there, whatever the blocks.
    let input = |range: std::ops::Range<usize>| -> Vec<f32> {
        range
            .map(|i| {
                let x = (i as u32).wrapping_mul(2_654_435_761) ^ 0x9E37_79B9;
                ((x >> 8) & 0xffff) as f32 / 65535.0 * 0.5 - 0.25
            })
            .collect()
    };
    // The move on sample SETTLE + 17, the jump on SETTLE + 64 + 94.
    let moved = SETTLE + 17;
    let jumped = SETTLE + 64 + 94;
    let render = |cuts: &[usize], events: &dyn Fn(usize) -> Vec<SpatialChannelEvent>| {
        let mut r = dated_events_renderer(RampMode::Sample, false);
        r.control.live.write().options.sample_ramp_stride = 1;
        let mut out = Vec::new();
        let mut start = 0;
        for &end in cuts.iter().chain(std::iter::once(&END)) {
            let frame = r
                .render_frame(&input(start..end), 1, &events(start), Vec::new(), false)
                .unwrap();
            out.extend_from_slice(&frame.samples);
            start = end;
        }
        out
    };
    let blocks: Vec<usize> = (1..END / 64).map(|b| b * 64).collect();
    let dated = render(&blocks, &|start| match start {
        0 => vec![dated_move(DATED_A, 0, 0)],
        s if s == SETTLE => vec![
            dated_move(DATED_B, 50, (moved - s) as u64),
            dated_move(DATED_C, 0, (jumped - s) as u64),
        ],
        _ => Vec::new(),
    });
    let mut cuts: Vec<usize> = (1..SETTLE / 64).map(|b| b * 64).collect();
    cuts.extend([SETTLE, moved, jumped, END - 64]);
    let on_blocks = render(&cuts, &|start| match start {
        0 => vec![dated_move(DATED_A, 0, 0)],
        s if s == moved => vec![dated_move(DATED_B, 50, 0)],
        s if s == jumped => vec![dated_move(DATED_C, 0, 0)],
        _ => Vec::new(),
    });
    assert_eq!(dated.len(), on_blocks.len());
    let first_difference = dated
        .iter()
        .zip(&on_blocks)
        .position(|(a, b)| a.to_bits() != b.to_bits());
    assert_eq!(
        first_difference.map(|i| i / 12),
        None,
        "first sample that differs"
    );
    // And the move is heard: the object is not where it started.
    let at = |out: &[f32], i: usize| out[i * 12..][..12].to_vec();
    assert_ne!(at(&dated, moved - 1), at(&dated, END - 1));
}

/// An event dated past its block waits for the block holding its sample, its
/// gain with it: an object a stream un-mutes and moves at once is not heard
/// before it moves.
#[test]
fn an_event_dated_past_its_block_waits_for_its_block_gain_and_all() {
    const BLOCK: usize = 64;
    let pcm = vec![0.25f32; BLOCK];
    let mut r = dated_events_renderer(RampMode::Sample, false);
    let muted = SpatialChannelEvent {
        gain_db: Some(GAIN_DB_NEG_INF),
        ..dated_move(DATED_A, 0, 0)
    };
    r.render_frame(&pcm, 1, &[muted], Vec::new(), false)
        .unwrap();
    // Un-muted and moved on sample 36 of the next block.
    let arrival = r
        .render_frame(
            &pcm,
            1,
            &[dated_move(DATED_B, 0, (BLOCK + 36) as u64)],
            Vec::new(),
            false,
        )
        .unwrap();
    assert!(
        arrival.samples.iter().all(|&s| s == 0.0),
        "heard on the block the event arrived with"
    );
    let state = &r.channel_states[0];
    assert_eq!(state.ramp.target_position, DATED_A, "moved a block early");
    assert_eq!(state.gain_db, GAIN_DB_NEG_INF, "un-muted a block early");

    let due = r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
    let state = &r.channel_states[0];
    assert_eq!(state.ramp.target_position, DATED_B);
    assert_eq!(state.gain_db, 0.0);
    assert!(due.samples.iter().any(|&s| s != 0.0), "never un-muted");
    assert!(r.channel_states[0].schedule.is_empty());
}

/// An offset of a second or more is a broken clock, not a schedule: the event
/// is applied when it arrives, as every event used to be, rather than holding
/// the object back for good.
#[test]
fn an_event_dated_a_second_past_its_block_is_applied_at_once() {
    const BLOCK: usize = 64;
    let pcm = vec![0.25f32; BLOCK];
    let ramp_after = |offset: u64| {
        let mut r = dated_events_renderer(RampMode::Sample, false);
        r.render_frame(&pcm, 1, &[dated_move(DATED_A, 0, 0)], Vec::new(), false)
            .unwrap();
        r.render_frame(
            &pcm,
            1,
            &[dated_move(DATED_B, 500, offset)],
            Vec::new(),
            false,
        )
        .unwrap();
        assert!(r.channel_states[0].schedule.is_empty());
        let ramp = &r.channel_states[0].ramp;
        (ramp.target_position, ramp.remaining_ramp_units)
    };
    assert_eq!(ramp_after(48_000), ramp_after(0));
    assert_eq!(ramp_after(u64::MAX), ramp_after(0));
    assert_eq!(ramp_after(0), (DATED_B, Some(500 - BLOCK as u64)));
}

/// A dated move is not heard before its sample, whatever the stride of the
/// per-sample ramp's gain lookups: a jump that lands inside a segment the
/// stride is interpolating ends that segment on the sample before it, and
/// does not pull its earlier samples toward where it lands. Per-sample lookups
/// leave every sample before the jump bit for bit as without it; with a
/// stride, the samples before it are no further from the per-sample gains
/// than the jump-free render's are (the segment ends earlier, which only
/// brings them closer), a small fraction of what the jump moves.
#[test]
fn a_dated_move_is_not_heard_before_its_sample() {
    const BLOCK: usize = 64;
    const BLOCKS: usize = 30;
    const MOVING: usize = 24; // past the gain slew's fade-in
    let input = vec![0.25f32; BLOCK];
    // The jump lands inside a moving block, between two lookups at every
    // stride but 1.
    let jump_at = MOVING * BLOCK + BLOCK + 21;
    let render = |stride: usize, with_jump: bool| -> Vec<f32> {
        let mut r = dated_events_renderer(RampMode::Sample, false);
        r.control.live.write().options.sample_ramp_stride = stride;
        let mut out = Vec::new();
        for block in 0..BLOCKS {
            let events = match block {
                0 => vec![dated_move(DATED_A, 0, 0)],
                // A ramp across six blocks; the jump is dated past the block
                // it comes with.
                b if b == MOVING => {
                    let mut events = vec![dated_move(DATED_B, (6 * BLOCK) as u32, 0)];
                    if with_jump {
                        events.push(dated_move(DATED_C, 0, (jump_at - MOVING * BLOCK) as u64));
                    }
                    events
                }
                _ => Vec::new(),
            };
            out.extend(
                r.render_frame(&input, 1, &events, Vec::new(), false)
                    .unwrap()
                    .samples,
            );
        }
        out
    };
    let largest_difference = |a: &[f32], b: &[f32], samples: std::ops::Range<usize>| {
        a[samples.start * 12..samples.end * 12]
            .iter()
            .zip(&b[samples.start * 12..samples.end * 12])
            .map(|(x, y)| (x - y).abs())
            .fold(0.0f32, f32::max)
    };

    let exact = render(1, true);
    let exact_without = render(1, false);
    let first_difference = exact
        .iter()
        .zip(&exact_without)
        .position(|(a, b)| a.to_bits() != b.to_bits())
        .map(|i| i / 12);
    assert_eq!(
        first_difference,
        Some(jump_at),
        "per-sample lookups: the jump must first be heard on its own sample"
    );
    let jump = largest_difference(&exact, &exact_without, jump_at..jump_at + 8);

    for stride in [8, crate::live_params::MAX_SAMPLE_RAMP_STRIDE] {
        let before_jump = 0..jump_at;
        let jumped = largest_difference(&render(stride, true), &exact, before_jump.clone());
        let ramped = largest_difference(&render(stride, false), &exact_without, before_jump);
        assert!(
            jumped <= ramped + 1e-6,
            "stride {stride}: before the jump the mix is {jumped} off the per-sample gains, \
             against {ramped} without the jump"
        );
        assert!(
            jumped < jump / 10.0,
            "stride {stride}: the jump ({jump}) is heard before its sample ({jumped})"
        );
    }
}

/// An event restating the target a ramp is already heading to, with the time
/// it has left (what the IAMF bridge sends for every object when another one
/// moves), leaves the ramp running as it was: neither its origin nor its
/// progress is reset, so the object keeps going instead of jumping back
/// toward where the ramp started. Whether the restatement is dated inside a
/// block, carried from the block before, or lands on a block's first sample,
/// and at every stride.
#[test]
fn restating_a_running_ramps_target_keeps_its_trajectory() {
    const BLOCK: usize = 64;
    const START: usize = 24 * BLOCK; // past the gain slew's fade-in
    const RAMP: usize = 3000;
    const BLOCKS: usize = (START + RAMP) / BLOCK + 4;
    let input = vec![0.25f32; BLOCK];
    // (sample the restatement is dated on, block it arrives with)
    let cases = [
        (START + 1000, (START + 1000) / BLOCK),
        (START + 1000, (START + 1000) / BLOCK - 1),
        (START + 16 * BLOCK, START / BLOCK + 16),
    ];
    for stride in [1, 8] {
        let render = |restated: Option<(usize, usize)>| -> Vec<f32> {
            let mut r = dated_events_renderer(RampMode::Sample, false);
            r.control.live.write().options.sample_ramp_stride = stride;
            let mut out = Vec::new();
            for block in 0..BLOCKS {
                let mut events = Vec::new();
                if block == 0 {
                    events.push(dated_move(DATED_A, 0, 0));
                }
                if block == START / BLOCK {
                    events.push(dated_move(DATED_B, RAMP as u32, 0));
                }
                if let Some((at, arrives)) = restated
                    && block == arrives
                {
                    let left = (START + RAMP - at) as u32;
                    events.push(dated_move(DATED_B, left, (at - block * BLOCK) as u64));
                }
                out.extend(
                    r.render_frame(&input, 1, &events, Vec::new(), false)
                        .unwrap()
                        .samples,
                );
            }
            out
        };
        let uninterrupted = render(None);
        for case in cases {
            let restated = render(Some(case));
            let first_difference = restated
                .iter()
                .zip(&uninterrupted)
                .position(|(a, b)| a.to_bits() != b.to_bits())
                .map(|i| i / 12);
            assert_eq!(
                first_difference, None,
                "stride {stride}, restated on sample {} arriving with block {}: the ramp was disturbed",
                case.0, case.1
            );
        }
    }
}
