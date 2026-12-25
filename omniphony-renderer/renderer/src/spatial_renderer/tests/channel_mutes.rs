//! The mutes that follow a channel's position or movement: the source box and
//! the muting of static objects.

use super::*;

/// The source box mutes what sits outside it exactly as a mute would, on the
/// speaker path and on the headphone one: a bed channel by the speaker its
/// label routes to, an object by its position. Disabled, it changes nothing.
#[test]
fn source_bounds_mute_the_channels_outside_the_box_like_a_mute() {
    use crate::live_params::{OutputMode, SourceBounds};
    let pcm: Vec<f32> = (0..3 * 480)
        .map(|i| ((i * 7919) % 211) as f32 / 211.0 - 0.5)
        .collect();
    let events = vec![
        // Channel 0: the bed's L, routed to FL on the floor.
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
        // Channel 1: an object up at the front, inside the box below.
        SpatialChannelEvent {
            channel_idx: 1,
            is_bed: false,
            gain_db: Some(0.0),
            ramp_length: Some(0),
            size: Some([0.0; 3]),
            position: Some([0.0, 1.0, 1.0]),
            sample_pos: Some(0),
            object_id: None,
        },
        // Channel 2: an object at the back, on the floor.
        SpatialChannelEvent {
            channel_idx: 2,
            is_bed: false,
            gain_db: Some(0.0),
            ramp_length: Some(0),
            size: Some([0.0; 3]),
            position: Some([0.0, -1.0, 0.0]),
            sample_pos: Some(0),
            object_id: None,
        },
    ];
    let render = |mode: OutputMode, setup: &dyn Fn(&mut crate::live_params::LiveParams)| {
        let mut r = renderer_for_layout(SpeakerLayout::preset("7.1.4").unwrap());
        r.configure_channel_routing(&[ChannelRoute::Direct(bridge_api::RChannelLabel::L)]);
        {
            let mut live = r.control.live.write();
            live.binaural.output_mode = mode;
            setup(&mut live);
        }
        r.control.mark_object_params_dirty();
        let mut out = Vec::new();
        for block in 0..6 {
            let ev: &[SpatialChannelEvent] = if block == 0 { &events } else { &[] };
            out.extend(
                r.render_frame(&pcm, 3, ev, Vec::new(), false)
                    .unwrap()
                    .samples,
            );
        }
        out
    };
    // Heights only: the floor bed channel and the floor object are out.
    let heights = SourceBounds::new(true, [-1.0, -1.0, 0.5], [1.0, 1.0, 1.0]);
    for mode in [OutputMode::SpeakerArray, OutputMode::Binaural] {
        let plain = render(mode, &|_| {});
        let muted = render(mode, &|live| {
            live.objects.entry(0).or_default().muted = true;
            live.objects.entry(2).or_default().muted = true;
        });
        let bounded = render(mode, &|live| live.source_bounds = heights);
        let disabled = render(mode, &|live| {
            live.source_bounds = SourceBounds {
                enabled: false,
                ..heights
            }
        });
        assert!(
            energy(&muted) > 1e-3,
            "{mode:?}: the object inside is heard"
        );
        assert!(
            energy(&muted) < energy(&plain),
            "{mode:?}: the mutes cut something"
        );
        assert_eq!(bounded, muted, "{mode:?}: the box mutes as the mutes do");
        assert_eq!(disabled, plain, "{mode:?}: a disabled box changes nothing");
    }
}

#[test]
fn source_bounds_clamp_order_and_bound_nothing_at_the_cube_ends() {
    use crate::live_params::SourceBounds;
    let b = SourceBounds::new(true, [0.5, 2.0, f32::NAN], [-0.5, -3.0, 0.25]);
    assert_eq!(b.min, [-0.5, -1.0, -1.0]);
    assert_eq!(b.max, [0.5, 1.0, 0.25]);
    assert!(b.is_active());
    assert!(!SourceBounds::default().is_active());
    assert!(!SourceBounds::new(true, [-1.0; 3], [1.0; 3]).is_active());
    assert!(!SourceBounds::new(false, [0.0; 3], [0.5; 3]).is_active());
    // A side at the end of the cube admits what lies beyond it.
    let full_x = SourceBounds::new(true, [-1.0, 0.0, -1.0], [1.0, 1.0, 1.0]);
    assert!(full_x.admits([1.5, 0.5, -2.0]));
    assert!(!full_x.admits([0.0, -0.1, 0.0]));
    assert!(
        full_x.admits([0.0, 0.0, 0.0]),
        "the sides themselves are inside"
    );
}

