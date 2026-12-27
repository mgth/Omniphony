//! Once it is running, redrawing the objects' movements allocates nothing: the
//! updates it adds are made of the metadata of packets already rendered.

use abi_stable::std_types::{ROption, RVec};
use bridge_api::{
    RChannelLabel, RCoordinateFormat, RDecodedFrame, REvent, RMetadataFrame, RPushResult,
    RVbapCartesianDefaults, RVbapTableMode,
};
use orender_engine::decode_step::DecodedPacket;
use orender_engine::frame_pipeline::FramePipeline;
use orender_engine::object_curves::ObjectCurves;
use orender_engine::renderer_build::{HostBuildOptions, build_spatial_renderer};
use renderer::speaker_layout::SpeakerLayout;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::VecDeque;

thread_local! {
    static ALLOCATIONS: Cell<Option<u64>> = const { Cell::new(None) };
}

struct Counting;

fn count() {
    let _ = ALLOCATIONS.try_with(|n| n.set(n.get().map(|n| n + 1)));
}

// SAFETY: every call is passed on to the system allocator as it came.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: the caller's contract is the same.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller's contract is the same.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count();
        // SAFETY: the caller's contract is the same.
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const FRAME: u64 = 480;
const OBJECTS: u32 = 12;

/// Object `id` at `seconds`, as a payload states it: each on its own circle.
fn position(id: u32, seconds: f64) -> [f64; 3] {
    let angle = seconds * 0.3 + f64::from(id);
    let on = |v: f64| (v * 31.0).round() / 31.0;
    [on(0.8 * angle.sin()), on(0.8 * angle.cos()), 0.0]
}

/// A packet that states every object when a code has changed, as the 1536
/// samples before it are over.
fn packet(index: u64) -> DecodedPacket {
    let at = index * FRAME;
    let states = |at: u64| -> Vec<[f64; 3]> {
        let block = at / 1536;
        (0..OBJECTS)
            .map(|id| position(id, block as f64 * 0.032))
            .collect()
    };
    let mut metadata = RVec::new();
    if index == 0 || states(at) != states(at - FRAME) {
        metadata.push(RMetadataFrame {
            events: (0..OBJECTS)
                .zip(states(at))
                .map(|(id, pos)| REvent {
                    id,
                    sample_pos: at,
                    has_pos: true,
                    pos,
                    gain_db: 0,
                    size: [0.0; 3],
                    ramp_duration: 1536,
                })
                .collect(),
            object_channels: RVec::new(),
            channel_gains: RVec::new(),
            name_updates: RVec::new(),
            sample_pos: at,
            ramp_duration: 1536,
        });
    }
    DecodedPacket {
        result: RPushResult {
            frames: vec![RDecodedFrame {
                sampling_frequency: 48_000,
                sample_count: FRAME as u32,
                channel_count: 1,
                pcm: RVec::new(),
                channel_labels: vec![RChannelLabel::Object].into(),
                metadata,
                drc_gain: 1.0,
                drc_ramp_duration: 0,
                dialogue_level: ROption::RNone,
                is_new_segment: false,
            }]
            .into(),
            error_message: Default::default(),
            did_reset: false,
        },
        decode_ms: 0.0,
        declaration: None,
        declaration_frame: 0,
    }
}

#[test]
fn a_running_redraw_allocates_nothing() {
    let mut curves = ObjectCurves::default();
    let mut held: VecDeque<DecodedPacket> = VecDeque::with_capacity(64);
    let (mut stated, mut played) = (0, 0);
    let mut most = 0;
    for index in 0..6000 {
        let packet = packet(index);
        // Ten seconds to have seen all it has to make room for.
        let warm = index >= 1000;
        let states = packet.result.frames[0].metadata.len();
        ALLOCATIONS.set(Some(0));
        curves.note(&packet);
        held.push_back(packet);
        let due = (held.len() > 50).then(|| held.pop_front().unwrap());
        let mut done = due.map(|mut packet| {
            curves.release(&mut packet);
            packet
        });
        let updates = done
            .as_ref()
            .map_or(0, |p| p.result.frames[0].metadata.len());
        if let Some(packet) = &mut done {
            curves.recycle(&mut packet.result);
        }
        let allocations = ALLOCATIONS.replace(None).unwrap();
        if warm {
            most = most.max(allocations);
            stated += states;
            played += updates;
        }
    }
    assert!(played > stated + 500, "{played} updates for {stated}");
    assert_eq!(most, 0);
}

/// Nor does planning the updates it adds, in frames that brought none: what a
/// payload states is converted in memory kept from the one before.
#[test]
fn planning_what_a_redraw_adds_allocates_nothing() {
    let mut renderer = build_spatial_renderer(
        &HostBuildOptions::default(),
        SpeakerLayout::preset_stereo().unwrap(),
        48_000,
        RVbapCartesianDefaults {
            x_size: 5,
            y_size: 5,
            z_size: 3,
            z_neg_size: 0,
            allow_negative_z: false,
        },
        RVbapTableMode::Cartesian,
        None,
    )
    .unwrap();
    let mut pipeline = FramePipeline::new(RCoordinateFormat::Cartesian);
    let mut curves = ObjectCurves::default();
    let mut held: VecDeque<(u64, DecodedPacket)> = VecDeque::new();
    let (mut added, mut most) = (0, 0);
    for index in 0..3000 {
        let packet = packet(index);
        curves.note(&packet);
        let stated = packet.result.frames[0].metadata.len();
        held.push_back((stated as u64, packet));
        if held.len() <= 50 {
            continue;
        }
        let (stated, mut packet) = held.pop_front().unwrap();
        curves.release(&mut packet);
        let frame = &packet.result.frames[0];
        ALLOCATIONS.set(Some(0));
        pipeline
            .prepare(frame, (index - 50) * FRAME, Some(&mut renderer), None)
            .unwrap();
        let allocations = ALLOCATIONS.replace(None).unwrap();
        pipeline.stream.frame_events.clear();
        if index >= 1000 && stated == 0 && !frame.metadata.is_empty() {
            added += 1;
            most = most.max(allocations);
        }
        curves.recycle(&mut packet.result);
    }
    assert!(added > 100, "{added} frames with an update added");
    assert_eq!(most, 0);
}
