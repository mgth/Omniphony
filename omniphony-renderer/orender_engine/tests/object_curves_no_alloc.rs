//! Once it is running, redrawing the objects' movements allocates nothing: the
//! updates it adds are made of the metadata of packets already rendered.

use abi_stable::prefix_type::PrefixTypeTrait;
use abi_stable::sabi_trait::prelude::TD_Opaque;
use abi_stable::std_types::{ROption, RSlice, RStr, RString, RVec};
use bridge_api::*;
use orender_engine::bridge_loader::{BridgeLibs, LoadedBridge};
use orender_engine::bridge_set::BridgeSet;
use orender_engine::decode_step::{DecodedPacket, LogLevelSync};
use orender_engine::frame_pipeline::FramePipeline;
use orender_engine::object_curves::ObjectCurves;
use orender_engine::osc::OscSender;
use orender_engine::renderer_build::{HostBuildOptions, build_spatial_renderer};
use orender_engine::{Engine, LookAheadMode};
use renderer::spatial_renderer::SpatialRenderer;
use renderer::speaker_layout::SpeakerLayout;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::Arc;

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

/// The `samples` from `at` on, the first `moving` objects on their way: they
/// state every object when a code has changed, as the 1536 samples before are
/// over.
fn frame(at: u64, samples: u64, moving: u32) -> RDecodedFrame {
    let states = |at: u64| -> Vec<[f64; 3]> {
        let block = at / 1536;
        (0..OBJECTS)
            .map(|id| match id < moving {
                true => position(id, block as f64 * 0.032),
                false => position(id, 0.0),
            })
            .collect()
    };
    let mut metadata = RVec::new();
    if at == 0 || states(at) != states(at - samples) {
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
                .filter(|_| at == 0)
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
    RDecodedFrame {
        sampling_frequency: 48_000,
        sample_count: samples as u32,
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
    }
}

/// How a stream states the gain of its fixed channel.
#[derive(Clone, Copy, Debug)]
enum Gains {
    WithTheObjects,
    Once,
    Apart,
    NowAndThen,
}

impl Gains {
    const ALL: [Self; 4] = [
        Self::WithTheObjects,
        Self::Once,
        Self::Apart,
        Self::NowAndThen,
    ];

    /// State it in `frame`, the stream's `index`th.
    fn state(self, index: u64, frame: &mut RDecodedFrame) {
        let gain = || {
            vec![RChannelGain {
                channel: 0,
                gain_db: -(index as i8 & 31),
            }]
            .into()
        };
        let apart = match self {
            Self::WithTheObjects => {
                for meta in frame.metadata.iter_mut() {
                    meta.channel_gains = gain();
                }
                return;
            }
            Self::Once => index == 0,
            Self::Apart => true,
            Self::NowAndThen => index.is_multiple_of(50),
        };
        if apart {
            let meta = RMetadataFrame {
                events: RVec::new(),
                object_channels: RVec::new(),
                channel_gains: gain(),
                name_updates: RVec::new(),
                sample_pos: index * u64::from(frame.sample_count),
                ramp_duration: 0,
            };
            frame.metadata.insert(0, meta);
        }
    }
}

/// A packet of one [`frame`].
fn packet(index: u64) -> DecodedPacket {
    packet_of(frame(index * FRAME, FRAME, OBJECTS))
}

fn packet_of(frame: RDecodedFrame) -> DecodedPacket {
    DecodedPacket {
        result: RPushResult {
            frames: vec![frame].into(),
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
    redraw(&mut (0..6000).map(packet));
}

/// Nor where each payload leaves an object out, with no room left for it, and
/// the frame is long enough for updates after the payload's.
#[test]
fn a_redraw_that_completes_the_payloads_allocates_nothing() {
    const LONG: u64 = 4096;
    redraw(&mut (0..2000).map(|index| {
        let mut frame = frame(index * LONG, LONG, OBJECTS);
        for meta in frame.metadata.iter_mut().filter(|_| index > 0) {
            let left_out = index as usize % OBJECTS as usize;
            let mut events = std::mem::take(&mut meta.events).into_vec();
            events.remove(left_out);
            events.shrink_to_fit();
            meta.events = events.into();
        }
        packet_of(frame)
    }));
}

/// Nor however the stream states the gains of its fixed channels, which each
/// update added states again, in short frames and in ones that end after the
/// movement a payload states.
#[test]
fn a_redraw_with_channel_gains_allocates_nothing() {
    for gains in Gains::ALL {
        for samples in [FRAME, 1536] {
            println!("{gains:?}, frames of {samples}");
            redraw(&mut (0..2500).map(|index| {
                let mut frame = frame(index * samples, samples, 2);
                for event in frame.metadata.iter_mut().flat_map(|m| m.events.iter_mut()) {
                    event.ramp_duration = 768;
                }
                gains.state(index, &mut frame);
                packet_of(frame)
            }));
        }
    }
}

/// Nor where the stream breaks off for longer than is read ahead, and its
/// objects have to be followed anew.
#[test]
fn a_redraw_that_loses_its_objects_allocates_nothing() {
    redraw(&mut (0..6000).map(|index| {
        let mut packet = packet(index);
        // One second in five, they do not all move together.
        if index % 500 >= 400 {
            for meta in packet.result.frames[0].metadata.iter_mut() {
                meta.events[0].ramp_duration = 768;
            }
        }
        packet
    }));
}

/// Nor with as many updates in a frame as the renderer can take: one at once
/// and eight for later. Either all but one are payloads that leave an object
/// out, or a payload comes every so many frames and they are all added.
#[test]
fn a_redraw_as_full_as_can_be_allocates_nothing() {
    const NINE: u64 = 9 * 1536;
    for (samples, every, whole, pace) in [(4096, 512, false, 5e4), (NINE, NINE, true, 1.5e5)] {
        println!("frames of {samples}, payloads every {every}");
        let most = redraw(&mut (0..2500).map(|index| {
            let mut frame = frame(index * samples, samples, 2);
            let meta = |at: u64| {
                let stated = (0..OBJECTS).filter(|id| whole || *id == (at / every % 2) as u32);
                let ramp = if whole || !at.is_multiple_of(samples) {
                    every
                } else {
                    every / 2
                };
                let events = stated
                    .map(|id| REvent {
                        id,
                        sample_pos: at,
                        has_pos: true,
                        pos: position(0, at as f64 / pace),
                        gain_db: 0,
                        size: [0.0; 3],
                        ramp_duration: ramp as u32,
                    })
                    .collect::<Vec<_>>();
                RMetadataFrame {
                    events: events.into_boxed_slice().into_vec().into(),
                    object_channels: RVec::new(),
                    channel_gains: vec![RChannelGain {
                        channel: 0,
                        gain_db: -3,
                    }]
                    .into(),
                    name_updates: RVec::new(),
                    sample_pos: index * samples,
                    ramp_duration: ramp as u32,
                }
            };
            let start = index * samples;
            let dates = (start..start + samples).step_by(every as usize);
            // (Spaced payloads: one frame in four.)
            let dates = dates.filter(|_| !whole || index % 4 == 0);
            frame.metadata = dates.map(meta).collect();
            packet_of(frame)
        }));
        assert_eq!(most, 9);
    }
}

/// Nor with a payload for each object, all of them due at once.
#[test]
fn a_redraw_of_a_payload_an_object_allocates_nothing() {
    redraw(&mut (0..6000).map(|index| {
        let mut frame = frame(index * FRAME, FRAME, OBJECTS);
        if let Some(whole) = frame.metadata.pop() {
            let of = |event: &REvent| RMetadataFrame {
                events: vec![event.clone()].into(),
                object_channels: RVec::new(),
                channel_gains: RVec::new(),
                name_updates: RVec::new(),
                sample_pos: whole.sample_pos,
                ramp_duration: whole.ramp_duration,
            };
            frame.metadata = whole.events.iter().map(of).collect();
        }
        packet_of(frame)
    }));
}

/// Play `stream`, half a second behind, and count. Returns the most updates there
/// are in a frame.
fn redraw(stream: &mut dyn Iterator<Item = DecodedPacket>) -> usize {
    let mut curves = ObjectCurves::default();
    let mut held: VecDeque<DecodedPacket> = VecDeque::with_capacity(64);
    let declared: Vec<_> = (0..OBJECTS).map(|id| (id, id as usize + 1)).collect();
    let (mut stated, mut played) = (0, 0);
    let (mut most, mut fullest) = (0, 0);
    for (index, packet) in stream.enumerate() {
        // Ten seconds to have seen all it has to make room for.
        let warm = index >= 1000;
        let states = packet.result.frames[0].metadata.len();
        let packet_samples = packet.result.frames[0].sample_count;
        ALLOCATIONS.set(Some(0));
        curves.note(&packet);
        held.push_back(packet);
        let ahead = 24_000 / packet_samples as usize + 1;
        let due = (held.len() >= ahead.max(2)).then(|| held.pop_front().unwrap());
        let mut done = due.map(|mut packet| {
            curves.release(&mut packet.result.frames[0], &declared);
            packet
        });
        let updates = done
            .as_ref()
            .map_or(0, |p| p.result.frames[0].metadata.len());
        if let Some(packet) = &mut done {
            curves.recycle(&mut packet.result.frames[0]);
        }
        let allocations = ALLOCATIONS.replace(None).unwrap();
        if warm {
            most = most.max(allocations);
            stated += states;
            played += updates;
            fullest = fullest.max(updates);
        }
    }
    assert!(played > stated + 300, "{played} updates for {stated}");
    assert_eq!(most, 0);
    fullest
}

const DEFAULTS: RVbapCartesianDefaults = RVbapCartesianDefaults {
    x_size: 5,
    y_size: 5,
    z_size: 3,
    z_neg_size: 0,
    allow_negative_z: false,
};

fn renderer() -> SpatialRenderer {
    build_spatial_renderer(
        &HostBuildOptions::default(),
        SpeakerLayout::preset_stereo().unwrap(),
        48_000,
        DEFAULTS,
        RVbapTableMode::Cartesian,
        None,
    )
    .unwrap()
}

/// Held by a test while what it counts may feed the overlay: there is one for
/// the process, and any engine feeds it while it is drawn.
static OVERLAY: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Who is shown the objects.
#[derive(Clone, Copy, Debug, PartialEq)]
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

/// What becomes of the last object, a second out of two.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Last {
    Stays,
    /// Another one takes its channel.
    IsReplaced,
    /// It is not declared.
    IsLeftOut,
}

impl Last {
    /// The stream's `index`th packet.
    fn packet(self, index: u64) -> DecodedPacket {
        let mut packet = packet(index);
        if self == Self::Stays {
            return packet;
        }
        for meta in packet.result.frames[0].metadata.iter_mut() {
            if index / 100 % 2 == 1 {
                let last = meta.events.pop().unwrap();
                if self == Self::IsReplaced {
                    meta.events.push(REvent {
                        id: OBJECTS,
                        ..last
                    });
                }
            }
            let channels = meta.events.iter().zip(1..);
            meta.object_channels = channels
                .map(|(event, channel)| RObjectChannel {
                    id: event.id,
                    channel,
                })
                .collect();
        }
        packet
    }
}

/// How many frames did so, once warm.
#[derive(Default, Debug)]
struct Shows {
    /// That brought an update of the stream's own, and those that allocated.
    own: u32,
    own_allocating: u32,
    /// The same for those that only have one added.
    added: u32,
    added_allocating: u32,
}

/// Plan and show 2,000 packets, the objects' movements redrawn or `as_is`.
fn show(shown: Shown, as_is: bool, packet: impl Fn(u64) -> DecodedPacket) -> Shows {
    let mut renderer = renderer();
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
    let mut shows = Shows::default();
    for index in 0..2000 {
        let packet = packet(index);
        curves.note(&packet);
        let states = !packet.result.frames[0].metadata.is_empty();
        held.push_back((states, packet));
        if held.len() <= 50 {
            continue;
        }
        let (states, mut packet) = held.pop_front().unwrap();
        let frame = &mut packet.result.frames[0];
        if !as_is {
            curves.release(frame, &pipeline.stream.object_channels);
        }
        if matches!(shown, Shown::OnTheOverlay) {
            // Drawn, as a player does: it is only fed while it is.
            orender_engine::overlay::build_ass(640, 360);
        }
        let at = (index - 50) * FRAME;
        ALLOCATIONS.set(Some(0));
        let result = pipeline.prepare(frame, at, Some(&mut renderer), osc.as_mut());
        let allocating = u32::from(ALLOCATIONS.replace(None) != Some(0));
        result.unwrap();
        pipeline.stream.frame_events.clear();
        if index >= 800 && states {
            shows.own += 1;
            shows.own_allocating += allocating;
        } else if index >= 800 && !frame.metadata.is_empty() {
            shows.added += 1;
            shows.added_allocating += allocating;
        }
        if osc.is_some() && !frame.metadata.is_empty() {
            wait_for_an_object_frame(&client);
        }
        let objects = pipeline.stream.shown_objects().iter();
        let objects = objects.filter(|object| !object.fixed).count();
        if !matches!(shown, Shown::ToNobody) {
            let all = OBJECTS as usize;
            assert!((all - 1..=all).contains(&objects), "{objects}");
        }
        if !as_is {
            curves.recycle(frame);
        }
    }
    shows
}

impl Shown {
    const EACH: [Self; 3] = [Self::ToNobody, Self::ToAnOscClient, Self::OnTheOverlay];

    /// The thread that sends to the client hands each list back once it has
    /// sent it: one more is made the first times it is not back yet.
    fn late(self) -> u32 {
        if self == Self::ToAnOscClient { 3 } else { 0 }
    }
}

/// Nor does planning and showing the updates it adds, in frames that brought
/// none, whoever is shown the objects, and whichever these are.
#[test]
fn what_a_redraw_adds_is_planned_and_shown_without_allocating() {
    let _overlay = OVERLAY.lock().unwrap_or_else(|e| e.into_inner());
    let lasts = [Last::Stays, Last::IsReplaced, Last::IsLeftOut];
    for (shown, last) in Shown::EACH
        .into_iter()
        .flat_map(|w| lasts.map(|last| (w, last)))
    {
        let shows = show(shown, false, |index| last.packet(index));
        assert!(shows.added > 50, "{shows:?}");
        assert!(
            shows.added_allocating <= shown.late(),
            "{shown:?}, the last {last:?}: {shows:?}"
        );
    }
}

/// Neither do the stream's own updates, nor any mix of the two, whatever the
/// length of the objects' names, stated once or each time, and wherever in a
/// payload each object is.
#[test]
fn names_of_any_length_are_shown_without_allocating() {
    let _overlay = OVERLAY.lock().unwrap_or_else(|e| e.into_inner());
    let lengths = [3, 250, 257, 300, 5000];
    for (shown, again) in Shown::EACH
        .into_iter()
        .flat_map(|w| [false, true].map(|again| (w, again)))
    {
        let named = |index: u64| {
            let mut packet = packet(index);
            for meta in packet.result.frames[0].metadata.iter_mut() {
                // Another one first each time, and some left out.
                let block = index * FRAME / 1536;
                let mut events: Vec<REvent> = meta.events.drain(..).collect();
                events.rotate_left(block as usize % OBJECTS as usize);
                events.truncate(OBJECTS as usize - (block % 4) as usize);
                meta.events = events.into();
                if again || index < 200 {
                    let names = (0..OBJECTS).map(|id| RNameUpdate {
                        id,
                        name: "n".repeat(lengths[id as usize % lengths.len()]).into(),
                    });
                    meta.name_updates = names.collect();
                }
            }
            packet
        };
        for as_is in [true, false] {
            let shows = show(shown, as_is, named);
            assert!(shows.own > 300, "{shows:?}");
            assert_eq!(shows.added > 50, !as_is, "{shows:?}");
            let allocating = shows.own_allocating + shows.added_allocating;
            assert!(
                allocating <= shown.late(),
                "{shown:?}, named again {again}, as it is {as_is}: {shows:?}"
            );
        }
    }
}

/// Pseudo-random numbers below `most`.
fn below(seed: &mut u64, most: u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    (*seed >> 11) % most.max(1)
}

/// The packets of a stream that does what none should, a way for so many
/// packets and then another: frames without samples, or of any length, and any
/// number of them in a packet; objects that change at every payload, more of
/// them than can be followed, stated twice, or not declared; payloads dated far
/// ahead, or going back; any number of gains, and segments that start again.
fn odd_stream(mut seed: u64, packets: usize) -> Vec<Vec<RDecodedFrame>> {
    let mut at = 0;
    let mut stream = Vec::new();
    while stream.len() < packets {
        let mut pick = |most: u64| below(&mut seed, most);
        let samples = [0, 0, 1, 40, 480, 1536][pick(6) as usize];
        let frames = [1, 1, 1, 3, 40][pick(5) as usize];
        let payloads = [1, 1, 1, 2, 10, 20][pick(6) as usize];
        let ahead = [1, 1, samples, 240, 40_000, 60_000][pick(6) as usize];
        let ids = pick(6);
        let declares = pick(4);
        let gains = [0, 0, 1, 1, 200][pick(5) as usize];
        let (sparse, segments) = (pick(3) == 0, pick(8) == 0);
        for _ in 0..40 + pick(120) {
            let packet = (0..frames).map(|_| {
                let start = at;
                at += samples;
                let mut metadata = Vec::new();
                for _ in 0..payloads {
                    // (Most frames state something, or few do.)
                    if sparse && below(&mut seed, 8) > 0 {
                        continue;
                    }
                    let mut pick = |most: u64| below(&mut seed, most);
                    let one = pick(1000) as u32;
                    let ids: Vec<u32> = match ids {
                        // The same ones, or one of them comes and goes.
                        0 | 1 => (0..8).collect(),
                        2 => (0..8).map(|id| id + 8 * (one % 2) * (id / 7)).collect(),
                        // New ones each time, too many, and some twice.
                        3 => (0..8).map(|id| id + 8 * one).collect(),
                        4 => (0..200 + 100 * (one % 2)).collect(),
                        _ => (0..8).map(|id| (id * one) % 5).collect(),
                    };
                    let date = pick(ahead);
                    let together = pick(8) > 0;
                    let block = (at / 1536) as f64 * 0.032;
                    let events = ids.iter().map(|&id| REvent {
                        id,
                        sample_pos: start + if together { date } else { pick(ahead) },
                        has_pos: together || pick(4) > 0,
                        pos: position(id % 16, block),
                        gain_db: -((one % 20) as i8),
                        size: [0.0; 3],
                        ramp_duration: 1536,
                    });
                    let events: Vec<_> = events.collect();
                    let mut declared: Vec<u32> = ids;
                    declared.sort_unstable();
                    declared.dedup();
                    // Never, or each time, all of them or all but one.
                    declared.truncate(match declares {
                        0 => 0,
                        1 => declared.len() - 1,
                        _ => declared.len(),
                    });
                    metadata.push(RMetadataFrame {
                        events: events.into(),
                        object_channels: declared
                            .iter()
                            .zip(1..)
                            .map(|(&id, channel)| RObjectChannel { id, channel })
                            .collect(),
                        channel_gains: (0..gains)
                            .map(|_| RChannelGain {
                                channel: 0,
                                gain_db: -((one % 30) as i8),
                            })
                            .collect(),
                        name_updates: RVec::new(),
                        sample_pos: start,
                        ramp_duration: 1536,
                    });
                }
                let mut frame = frame(0, samples, 0);
                frame.metadata = metadata.into();
                frame.is_new_segment = segments && below(&mut seed, 4) == 0;
                frame
            });
            stream.push(packet.collect());
        }
    }
    stream
}

/// Whatever a stream does, the memory kept for it has a fixed bound, and
/// once it has done all it does twice, playing it again while the objects are
/// shown allocates exactly what it does without the curves.
#[test]
fn an_odd_stream_makes_nothing_grow_and_allocates_nothing_more() {
    let _overlay = OVERLAY.lock().unwrap_or_else(|e| e.into_inner());
    let mut added = 0;
    for seed in 1..=SEEDS {
        let play = || odd_stream(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), 800);
        let mut allocated = [0, 0];
        for on in [false, true] {
            let mut renderer = renderer();
            let mut pipeline = FramePipeline::new(RCoordinateFormat::Cartesian);
            let mut curves = ObjectCurves::default();
            let mut held: VecDeque<(DecodedPacket, usize)> = VecDeque::new();
            let (mut behind, mut at) = (0, 0);
            // The clock goes on from one time to the next.
            let first = play();
            let once = first.len();
            let samples = first.iter().flatten().map(|f| u64::from(f.sample_count));
            let length: u64 = samples.sum();
            for (index, mut frames) in first.into_iter().chain(play()).chain(play()).enumerate() {
                let times = (index / once) as u64;
                for frame in &mut frames {
                    for meta in frame.metadata.iter_mut() {
                        let more = times * length;
                        meta.sample_pos += more;
                        meta.events.iter_mut().for_each(|e| e.sample_pos += more);
                    }
                }
                let stated = frames.iter().map(|frame| frame.metadata.len()).sum();
                let mut packet = packet_of(frame(0, 0, 0));
                packet.result.frames = frames.into();
                let samples = |packet: &DecodedPacket| -> u64 {
                    let frames = packet.result.frames.iter();
                    frames.map(|frame| u64::from(frame.sample_count)).sum()
                };
                ALLOCATIONS.set(Some(0));
                if on {
                    curves.note(&packet);
                }
                let mut counted = ALLOCATIONS.replace(None).unwrap();
                behind += samples(&packet);
                held.push_back((packet, stated));
                // Half a second behind; the option is turned off now and then.
                let stops = index % once % 300 == 299;
                while let Some((packet, _)) = held.front() {
                    let own = samples(packet);
                    if !stops && own > 0 && behind - own < 24_000 && held.len() <= 1024 {
                        break;
                    }
                    let (mut packet, stated) = held.pop_front().unwrap();
                    behind -= own;
                    let mut played = 0;
                    if on && stops {
                        ALLOCATIONS.set(Some(0));
                        let _ = curves.stop(&mut packet, &pipeline.stream.object_channels);
                        counted += ALLOCATIONS.replace(None).unwrap();
                    }
                    for frame in packet.result.frames.iter_mut() {
                        if frame.is_new_segment {
                            pipeline.stream.begin_segment(&renderer, None);
                        }
                        // Drawn, as a player does: it is only fed while it is.
                        orender_engine::overlay::build_ass(640, 360);
                        ALLOCATIONS.set(Some(0));
                        if on && !stops {
                            curves.release(frame, &pipeline.stream.object_channels);
                        }
                        let result = pipeline.prepare(frame, at, Some(&mut renderer), None);
                        pipeline.stream.frame_events.clear();
                        played += frame.metadata.len();
                        if on && !stops {
                            curves.recycle(frame);
                        }
                        counted += ALLOCATIONS.replace(None).unwrap();
                        result.unwrap();
                        at += u64::from(frame.sample_count);
                    }
                    added += played.saturating_sub(stated);
                }
                if times == 2 {
                    allocated[usize::from(on)] += counted;
                }
                if stops {
                    curves.clear();
                }
                for (what, kept, most) in curves.kept() {
                    assert!(kept <= most, "stream {seed}: {kept} {what}, not {most}");
                }
            }
        }
        let [off, on] = allocated;
        assert_eq!(on, off, "stream {seed}: with the curves, and without");
    }
    assert!(added > 300, "{added} updates added");
}

const SEEDS: u64 = 8;

/// A bridge that finds some [`frame`]s in each packet.
struct Frames {
    a_packet: u64,
    samples: u64,
    gains: Gains,
    /// Those found so far.
    index: u64,
}

impl FormatBridge for Frames {
    fn push_packet(&mut self, _: RSlice<'_, u8>, _: RInputTransport, _: u8) -> RPushResult {
        let frames = (0..self.a_packet).map(|_| {
            // (One that moves: most of its updates are in frames that state
            // nothing.)
            let mut frame = frame(self.index * self.samples, self.samples, 1);
            self.gains.state(self.index, &mut frame);
            // Only the fixed channel makes a sound.
            frame.channel_labels[0] = RChannelLabel::L;
            let channels = OBJECTS as usize + 1;
            let mut pcm = vec![0; self.samples as usize * channels];
            for (at, sample) in pcm.iter_mut().step_by(channels).enumerate() {
                *sample = ((at as i32 % 97) - 48) << 14;
            }
            frame.pcm = pcm.into();
            self.index += 1;
            frame
        });
        RPushResult {
            frames: frames.collect(),
            error_message: RString::new(),
            did_reset: false,
        }
    }
    fn reset(&mut self) {}
    fn is_ready(&self) -> bool {
        true
    }
    fn has_objects(&self) -> bool {
        true
    }
    fn configure(&mut self, _: RStr<'_>, _: RStr<'_>) -> bool {
        true
    }
    fn coordinate_format(&self) -> RCoordinateFormat {
        RCoordinateFormat::Cartesian
    }
    fn vbap_cartesian_defaults(&self) -> RVbapCartesianDefaults {
        DEFAULTS
    }
    fn preferred_vbap_table_mode(&self) -> RVbapTableMode {
        RVbapTableMode::Cartesian
    }
    fn supported_drc_modes(&self) -> RVec<RString> {
        RVec::new()
    }
    fn set_drc_mode(&mut self, _: RStr<'_>) -> bool {
        false
    }
    fn fixed_channel_poses(&self) -> RVec<RChannelPose> {
        RVec::new()
    }
    fn source_label(&self) -> RString {
        RString::new()
    }
}

extern "C" fn new_bridge(_: bool) -> FormatBridgeBox {
    unreachable!()
}
extern "C" fn log_sink(_: usize) {}
extern "C" fn source_families() -> RVec<RSourceFamily> {
    RVec::new()
}
extern "C" fn probe(data: RSlice<'_, u8>, _: RInputTransport, _: u8) -> RProbe {
    RProbe::none(data.len() as u32)
}
extern "C" fn input_codecs() -> RVec<RString> {
    RVec::new()
}

/// What the engine allocates over the last packets of a stream, with `a_packet`
/// frames of so many `samples` in each, the option `on` or off.
fn allocated(a_packet: u64, samples: u64, gains: Gains, on: bool) -> u64 {
    let (mut engine, control) = engine(a_packet, samples, gains);
    control.live.write().options.object_curves = on;
    let mut allocated = 0;
    // Twenty seconds, the second ten once it has all it has to make room for.
    let packets = 960_000 / (samples * a_packet);
    for index in 0..packets {
        ALLOCATIONS.set(Some(0));
        let blocks = engine.process_raw(&[0]).unwrap();
        engine.recycle(blocks);
        let allocations = ALLOCATIONS.replace(None).unwrap();
        if index >= packets / 2 {
            allocated += allocations;
        }
    }
    assert_eq!(control.object_curves_state().as_str() == "active", on);
    allocated
}

/// An engine that plays such a stream, to a host that lets it read ahead.
fn engine(
    a_packet: u64,
    samples: u64,
    gains: Gains,
) -> (Engine, Arc<renderer::live_params::RendererControl>) {
    let lib = BridgeLib {
        new_bridge,
        set_host_log_sink: log_sink,
        source_families,
        probe,
        input_codecs,
    }
    .leak_into_prefix();
    let frames = Frames {
        a_packet,
        samples,
        gains,
        index: 0,
    };
    let bridge = FormatBridge_TO::from_value(frames, TD_Opaque);
    let renderer = renderer();
    let control = renderer.renderer_control();
    let mut engine = Engine::new(
        LoadedBridge {
            libs: BridgeLibs::single(lib),
            bridge: BridgeSet::single(bridge),
            log_level: LogLevelSync::new(),
        },
        renderer,
        48_000,
    );
    engine.set_look_ahead_mode(LookAheadMode::Live);
    (engine, control)
}

/// Nor does it with many frames in a packet, as the decoder finds them in a
/// chunk of a file, nor however the gains are stated: the engine allocates what
/// it does without the option.
#[test]
fn an_engine_that_redraws_allocates_no_more_than_one_that_does_not() {
    let _overlay = OVERLAY.lock().unwrap_or_else(|e| e.into_inner());
    let apart = Gains::ALL.map(|gains| (1, 480, gains));
    let lengths = [1, 384].map(|a_packet| (a_packet, 40, Gains::WithTheObjects));
    for (a_packet, samples, gains) in apart.into_iter().chain(lengths) {
        let [off, on] = [false, true].map(|on| allocated(a_packet, samples, gains, on));
        assert_eq!(
            on, off,
            "{a_packet} frames of {samples} a packet, {gains:?}"
        );
    }
}

/// The fixed channels are heard as without the option, bit for bit, however
/// their gains are stated, and where it is turned on and off.
#[test]
fn a_fixed_channel_is_heard_as_without_the_curves() {
    let _overlay = OVERLAY.lock().unwrap_or_else(|e| e.into_inner());
    for gains in Gains::ALL {
        for samples in [480, 1536, 4096] {
            let play = |on: &dyn Fn(u64) -> bool| {
                let (mut engine, control) = engine(1, samples, gains);
                let mut heard = Vec::new();
                let mut active = false;
                for index in 0..480_000 / samples {
                    control.live.write().options.object_curves = on(index);
                    for block in engine.process_raw(&[0]).unwrap() {
                        heard.extend_from_slice(&block.samples);
                    }
                    active |= control.object_curves_state().as_str() == "active";
                }
                loop {
                    let blocks = engine.drain().unwrap();
                    if blocks.is_empty() {
                        return (heard, active);
                    }
                    for block in blocks {
                        heard.extend_from_slice(&block.samples);
                    }
                }
            };
            let (off, _) = play(&|_| false);
            assert!(off.iter().any(|&sample| sample.abs() > 0.01));
            // (Turned off at one place after another in a movement.)
            let third = 160_000 / samples;
            for from in [u64::MAX, third, third + 1, third + 2, third + 7] {
                let (on, active) = play(&|index| index < from || index > 2 * from);
                assert!(active, "{gains:?}, frames of {samples}, off at {from}");
                assert!(on == off, "{gains:?}, frames of {samples}, off at {from}");
            }
        }
    }
}