/// An object event placing `channel_idx` at `position`, at its block's start.
fn placed(channel_idx: usize, position: [f64; 3]) -> SpatialChannelEvent {
    SpatialChannelEvent {
        channel_idx,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(0),
        size: Some([0.0; 3]),
        position: Some(position),
        sample_pos: Some(0),
        object_id: None,
    }
}

/// "Mute static objects" leaves only what moves: everything else is muted
/// exactly as its mute would, on the speaker path and on the headphone one —
/// the bed routed to its speaker, a bed channel placed as an object, an
/// object that stays put, and a moving object until its first move (being
/// placed is not moving).
#[test]
fn mute_static_objects_leaves_only_what_moves_like_mutes_on_the_rest() {
    use crate::live_params::{OutputMode, StaticObjectMute};
    const CHANNELS: usize = 4;
    const BLOCK: usize = 480;
    const BLOCKS: usize = 12;
    let pcm: Vec<f32> = (0..CHANNELS * BLOCK)
        .map(|i| ((i * 7919) % 211) as f32 / 211.0 - 0.5)
        .collect();
    let events = |block: usize| {
        let mut events = vec![
            // Channel 1: a bed channel placed as an object, never moving.
            placed(1, [1.0, 1.0, 0.0]),
            // Channel 2: an object that stays where it is.
            placed(2, [0.0, 1.0, 1.0]),
            // Channel 3: an object placed on block 0, moving on every block
            // after.
            placed(3, [-1.0 + 0.1 * block as f64, 0.0, 0.0]),
        ];
        if block == 0 {
            // Channel 0: the bed's L, routed to FL.
            events.push(SpatialChannelEvent {
                channel_idx: 0,
                is_bed: true,
                gain_db: Some(0.0),
                ramp_length: Some(0),
                size: None,
                position: None,
                sample_pos: Some(0),
                object_id: None,
            });
        }
        events
    };
    // `mutes`: on each block, the channels muted by their M.
    let render = |mode: OutputMode, mute_static: bool, mutes: &dyn Fn(usize) -> Vec<usize>| {
        let mut r = renderer_for_layout(SpeakerLayout::preset("7.1.4").unwrap());
        r.configure_channel_routing(&[ChannelRoute::Direct(bridge_api::RChannelLabel::L)]);
        {
            let mut live = r.control.live.write();
            live.binaural.output_mode = mode;
            live.static_objects = StaticObjectMute::new(mute_static, 0.04);
        }
        let mut out = Vec::new();
        for block in 0..BLOCKS {
            {
                let mut live = r.control.live.write();
                live.objects.clear();
                for channel in mutes(block) {
                    live.objects.entry(channel).or_default().muted = true;
                }
            }
            r.control.mark_object_params_dirty();
            out.extend(
                r.render_frame(&pcm, CHANNELS, &events(block), Vec::new(), false)
                    .unwrap()
                    .samples,
            );
        }
        for channel in 0..3 {
            assert_eq!(r.channel_muted_as_static(channel), mute_static, "{channel}");
        }
        assert!(!r.channel_muted_as_static(3), "it keeps moving");
        out
    };
    for mode in [OutputMode::SpeakerArray, OutputMode::Binaural] {
        let plain = render(mode, false, &|_| Vec::new());
        let muted = render(mode, false, &|block| {
            if block == 0 {
                vec![0, 1, 2, 3]
            } else {
                vec![0, 1, 2]
            }
        });
        let only_moving = render(mode, true, &|_| Vec::new());
        assert!(
            energy(&muted) > 1e-3 && energy(&muted) < energy(&plain),
            "{mode:?}: the mutes cut something, not everything"
        );
        assert_eq!(
            only_moving, muted,
            "{mode:?}: all but the moving object is muted, as their mutes do"
        );
    }
}

