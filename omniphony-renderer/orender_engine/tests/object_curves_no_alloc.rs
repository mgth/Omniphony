//! Once it is running, redrawing the objects' movements allocates nothing: the
//! updates it adds are made of the metadata of packets already rendered.

use abi_stable::std_types::{ROption, RVec};
use bridge_api::{
    RChannelLabel, RCoordinateFormat, RDecodedFrame, REvent, RMetadataFrame, RObjectChannel,
    RPushResult, RVbapCartesianDefaults, RVbapTableMode,
};
use orender_engine::decode_step::DecodedPacket;
use orender_engine::frame_pipeline::FramePipeline;
use orender_engine::object_curves::ObjectCurves;
use orender_engine::osc::OscSender;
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
            object_channels: (0..OBJECTS)
                .filter(|_| index == 0)
                .map(|id| RObjectChannel {
                    id,
                    channel: id + 1,
                })
                .collect(),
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
                channel_count: OBJECTS + 1,
                pcm: RVec::new(),
                channel_labels: std::iter::once(RChannelLabel::LFE)
                    .chain((0..OBJECTS).map(|_| RChannelLabel::Object))
                    .collect(),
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

/// Who is shown the objects.
#[derive(Clone, Copy, Debug)]
enum Shown {
    ToNobody,
    ToAnOscClient,
    OnTheOverlay,
}

/// Until `client` has been sent the frame the pipeline has just shown.
fn wait_for_an_object_frame(client: &std::net::UdpSocket) {
    const ADDRESS: &[u8] = b"/omniphony/spatial/frame";
    let mut datagram = [0u8; 65536];
    loop {
        let n = client.recv(&mut datagram).expect("an object frame");
        if datagram[..n].windows(ADDRESS.len()).any(|w| w == ADDRESS) {
            return;
        }
    }
}

/// Nor does planning and showing the updates it adds, in frames that brought
/// none, whoever is shown the objects.
#[test]
fn what_a_redraw_adds_is_planned_and_shown_without_allocating() {
    for shown in [Shown::ToNobody, Shown::ToAnOscClient, Shown::OnTheOverlay] {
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
        let client = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .unwrap();
        let std::net::SocketAddr::V4(address) = client.local_addr().unwrap() else {
            unreachable!()
        };
        let mut osc = matches!(shown, Shown::ToAnOscClient)
            .then(|| OscSender::listening_on(address, std::net::Ipv4Addr::LOCALHOST).unwrap());
        let mut pipeline = FramePipeline::new(RCoordinateFormat::Cartesian);
        let mut curves = ObjectCurves::default();
        let mut held: VecDeque<(bool, DecodedPacket)> = VecDeque::new();
        let (mut added, mut allocating) = (0, 0);
        for index in 0..2000 {
            let packet = packet(index);
            curves.note(&packet);
            let states = !packet.result.frames[0].metadata.is_empty();
            held.push_back((states, packet));
            if held.len() <= 50 {
                continue;
            }
            let (states, mut packet) = held.pop_front().unwrap();
            curves.release(&mut packet);
            let frame = &packet.result.frames[0];
            if matches!(shown, Shown::OnTheOverlay) {
                // Drawn, as a player does: it is only fed while it is.
                orender_engine::overlay::build_ass(640, 360);
            }
            ALLOCATIONS.set(Some(0));
            pipeline
                .prepare(
                    frame,
                    (index - 50) * FRAME,
                    Some(&mut renderer),
                    osc.as_mut(),
                )
                .unwrap();
            let allocations = ALLOCATIONS.replace(None).unwrap();
            pipeline.stream.frame_events.clear();
            if index >= 800 && !states && !frame.metadata.is_empty() {
                added += 1;
                allocating += u32::from(allocations != 0);
            }
            if osc.is_some() && !frame.metadata.is_empty() {
                wait_for_an_object_frame(&client);
            }
            let objects = pipeline.stream.shown_objects().iter();
            let objects = objects.filter(|object| !object.fixed).count();
            if !matches!(shown, Shown::ToNobody) {
                assert_eq!(objects, OBJECTS as usize);
            }
            curves.recycle(&mut packet.result);
        }
        assert!(added > 50, "{added} frames with an update added");
        // The thread that sends to the client hands each list back once it has
        // sent it: one more is made the first times it is not back yet.
        let late = if osc.is_some() { 3 } else { 0 };
        assert!(allocating <= late, "{shown:?}: {allocating} of {added}");
    }
}
