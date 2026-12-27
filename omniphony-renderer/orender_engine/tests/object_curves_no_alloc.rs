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

/// A packet of one [`frame`].
fn packet(index: u64) -> DecodedPacket {
    DecodedPacket {
        result: RPushResult {
            frames: vec![frame(index * FRAME, FRAME, OBJECTS)].into(),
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
        let mut packet = packet(0);
        let mut frame = frame(index * LONG, LONG, OBJECTS);
        for meta in frame.metadata.iter_mut().filter(|_| index > 0) {
            let left_out = index as usize % OBJECTS as usize;
            let mut events = std::mem::take(&mut meta.events).into_vec();
            events.remove(left_out);
            events.shrink_to_fit();
            meta.events = events.into();
        }
        packet.result.frames[0] = frame;
        packet
    }));
}

/// Play `stream`, 50 packets behind, and count.
fn redraw(stream: &mut dyn Iterator<Item = DecodedPacket>) {
    let mut curves = ObjectCurves::default();
    let mut held: VecDeque<DecodedPacket> = VecDeque::with_capacity(64);
    let (mut stated, mut played) = (0, 0);
    let mut most = 0;
    for (index, packet) in stream.enumerate() {
        // Ten seconds to have seen all it has to make room for.
        let warm = index >= 1000;
        let states = packet.result.frames[0].metadata.len();
        ALLOCATIONS.set(Some(0));
        curves.note(&packet);
        held.push_back(packet);
        let due = (held.len() > 50).then(|| held.pop_front().unwrap());
        let mut done = due.map(|mut packet| {
            curves.release(&mut packet.result.frames[0]);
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
        }
    }
    assert!(played > stated + 500, "{played} updates for {stated}");
    assert_eq!(most, 0);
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
    let _overlay = OVERLAY.lock().unwrap_or_else(|e| e.into_inner());
    for shown in [Shown::ToNobody, Shown::ToAnOscClient, Shown::OnTheOverlay] {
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
            curves.release(&mut packet.result.frames[0]);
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
            curves.recycle(&mut packet.result.frames[0]);
        }
        assert!(added > 50, "{added} frames with an update added");
        // The thread that sends to the client hands each list back once it has
        // sent it: one more is made the first times it is not back yet.
        let late = if osc.is_some() { 3 } else { 0 };
        assert!(allocating <= late, "{shown:?}: {allocating} of {added}");
    }
}

/// A bridge that finds `.0` [`frame`]s of 40 samples in each packet.
struct ShortFrames(u64, u64);

impl FormatBridge for ShortFrames {
    fn push_packet(&mut self, _: RSlice<'_, u8>, _: RInputTransport, _: u8) -> RPushResult {
        let frames = (0..self.0).map(|_| {
            // (One that moves: most of its updates are in frames that state
            // nothing.)
            let mut frame = frame(self.1, 40, 1);
            frame.pcm = vec![0; 40 * (OBJECTS as usize + 1)].into();
            self.1 += 40;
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
    FormatBridge_TO::from_value(ShortFrames(1, 0), TD_Opaque)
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

/// What the engine allocates over the last packets of a stream whose packets
/// hold `frames` short frames, the option `on` or off.
fn allocated(frames: u64, on: bool) -> u64 {
    let lib = BridgeLib {
        new_bridge,
        set_host_log_sink: log_sink,
        source_families,
        probe,
        input_codecs,
    }
    .leak_into_prefix();
    let bridge = FormatBridge_TO::from_value(ShortFrames(frames, 0), TD_Opaque);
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
    control.live.write().options.object_curves = on;
    let mut allocated = 0;
    // Twenty seconds, the second ten once it has all it has to make room for.
    let packets = 24_000 / frames;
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

/// Nor does it with many frames in a packet, as the decoder finds them in a
/// chunk of a file: the engine allocates what it does without the option.
#[test]
fn a_packet_of_many_frames_is_redrawn_without_allocating() {
    let _overlay = OVERLAY.lock().unwrap_or_else(|e| e.into_inner());
    for frames in [1, 384] {
        let (off, on) = (allocated(frames, false), allocated(frames, true));
        assert_eq!(on, off, "{frames} frames a packet");
    }
}