/// An object is heard while it moves — along a move's ramp, then for the
/// hold — and muted once it rests longer; a restatement of where it is, or
/// float noise, is no move. A reset forgets its moves. Off, nothing is muted.
#[test]
fn an_object_is_heard_while_it_moves_and_for_the_hold() {
    use crate::live_params::StaticObjectMute;
    const BLOCK: usize = 480;
    let pcm: Vec<f32> = (0..BLOCK)
        .map(|i| ((i * 7919) % 211) as f32 / 211.0 - 0.5)
        .collect();
    let mut r = renderer_for_layout(SpeakerLayout::preset("7.1.4").unwrap());
    // 40 ms: four blocks.
    r.control.live.write().static_objects = StaticObjectMute::new(true, 0.04);
    let block = |r: &mut SpatialRenderer, ev: &[SpatialChannelEvent]| {
        energy(
            &r.render_frame(&pcm, 1, ev, Vec::new(), false)
                .unwrap()
                .samples,
        )
    };
    let here = || placed(0, [0.0, 1.0, 0.0]);
    // The hold, then the gain slew down.
    let rest = |r: &mut SpatialRenderer| {
        for _ in 0..6 {
            block(r, &[]);
        }
    };

    assert_eq!(block(&mut r, &[here()]), 0.0, "placed is not moving");
    assert_eq!(block(&mut r, &[here()]), 0.0);
    assert_eq!(
        block(&mut r, &[placed(0, [1e-5, 1.0, 0.0])]),
        0.0,
        "float noise"
    );
    assert!(r.channel_muted_as_static(0));

    assert!(
        block(&mut r, &[placed(0, [0.5, 1.0, 0.0])]) > 0.0,
        "it moves"
    );
    assert!(!r.channel_muted_as_static(0));
    for _ in 0..3 {
        assert!(
            block(&mut r, &[here_at(0.5)]) > 0.0,
            "restated, within the hold"
        );
    }
    assert!(!r.channel_muted_as_static(0), "the last block in the hold");
    let _ = block(&mut r, &[]);
    assert!(r.channel_muted_as_static(0), "past the hold");
    rest(&mut r);
    assert_eq!(block(&mut r, &[]), 0.0, "faded out");

    let ramp = SpatialChannelEvent {
        ramp_length: Some(10 * BLOCK as u32),
        ..placed(0, [-0.5, 1.0, 0.0])
    };
    assert!(block(&mut r, &[ramp]) > 0.0);
    for _ in 0..13 {
        assert!(block(&mut r, &[]) > 0.0, "along its ramp, then the hold");
    }
    let _ = block(&mut r, &[]);
    assert!(r.channel_muted_as_static(0));
    rest(&mut r);

    assert!(block(&mut r, &[placed(0, [0.0, 0.0, 0.0])]) > 0.0);
    r.reset_runtime_state();
    assert_eq!(
        block(&mut r, &[here()]),
        0.0,
        "a reset forgets the move: placed anew, not moving"
    );
    assert!(r.channel_muted_as_static(0));

    r.control.live.write().static_objects = StaticObjectMute::new(false, 0.04);
    let _ = block(&mut r, &[]);
    assert!(!r.channel_muted_as_static(0), "off");
    assert!(block(&mut r, &[]) > 0.0, "nothing is muted");

    /// An object event restating `[x, 1, 0]`.
    fn here_at(x: f64) -> SpatialChannelEvent {
        placed(0, [x, 1.0, 0.0])
    }
}

/// A one-channel-loud block: `pcm` carries noise on `channel` alone, of
/// `channels`.
fn noise_on(channel: usize, channels: usize, block: usize) -> Vec<f32> {
    (0..channels * block)
        .map(|i| {
            if i % channels == channel {
                ((i * 7919) % 211) as f32 / 211.0 - 0.5
            } else {
                0.0
            }
        })
        .collect()
}

/// A fixed channel never moves: a virtualized bed channel the placement
/// moves (surrounds from Side to Back) stays muted, as a direct one does,
/// while an object past the fixed channels is heard when it moves.
#[test]
fn a_fixed_channel_placed_anew_stays_muted_as_static() {
    use crate::live_params::StaticObjectMute;
    const CHANNELS: usize = 3;
    const BLOCK: usize = 480;
    let mut r = renderer_for_layout(SpeakerLayout::preset("7.1.4").unwrap());
    // L direct, Ls virtualized: the two fixed channels; channel 2 an object.
    r.configure_channel_routing(&[
        ChannelRoute::Direct(bridge_api::RChannelLabel::L),
        ChannelRoute::Virtual,
    ]);
    r.control.live.write().static_objects = StaticObjectMute::new(true, 0.04);
    let surround = noise_on(1, CHANNELS, BLOCK);
    for (block, position) in [
        [-1.0, 0.0, 0.0],
        [-1.0, 0.0, 0.0],
        [-1.0, -1.0, 0.0],
        [-1.0, -1.0, 0.0],
        [-1.0, 0.0, 0.0],
    ]
    .into_iter()
    .enumerate()
    {
        let out = r
            .render_frame(
                &surround,
                CHANNELS,
                &[placed(1, position)],
                Vec::new(),
                false,
            )
            .unwrap()
            .samples;
        assert_eq!(
            energy(&out),
            0.0,
            "block {block}: a new placement is no move"
        );
        assert!(r.channel_muted_as_static(1));
        assert!(r.channel_muted_as_static(0), "a direct fixed channel");
    }

    let object = noise_on(2, CHANNELS, BLOCK);
    let _ = r.render_frame(
        &object,
        CHANNELS,
        &[placed(2, [0.0, 1.0, 0.0])],
        Vec::new(),
        false,
    );
    let moved = r
        .render_frame(
            &object,
            CHANNELS,
            &[placed(2, [0.5, 1.0, 0.0])],
            Vec::new(),
            false,
        )
        .unwrap()
        .samples;
    assert!(energy(&moved) > 0.0, "an object past them moves");
    assert!(!r.channel_muted_as_static(2));
}

/// A move dated ahead of its block counts from the block holding its own
/// sample, as the move itself does: the object stays muted until then.
#[test]
fn a_move_dated_ahead_counts_from_its_own_block() {
    use crate::live_params::StaticObjectMute;
    const BLOCK: usize = 480;
    let pcm = noise_on(0, 1, BLOCK);
    let mut r = renderer_for_layout(SpeakerLayout::preset("7.1.4").unwrap());
    r.control.live.write().static_objects = StaticObjectMute::new(true, 0.04);
    let mut block = |ev: &[SpatialChannelEvent]| {
        energy(
            &r.render_frame(&pcm, 1, ev, Vec::new(), false)
                .unwrap()
                .samples,
        )
    };
    for _ in 0..3 {
        assert_eq!(block(&[placed(0, [0.0, 1.0, 0.0])]), 0.0, "at rest");
    }
    // Due on the first sample of the second block after this one.
    let ahead = SpatialChannelEvent {
        sample_pos: Some(2 * BLOCK as u64),
        ..placed(0, [0.5, 1.0, 0.0])
    };
    assert_eq!(block(&[ahead]), 0.0, "the block it arrives with");
    assert_eq!(block(&[]), 0.0, "the block before its sample");
    assert!(block(&[]) > 0.0, "the block holding its sample");
}

/// Motion belongs to the object, not to the channel: objects that trade
/// channels without moving stay muted, and an object handed a channel
/// inherits none of its previous occupant's hold.
#[test]
fn motion_follows_the_object_across_channel_remaps() {
    use crate::live_params::StaticObjectMute;
    const CHANNELS: usize = 2;
    const BLOCK: usize = 480;
    let pcm: Vec<f32> = (0..CHANNELS * BLOCK)
        .map(|i| ((i * 7919) % 211) as f32 / 211.0 - 0.5)
        .collect();
    let mut r = renderer_for_layout(SpeakerLayout::preset("7.1.4").unwrap());
    r.control.live.write().static_objects = StaticObjectMute::new(true, 0.04);
    let object = |id: u32, channel: usize, position: [f64; 3]| SpatialChannelEvent {
        object_id: Some(id),
        ..placed(channel, position)
    };
    let (a, b) = ([-0.5, 1.0, 0.0], [0.5, 1.0, 0.0]);
    let block = |r: &mut SpatialRenderer, ev: &[SpatialChannelEvent]| {
        energy(
            &r.render_frame(&pcm, CHANNELS, ev, Vec::new(), false)
                .unwrap()
                .samples,
        )
    };
    for _ in 0..3 {
        assert_eq!(block(&mut r, &[object(20, 0, a), object(21, 1, b)]), 0.0);
    }
    for _ in 0..3 {
        assert_eq!(
            block(&mut r, &[object(20, 1, a), object(21, 0, b)]),
            0.0,
            "swapped channels, neither moved"
        );
    }

    // Object 20 moves on channel 1, then object 30 takes the channel over
    // within its hold, placed: it is not moving.
    assert!(block(&mut r, &[object(20, 1, [0.0, 0.0, 0.0])]) > 0.0);
    let _ = block(&mut r, &[object(30, 1, [0.0, -1.0, 0.0])]);
    assert!(r.channel_muted_as_static(1), "no hold inherited");
    for _ in 0..8 {
        let _ = block(&mut r, &[]);
    }

    // Object 20, back on channel 0 at rest, has a move dated two blocks
    // ahead when channel 0 goes to object 40, at rest: the move was 20's.
    let ahead = SpatialChannelEvent {
        sample_pos: Some(2 * BLOCK as u64),
        ..object(20, 0, [0.9, 1.0, 0.0])
    };
    let _ = block(&mut r, &[object(20, 0, a)]);
    let _ = block(&mut r, &[ahead]);
    for _ in 0..4 {
        assert_eq!(
            block(&mut r, &[object(40, 0, [0.0, 1.0, 1.0])]),
            0.0,
            "the previous owner's scheduled move is not the new one's"
        );
    }
}

/// What a client is told is the decision the rendered block took: with a
/// block longer than the hold, a move heard in it is reported as moving.
#[test]
fn the_static_flag_is_the_rendered_blocks_decision() {
    use crate::live_params::StaticObjectMute;
    const BLOCK: usize = 2048;
    let pcm = noise_on(0, 1, BLOCK);
    let mut r = renderer_for_layout(SpeakerLayout::preset("7.1.4").unwrap());
    r.control.live.write().static_objects = StaticObjectMute::new(true, 0.04);
    let block = |r: &mut SpatialRenderer, ev: &[SpatialChannelEvent]| {
        energy(
            &r.render_frame(&pcm, 1, ev, Vec::new(), false)
                .unwrap()
                .samples,
        )
    };
    let _ = block(&mut r, &[placed(0, [0.0, 1.0, 0.0])]);
    assert!(r.channel_muted_as_static(0));
    assert!(block(&mut r, &[placed(0, [0.5, 1.0, 0.0])]) > 0.0, "heard");
    assert!(!r.channel_muted_as_static(0), "and reported as moving");
    let _ = block(&mut r, &[]);
    assert!(r.channel_muted_as_static(0), "the next block rests");
}

/// A move that interrupts a longer ramp ends the object's motion: the
/// cancelled ramp's end does not keep it heard.
#[test]
fn an_interrupting_move_ends_the_motion() {
    use crate::live_params::StaticObjectMute;
    const BLOCK: usize = 480;
    let pcm = noise_on(0, 1, BLOCK);
    let mut r = renderer_for_layout(SpeakerLayout::preset("7.1.4").unwrap());
    // 40 ms: four blocks.
    r.control.live.write().static_objects = StaticObjectMute::new(true, 0.04);
    let block = |r: &mut SpatialRenderer, ev: &[SpatialChannelEvent]| {
        energy(
            &r.render_frame(&pcm, 1, ev, Vec::new(), false)
                .unwrap()
                .samples,
        )
    };
    let _ = block(&mut r, &[placed(0, [0.0, 1.0, 0.0])]);
    let long = SpatialChannelEvent {
        ramp_length: Some(24_000),
        ..placed(0, [-1.0, 1.0, 0.0])
    };
    assert!(block(&mut r, &[long]) > 0.0);
    assert!(
        block(&mut r, &[placed(0, [1.0, 1.0, 0.0])]) > 0.0,
        "interrupted"
    );
    for _ in 0..4 {
        let _ = block(&mut r, &[]);
    }
    assert!(
        r.channel_muted_as_static(0),
        "at rest once the hold after the interrupting move is over"
    );
}
