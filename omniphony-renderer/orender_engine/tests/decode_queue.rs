//! The decode thread's queue, with a bridge scripted in-process: how much audio
//! it holds, what a drain hands back per call, and where the bridge's
//! declaration is read after a seek. Needs no bridge library or sample, unlike
//! `decode_thread.rs`.

use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use abi_stable::std_types::{ROption, RSlice, RStr, RString, RVec};
use abi_stable::{prefix_type::PrefixTypeTrait, sabi_trait::prelude::TD_Opaque};
use bridge_api::*;
use orender_engine::bridge_loader::LoadedBridge;
use orender_engine::decode_step::LogLevelSync;
use orender_engine::renderer_build::{HostBuildOptions, build_spatial_renderer};
use orender_engine::{DecodeThreadMode, Engine, LookAheadMode, RenderedAudio};
use renderer::live_params::{RampMode, RendererControl};
use renderer::speaker_layout::SpeakerLayout;

/// A packet is `[frames lo, frames hi, decode ms]`: one stereo frame of that
/// many samples at 48 kHz (none for 0), after sleeping that long, so a test
/// can make decoding the slower half.
fn packet(frames: u16, decode_ms: u8) -> [u8; 3] {
    let [lo, hi] = frames.to_le_bytes();
    [lo, hi, decode_ms]
}

/// [`packet`] with its layout (`0`: stereo, `1`: L R C, `3`: an L R bed and
/// two objects, left and right) and, with `restart`,
/// a second frame of it that starts a segment.
fn packet_in(frames: u16, layout: u8, restart: bool) -> [u8; 5] {
    let [lo, hi, ms] = packet(frames, 0);
    [lo, hi, ms, layout, u8::from(restart)]
}

/// [`packet_in`] with two objects, the left one `step` steps of a delivery
/// payload's grid to the right of the middle, reached over the packet.
fn object_packet(frames: u16, step: i8) -> [u8; 6] {
    let [lo, hi, ms] = packet(frames, 0);
    [lo, hi, ms, 3, 0, step as u8]
}

/// [`packet_in`] that the bridge decodes but reports an error for.
fn failing_packet_in(frames: u16, layout: u8) -> [u8; 5] {
    let [lo, hi, ms] = packet(frames, 0);
    [lo, hi, ms, layout, 2]
}

/// [`packet_in`] on which the bridge reports that it started over (a stream
/// lost and found again).
fn resync_packet_in(frames: u16, layout: u8) -> [u8; 5] {
    let [lo, hi, ms] = packet(frames, 0);
    [lo, hi, ms, layout, 4]
}

/// A packet that the bridge fails on and starts over after.
fn lost_packet() -> [u8; 5] {
    [0, 0, 0, 3, 12]
}

/// A packet whose frame has metadata and no sample.
fn sampleless_packet(layout: u8) -> [u8; 5] {
    [0, 0, 0, layout, 5]
}

/// A packet whose frame the bridge holds back until the input ends.
fn held_packet(frames: u16) -> [u8; 5] {
    let [lo, hi, ms] = packet(frames, 0);
    [lo, hi, ms, 0, 3]
}

/// A packet with the objects that states nothing of them; before that, with
/// `muted`, a frame without samples silences those whose bit is set.
fn unstated_packet(frames: u16, muted: u8) -> [u8; 6] {
    let [lo, hi, ms] = packet(frames, 0);
    [lo, hi, ms, 3, 8, muted]
}

/// [`object_packet`] that states no rate, or says it is at 96 kHz.
fn object_packet_at(frames: u16, step: i8, rate: u32) -> [u8; 6] {
    let mut packet = object_packet(frames, step);
    packet[4] = match rate {
        0 => 9,
        96_000 => 10,
        _ => 0,
    };
    packet
}

/// A packet with the objects that states nothing of them, nor a rate.
fn bare_packet(frames: u16) -> [u8; 6] {
    let [lo, hi, ms] = packet(frames, 0);
    [lo, hi, ms, 3, 11, 0]
}

struct ScriptedBridge {
    /// Packets of [`held_packet`], one given back per empty packet.
    held: std::collections::VecDeque<Vec<u8>>,
    /// The name of the thread each read of the declaration came from.
    declaration_reads: Arc<Mutex<Vec<String>>>,
    /// Channel labels of the last frame decoded.
    labels: Vec<RChannelLabel>,
    /// What the positions it states are.
    format: RCoordinateFormat,
}

impl FormatBridge for ScriptedBridge {
    fn push_packet(&mut self, data: RSlice<'_, u8>, _: RInputTransport, _: u8) -> RPushResult {
        use RChannelLabel::{C, L, Object, R};
        let released = match data.get(4) {
            _ if data.is_empty() => self.held.pop_front(),
            Some(3) => {
                self.held.push_back(data[..4].to_vec());
                None
            }
            Some(7) => {
                self.held.push_back(failing_packet_in(40, 0).to_vec());
                None
            }
            Some(6) => {
                self.held.push_back(sampleless_packet(data[3]).to_vec());
                None
            }
            _ => Some(data.to_vec()),
        };
        let Some(data) = released else {
            return RPushResult {
                frames: RVec::new(),
                error_message: RString::new(),
                did_reset: false,
            };
        };
        std::thread::sleep(Duration::from_millis(u64::from(data[2])));
        let frames = u16::from_le_bytes([data[0], data[1]]) as u32;
        self.labels = match data.get(3) {
            Some(1) => vec![L, R, C],
            Some(3) => vec![L, R, Object, Object],
            _ => vec![L, R],
        };
        // The objects' positions, as an object format's metadata carries
        // them: object 0 hard left, object 1 hard right (ADM cartesian).
        let has_objects = self.labels.contains(&Object);
        let metadata = || -> RVec<RMetadataFrame> {
            if !has_objects || matches!(data.get(4), Some(8 | 11)) {
                return RVec::new();
            }
            let step = data.get(5).map(|&step| f64::from(step as i8));
            let ramp_duration = if step.is_some() { frames } else { 0 };
            let event = |id: u32, x: f64| REvent {
                id,
                sample_pos: 0,
                has_pos: true,
                pos: [x, 1.0, 0.0],
                gain_db: 0,
                size: [0.0; 3],
                ramp_duration,
            };
            let left = step.map_or(-1.0, |step| step * 2.0 / 62.0);
            RVec::from(vec![RMetadataFrame {
                events: RVec::from(vec![event(0, left), event(1, 1.0)]),
                object_channels: RVec::from(vec![
                    RObjectChannel { id: 0, channel: 2 },
                    RObjectChannel { id: 1, channel: 3 },
                ]),
                channel_gains: RVec::new(),
                name_updates: RVec::new(),
                sample_pos: 0,
                ramp_duration,
            }])
        };
        let restart = data.get(4) == Some(&1);
        let channels = self.labels.len() as u32;
        let frame = |is_new_segment| RDecodedFrame {
            sampling_frequency: match data.get(4) {
                Some(9 | 11) => 0,
                Some(10) => 96_000,
                _ => 48_000,
            },
            sample_count: frames,
            channel_count: channels,
            // With objects, only the objects carry signal: what comes out is
            // theirs, not the bed's.
            pcm: (0..frames)
                .flat_map(|_| self.labels.iter())
                .map(|&label| {
                    if has_objects && label != Object {
                        0
                    } else {
                        1_000_000
                    }
                })
                .collect(),
            channel_labels: self.labels.iter().copied().collect(),
            metadata: metadata(),
            drc_gain: 1.0,
            drc_ramp_duration: 0,
            dialogue_level: ROption::RNone,
            is_new_segment,
        };
        let mut out = Vec::new();
        if let (Some(8), Some(&muted @ 1..)) = (data.get(4), data.get(5)) {
            let silenced = (0..2).filter(|id| muted >> id & 1 == 1);
            let events = silenced.map(|id| REvent {
                id,
                sample_pos: 0,
                has_pos: false,
                pos: [0.0; 3],
                gain_db: i8::MIN,
                size: [0.0; 3],
                ramp_duration: 0,
            });
            let meta = RMetadataFrame {
                events: events.collect(),
                object_channels: RVec::new(),
                channel_gains: RVec::new(),
                name_updates: RVec::new(),
                sample_pos: 0,
                ramp_duration: 0,
            };
            out.push(RDecodedFrame {
                sample_count: 0,
                pcm: RVec::new(),
                metadata: vec![meta].into(),
                ..frame(false)
            });
        }
        if frames > 0 || data.get(4) == Some(&5) {
            out.push(frame(false));
            if restart {
                out.push(frame(true));
            }
        }
        RPushResult {
            frames: RVec::from(out),
            error_message: RString::from(if matches!(data.get(4), Some(2 | 12)) {
                "scripted error"
            } else {
                ""
            }),
            did_reset: matches!(data.get(4), Some(4 | 12)),
        }
    }
    fn reset(&mut self) {}
    fn is_ready(&self) -> bool {
        true
    }
    fn has_objects(&self) -> bool {
        self.labels.contains(&RChannelLabel::Object)
    }
    fn configure(&mut self, _: RStr<'_>, _: RStr<'_>) -> bool {
        true
    }
    fn coordinate_format(&self) -> RCoordinateFormat {
        self.format
    }
    fn vbap_cartesian_defaults(&self) -> RVbapCartesianDefaults {
        RVbapCartesianDefaults {
            x_size: 3,
            y_size: 3,
            z_size: 3,
            z_neg_size: 0,
            allow_negative_z: false,
        }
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
        let thread = std::thread::current();
        self.declaration_reads
            .lock()
            .unwrap()
            .push(thread.name().unwrap_or_default().to_owned());
        RVec::new()
    }
    fn source_label(&self) -> RString {
        RString::from(format!("{} channels", self.labels.len()))
    }
}

extern "C" fn new_bridge(_: bool) -> FormatBridgeBox {
    FormatBridge_TO::from_value(
        ScriptedBridge {
            held: Default::default(),
            declaration_reads: Arc::default(),
            labels: Vec::new(),
            format: RCoordinateFormat::Cartesian,
        },
        TD_Opaque,
    )
}
extern "C" fn log_sink(_: usize) {}

extern "C" fn source_families() -> RVec<bridge_api::RSourceFamily> {
    RVec::new()
}

/// An engine on a [`ScriptedBridge`] with the decode thread on, and the log of
/// the bridge's declaration reads.
fn engine() -> (Engine, Arc<Mutex<Vec<String>>>) {
    let (mut engine, reads, _) = engine_with_control();
    engine.set_decode_thread(true).unwrap();
    (engine, reads)
}

/// An engine on a [`ScriptedBridge`], decode thread off, with its live
/// parameters' control.
fn engine_with_control() -> (Engine, Arc<Mutex<Vec<String>>>, Arc<RendererControl>) {
    engine_on(RCoordinateFormat::Cartesian)
}

/// [`engine_with_control`] on a bridge whose positions are in `format`.
fn engine_on(format: RCoordinateFormat) -> (Engine, Arc<Mutex<Vec<String>>>, Arc<RendererControl>) {
    let declaration_reads = Arc::<Mutex<Vec<String>>>::default();
    let bridge = FormatBridge_TO::from_value(
        ScriptedBridge {
            held: Default::default(),
            declaration_reads: Arc::clone(&declaration_reads),
            labels: Vec::new(),
            format,
        },
        TD_Opaque,
    );
    let renderer = build_spatial_renderer(
        &HostBuildOptions::default(),
        SpeakerLayout::preset_stereo().unwrap(),
        48_000,
        bridge.vbap_cartesian_defaults(),
        bridge.preferred_vbap_table_mode(),
        None,
    )
    .unwrap();
    let control = renderer.renderer_control();
    let lib = BridgeLib {
        new_bridge,
        set_host_log_sink: log_sink,
        source_families,
        probe,
        input_codecs,
    }
    .leak_into_prefix();
    let engine = Engine::new(
        LoadedBridge {
            libs: orender_engine::bridge_loader::BridgeLibs::single(lib),
            bridge: orender_engine::bridge_set::BridgeSet::single(bridge),
            log_level: LogLevelSync::new(),
        },
        renderer,
        48_000,
    );
    (engine, declaration_reads, control)
}

fn frames(engine: &mut Engine, chunks: Vec<RenderedAudio>) -> usize {
    let frames = chunks.iter().map(|c| c.n_frames).sum();
    engine.recycle(chunks);
    frames
}

fn feed<const N: usize>(engine: &mut Engine, packets: impl IntoIterator<Item = [u8; N]>) -> usize {
    packets
        .into_iter()
        .map(|p| {
            let chunks = engine.process_raw(&p).unwrap();
            frames(engine, chunks)
        })
        .sum()
}

/// What each finish call returned, until one returned nothing.
fn finish(engine: &mut Engine) -> Vec<usize> {
    let mut calls = Vec::new();
    loop {
        let chunks = engine.finish().unwrap();
        match frames(engine, chunks) {
            0 => return calls,
            n => calls.push(n),
        }
    }
}

/// What each drain call returned, until one returned nothing.
fn drain(engine: &mut Engine) -> Vec<usize> {
    let mut calls = Vec::new();
    loop {
        let chunks = engine.drain().unwrap();
        match frames(engine, chunks) {
            0 => return calls,
            n => calls.push(n),
        }
    }
}

/// Decoding slower than the host feeds fills the queue up to its limit, and
/// the limit is about 30 ms of audio whatever the codec's packet length -
/// never fewer than one packet, never more than 32.
#[test]
fn the_queue_holds_about_30_ms_whatever_the_packet_length() {
    // An E-AC-3 syncframe, a DTS core frame, a TrueHD access unit.
    for (length, held) in [(1536u16, 1usize), (512, 3), (40, 32)] {
        let (mut engine, _) = engine();
        let fed = feed(&mut engine, (0..60).map(|_| packet(length, 5)));
        let drained = drain(&mut engine);
        assert_eq!(
            drained,
            vec![usize::from(length); held],
            "{length}-sample packets: one packet per drain call, {held} of them"
        );
        assert_eq!(
            fed + drained.iter().sum::<usize>(),
            60 * usize::from(length)
        );
    }
}

/// Once packets get longer the limit comes down, and the queue with it: a
/// call past the limit returns one more packet while one is ready.
#[test]
fn the_queue_shrinks_when_packets_get_longer() {
    let (mut engine, _) = engine();
    let short = feed(&mut engine, (0..40).map(|_| packet(40, 5)));
    let long = feed(&mut engine, (0..300).map(|_| packet(1536, 0)));
    let drained = drain(&mut engine);
    assert_eq!(drained, vec![1536], "the queue still holds {drained:?}");
    assert_eq!(
        short + long + drained.iter().sum::<usize>(),
        40 * 40 + 300 * 1536
    );
}

/// A drain call skips packets that decode to nothing, so 0 frames means the
/// queue is empty, not that one packet was: here one is queued ahead of the
/// last packet with audio.
#[test]
fn a_drain_returns_nothing_only_when_nothing_is_left() {
    let (mut engine, _) = engine();
    let fed = feed(
        &mut engine,
        (0..60).flat_map(|_| [packet(0, 5), packet(1536, 5)]),
    );
    let drained = drain(&mut engine);
    assert!(!drained.is_empty());
    assert!(drained.iter().all(|&n| n == 1536), "{drained:?}");
    assert_eq!(fed + drained.iter().sum::<usize>(), 60 * 1536);
    assert!(
        drain(&mut engine).is_empty(),
        "a second drain returns nothing"
    );
}

/// The bridge is told that its raw input ended, after the last packet, and what
/// it held back is played: one packet of it per call. A drain tells it nothing.
#[test]
fn a_finish_gives_what_the_bridge_held_back() {
    for threaded in [false, true] {
        let (mut engine, _, _) = engine_with_control();
        engine.set_decode_thread(threaded).unwrap();
        // More input may follow, and end in turn.
        for _ in 0..2 {
            let fed = feed(
                &mut engine,
                [packet_in(512, 0, false), held_packet(100), held_packet(200)],
            );
            let drained: usize = drain(&mut engine).iter().sum();
            assert_eq!(fed + drained, 512, "{threaded}");
            assert_eq!(finish(&mut engine), [100, 200], "{threaded}");
            assert!(finish(&mut engine).is_empty());
        }
        // A frame of metadata alone is not the end of it.
        feed(
            &mut engine,
            [
                held_packet(100),
                [0, 0, 0, 0, 6],
                [0, 0, 0, 0, 6],
                held_packet(200),
            ],
        );
        assert_eq!(finish(&mut engine), [100, 200], "{threaded}");
        // Without a drain first, what is in flight comes before.
        let fed = feed(&mut engine, [packet_in(512, 0, false), held_packet(100)]);
        let finished = finish(&mut engine);
        assert_eq!(fed + finished.iter().sum::<usize>(), 612, "{threaded}");
        assert_eq!(finished.last(), Some(&100), "{threaded}");
        // A seek is no end, and a burst has none.
        feed(&mut engine, [held_packet(100)]);
        engine.reset();
        assert!(finish(&mut engine).is_empty());
        engine
            .process(&packet(0, 0), RInputTransport::Iec61937, 1)
            .unwrap();
        assert!(finish(&mut engine).is_empty());
    }
}

/// A drain call with too small a buffer keeps that audio for its retry, and
/// input is refused until the retry has collected it - also through the
/// bounded-buffer call, which must not take it for a packet's held audio.
#[test]
fn a_short_drain_buffer_keeps_the_audio_for_its_retry() {
    let (mut engine, _) = engine();
    let fed = feed(&mut engine, (0..10).map(|_| packet(512, 5)));
    assert!(engine.drain_with_capacity(16).unwrap().is_none());
    assert!(engine.process_raw(&packet(512, 0)).is_err());
    assert!(
        engine
            .process_raw_within(&packet(512, 0), usize::MAX)
            .is_err()
    );
    let chunks = engine
        .drain_with_capacity(usize::MAX)
        .unwrap()
        .expect("an unbounded buffer always fits");
    let first = frames(&mut engine, chunks);
    assert_eq!(first, 512, "the held packet comes back whole");
    let rest: usize = drain(&mut engine).iter().sum();
    assert_eq!(fed + first + rest, 10 * 512, "nothing lost, nothing twice");
}

/// After a seek whose first packet decodes to nothing, the declaration still
/// comes with the first frames, read on the decode thread under the decode's
/// lock - not live from the engine's thread, which would wait for a decode.
#[test]
fn after_a_seek_the_declaration_is_read_with_the_packet() {
    let (mut engine, reads) = engine();
    feed(&mut engine, (0..4).map(|_| packet(1536, 0)));
    drain(&mut engine);
    engine.reset();
    feed(
        &mut engine,
        std::iter::once(packet(0, 0)).chain((0..4).map(|_| packet(1536, 0))),
    );
    drain(&mut engine);
    let reads = reads.lock().unwrap();
    assert!(
        reads.len() >= 2,
        "read before and after the seek: {reads:?}"
    );
    assert!(
        reads.iter().all(|t| t == "orender-decode"),
        "read off the decode thread: {reads:?}"
    );
}

/// The bridge's declaration goes with the frames it was read for: after each
/// call, the engine names the format of the last audio it handed back, not
/// the one of the packet the decode thread has reached. A segment start keeps
/// it (the bridge declares it again with that frame), where the engine used to
/// clear it and read the bridge live, ahead of the audio.
#[test]
fn the_declaration_follows_the_audio_handed_back() {
    // Packet i is 40 samples; layouts change every 5 packets, and the first
    // packet of each run has a second frame that starts a segment.
    let layout = |i: usize| ((i / 5) % 2) as u8;
    let label = |layout: u8| {
        if layout == 0 {
            "2 channels"
        } else {
            "3 channels"
        }
    };
    // Where each packet's audio starts: a restart packet renders two frames.
    let packet_at = |sample_pos: u64| {
        (0..)
            .scan(0u64, |pos, p: usize| {
                let start = *pos;
                *pos += if p % 5 == 0 { 80 } else { 40 };
                Some((p, start))
            })
            .take_while(|&(_, start)| start <= sample_pos)
            .last()
            .unwrap()
            .0
    };
    for threaded in [false, true] {
        let (mut engine, _, _) = engine_with_control();
        engine.set_decode_thread(threaded).unwrap();
        let mut rendered = 0;
        let mut check = |engine: &mut Engine, chunks: Vec<RenderedAudio>| {
            if let Some(last) = chunks.last() {
                let p = packet_at(last.sample_pos);
                assert_eq!(
                    engine.source_label(),
                    label(layout(p)),
                    "threaded={threaded}: after packet {p}'s audio"
                );
            }
            rendered += frames(engine, chunks);
        };
        for i in 0..40 {
            let chunks = engine
                .process_raw(&packet_in(40, layout(i), i % 5 == 0))
                .unwrap();
            check(&mut engine, chunks);
        }
        // Whatever the thread still held: checked the same way, so a slow
        // machine that hands most of it back here tests just as much.
        loop {
            let chunks = engine.drain().unwrap();
            if chunks.is_empty() {
                break;
            }
            check(&mut engine, chunks);
        }
        assert_eq!(rendered, 48 * 40, "threaded={threaded}: every frame");
    }
}

/// A packet the bridge reports an error for is refused, but what the bridge
/// declared with it is kept: the frames after it have the same labels, so no
/// new declaration comes with them.
#[test]
fn a_failed_packets_declaration_is_not_lost() {
    for threaded in [false, true] {
        let (mut engine, _, _) = engine_with_control();
        engine.set_decode_thread(threaded).unwrap();
        feed(&mut engine, (0..4).map(|_| packet_in(40, 0, false)));
        drain(&mut engine);
        assert_eq!(engine.source_label(), "2 channels");
        match engine.process_raw(&failing_packet_in(40, 1)) {
            // Still on the thread: the drain passes over it.
            Ok(chunks) => {
                assert!(threaded && chunks.is_empty(), "the error reaches the host");
                assert!(drain(&mut engine).is_empty());
            }
            Err(e) => assert!(e.to_string().contains("scripted error"), "{e:#}"),
        }
        feed(&mut engine, (0..4).map(|_| packet_in(40, 1, false)));
        drain(&mut engine);
        assert_eq!(
            engine.source_label(),
            "3 channels",
            "threaded={threaded}: declared with the failed packet"
        );
    }
}

/// A bridge that fails on a packet and starts over has lost its objects as one
/// that starts over alone: none stays where it was, nor goes on along a
/// movement being redrawn.
#[test]
fn a_failed_packet_that_starts_over_lets_the_objects_go() {
    let after = |lost: Option<Vec<u8>>, curves: bool, threaded: bool| {
        let (mut engine, _, control) = engine_with_control();
        engine.set_decode_thread(threaded).unwrap();
        engine.set_look_ahead_mode(LookAheadMode::Live);
        control.live.write().options.object_curves = curves;
        let mut packets = walk()[..200].to_vec();
        packets.extend(lost);
        packets.extend(vec![unstated_packet(1536, 0).to_vec(); 60]);
        let blocks = play(&mut engine, &packets);
        let samples: Vec<_> = blocks.into_iter().map(|(at, _, out)| (at, out)).collect();
        assert_eq!(samples.len(), 260);
        samples
    };
    for (curves, threaded) in [(false, false), (false, true), (true, false), (true, true)] {
        let started_over = after(Some(resync_packet_in(0, 3).to_vec()), curves, threaded);
        assert!(started_over != after(None, curves, threaded));
        let failed = after(Some(lost_packet().to_vec()), curves, threaded);
        let differ = failed.iter().zip(&started_over).position(|(a, b)| a != b);
        assert_eq!(differ, None, "curves={curves}, threaded={threaded}");
    }
}

/// Each packet's audio carries the timestamp the host gave that packet, even
/// when it comes out several calls later: the first block of a packet has it,
/// and a packet of `n` samples starts `n` samples after the one before.
#[test]
fn a_packets_audio_carries_its_own_timestamp() {
    let (mut engine, _) = engine();
    let mut stamped = Vec::new();
    let mut collect = |engine: &mut Engine, chunks: Vec<RenderedAudio>| {
        for c in &chunks {
            if let Some(pts) = c.input_pts_us {
                stamped.push((pts, c.sample_pos));
            }
        }
        engine.recycle(chunks);
    };
    for i in 0..60i64 {
        engine.set_input_pts(Some(i * 1000));
        let chunks = engine.process_raw(&packet(40, 1)).unwrap();
        collect(&mut engine, chunks);
    }
    loop {
        let chunks = engine.drain().unwrap();
        if chunks.is_empty() {
            break;
        }
        collect(&mut engine, chunks);
    }
    assert_eq!(stamped.len(), 60, "one stamp per packet");
    for (pts, sample_pos) in stamped {
        assert_eq!(sample_pos, (pts / 1000) as u64 * 40, "packet {pts}");
    }
}

/// A block as the host gets it: its place, its timestamp, its samples.
type Stamped = (u64, Option<i64>, Vec<f32>);

fn stamped(engine: &mut Engine, chunks: Vec<RenderedAudio>, into: &mut Vec<Stamped>) {
    into.extend(
        chunks
            .iter()
            .map(|c| (c.sample_pos, c.input_pts_us, c.samples.clone())),
    );
    engine.recycle(chunks);
}

/// Feed `packets`, each with its index as its timestamp, then drain.
fn play(engine: &mut Engine, packets: &[Vec<u8>]) -> Vec<Stamped> {
    let mut out = play_on(engine, packets);
    loop {
        match engine.drain() {
            Ok(chunks) if chunks.is_empty() => return out,
            Ok(chunks) => stamped(engine, chunks, &mut out),
            Err(_) => {}
        }
    }
}

/// The look-ahead gives the host the same blocks, at the same places, with the
/// same timestamps and samples: through empty and failing packets, segment
/// starts, layout changes, a stream lost and found, and packets of any length.
#[test]
fn the_look_ahead_delays_the_audio_and_changes_none_of_it() {
    let packets: Vec<Vec<u8>> = (0..3000usize)
        .map(|i| match i % 97 {
            13 => packet(0, 0).to_vec(),
            29 => failing_packet_in(40, 1).to_vec(),
            31 => packet_in(1536, 0, false).to_vec(),
            47 => packet_in(40, 3, true).to_vec(),
            71 => resync_packet_in(40, 3).to_vec(),
            n => packet_in(40, if n < 47 { 0 } else { 3 }, false).to_vec(),
        })
        .collect();
    let (mut engine, _, _) = engine_with_control();
    let expected = play(&mut engine, &packets);
    assert!(expected.len() > 2900);
    for threaded in [false, true] {
        let (mut engine, _, _) = engine_with_control();
        engine.set_decode_thread(threaded).unwrap();
        engine.set_look_ahead(true);
        let out = play(&mut engine, &packets);
        assert_eq!(out.len(), expected.len(), "threaded={threaded}");
        assert!(out == expected, "threaded={threaded}");
        assert_eq!(engine.output_latency_samples(), 0);
    }
}

/// A packet's audio comes out once half a second of audio follows it, and one
/// packet's audio per call from then on.
#[test]
fn the_look_ahead_holds_half_a_second() {
    let (mut engine, _, _) = engine_with_control();
    engine.set_look_ahead(true);
    for i in 0..2000usize {
        let out = feed(&mut engine, [packet(40, 0)]);
        assert_eq!(out, if i < 600 { 0 } else { 40 }, "packet {i}");
    }
    assert_eq!(drain(&mut engine), [40; 600]);
}

/// Packets that get longer and shorter come back whole, in order, two per call
/// at most, through drains and seeks; what is held for the longer ones is
/// bounded all the same.
#[test]
fn packets_that_change_length_all_come_back() {
    for threaded in [false, true] {
        let (mut engine, _, _) = engine_with_control();
        engine.set_decode_thread(threaded).unwrap();
        engine.set_look_ahead(true);
        let mut random = 0x9E37_79B9_7F4A_7C15_u64;
        let mut below = |most: usize| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            (random >> 11) as usize % most
        };
        // The packets not back yet, and their audio.
        let mut waiting = std::collections::VecDeque::<(i64, usize)>::new();
        let (mut fed, mut held, mut most) = (0, 0, 0);
        for run in 0..60 {
            // (The first two are the worst: short ones, then long ones.)
            let samples = match run {
                0 => 40,
                1 => 1536,
                _ => [1, 40, 480, 1536][below(4)],
            };
            for _ in 0..if run < 2 { 700 } else { 1 + below(400) } {
                engine.set_input_pts(Some(fed));
                waiting.push_back((fed, samples));
                (fed, held) = (fed + 1, held + samples);
                let blocks = engine.process_raw(&packet(samples as u16, 0)).unwrap();
                assert!(blocks.len() <= 2, "{} packets in a call", blocks.len());
                for block in &blocks {
                    let first = waiting.pop_front().unwrap();
                    assert_eq!(
                        (block.input_pts_us, block.n_frames),
                        (Some(first.0), first.1)
                    );
                    held -= block.n_frames;
                }
                engine.recycle(blocks);
                most = most.max(held);
            }
            match below(6) {
                _ if run == 0 => {}
                0 => {
                    let lengths: Vec<usize> = waiting.drain(..).map(|(_, n)| n).collect();
                    assert_eq!(drain(&mut engine), lengths, "run {run}");
                    held = 0;
                }
                1 => {
                    engine.reset();
                    waiting.clear();
                    held = 0;
                }
                _ => {}
            }
        }
        // 600 of 40 samples, then half as many of 1536: and what is on the
        // decode thread, 32 at most.
        let half = 300 * 1536;
        assert!(
            (half - 40 * 1536..half + 33 * 1536).contains(&most),
            "{most}"
        );
    }
}

/// What is held stays bounded for a host that drains a packet now and then, and
/// when every other packet fails while the others get longer and shorter: with
/// the decode on its own thread too, where a call may find nothing ready.
#[test]
fn drains_and_failures_do_not_make_the_look_ahead_grow() {
    for (threaded, slow) in [(false, 0), (true, 0), (true, 1)] {
        for drains in [2, 16] {
            let (mut engine, _, _) = engine_with_control();
            engine.set_decode_thread(threaded).unwrap();
            engine.set_look_ahead(true);
            let mut waiting = 0;
            for i in 1..4000 {
                waiting += 1;
                let blocks = engine.process_raw(&packet(40, slow)).unwrap();
                waiting -= blocks.len();
                engine.recycle(blocks);
                if i % drains == 0 {
                    let blocks = engine.drain().unwrap();
                    waiting -= blocks.len();
                    engine.recycle(blocks);
                }
                // Half a second, and what the thread may have.
                assert!(waiting <= 634, "{threaded}, {slow}, {drains}: {waiting}");
            }
        }
        let (mut engine, _, _) = engine_with_control();
        engine.set_decode_thread(threaded).unwrap();
        engine.set_look_ahead(true);
        let mut waiting = 0;
        for i in 0..30 * 760 {
            let samples = if i % 760 < 700 { 1 } else { 1536 };
            waiting += 1;
            let result = match i % 2 {
                0 => engine.process_raw(&packet(samples, 0)),
                _ => engine.process_raw(&failing_packet_in(samples, 0)),
            };
            match result {
                Ok(blocks) => {
                    waiting -= blocks.len();
                    engine.recycle(blocks);
                }
                Err(_) => waiting -= 1,
            }
            assert!(waiting <= 1024 + 33, "{threaded}: {waiting} held");
        }
    }
}

/// A seek drops what was held for the look-ahead: the first block after it is
/// the first of the new position.
#[test]
fn a_reset_drops_what_the_look_ahead_held() {
    for threaded in [false, true] {
        let (mut engine, _, _) = engine_with_control();
        engine.set_decode_thread(threaded).unwrap();
        engine.set_look_ahead(true);
        assert_eq!(feed(&mut engine, (0..300).map(|_| packet(40, 0))), 0);
        engine.reset();
        assert!(engine.look_ahead(), "a seek keeps the setting");
        assert!(drain(&mut engine).is_empty());
        let after = play(&mut engine, &vec![packet(40, 0).to_vec(); 700]);
        assert_eq!(after.len(), 700);
        assert_eq!((after[0].0, after[0].1), (0, Some(0)));
    }
}

/// Turned on and off in the middle of a stream, it loses no audio and repeats
/// none, and once off, a packet's audio comes back from its own call again.
#[test]
fn the_look_ahead_switches_both_ways_mid_stream() {
    for threaded in [false, true] {
        let (mut engine, _, _) = engine_with_control();
        engine.set_decode_thread(threaded).unwrap();
        let mut out = Vec::new();
        for i in 0..3000i64 {
            if i == 100 || i == 1500 {
                engine.set_look_ahead(true);
            } else if i == 800 || i == 2000 {
                engine.set_look_ahead(false);
            }
            engine.set_input_pts(Some(i));
            let chunks = engine.process_raw(&packet(40, 0)).unwrap();
            assert!(chunks.len() <= 2, "{} blocks", chunks.len());
            if i == 2999 && !threaded {
                assert_eq!(chunks[0].input_pts_us, Some(i), "back in step");
            }
            stamped(&mut engine, chunks, &mut out);
        }
        loop {
            let chunks = engine.drain().unwrap();
            if chunks.is_empty() {
                break;
            }
            stamped(&mut engine, chunks, &mut out);
        }
        let places: Vec<_> = out.iter().map(|b| (b.0, b.1)).collect();
        let expected: Vec<_> = (0..3000).map(|i| (i as u64 * 40, Some(i))).collect();
        assert_eq!(places, expected, "threaded={threaded}");
    }
}

/// A packet the bridge fails on costs its own audio only, wherever it falls
/// while both queues empty: the call that meets it does not lose the audio of
/// the packet before it.
#[test]
fn a_failed_packet_costs_no_other_while_the_queues_empty() {
    for offset in 0..4 {
        let (mut engine, _, control) = engine_with_control();
        engine
            .set_decode_thread_mode(DecodeThreadMode::Live)
            .unwrap();
        control.live.write().options.decode_thread = true;
        engine.set_look_ahead(true);
        let mut out = Vec::new();
        let mut errors = 0;
        let failing = |i: i64| i >= 400 && (i + offset) % 7 < 2;
        for i in 0..2000 {
            if i == 1000 {
                assert!(engine.decode_thread());
                control.live.write().options.decode_thread = false;
                engine.set_look_ahead(offset % 2 == 0);
            }
            engine.set_input_pts(Some(i));
            let packet = if failing(i) {
                failing_packet_in(40, 0)
            } else {
                packet_in(40, 0, false)
            };
            match engine.process_raw(&packet) {
                Ok(chunks) => {
                    assert!(chunks.len() <= 2, "{} blocks", chunks.len());
                    stamped(&mut engine, chunks, &mut out);
                }
                Err(_) => errors += 1,
            }
        }
        assert!(!engine.decode_thread() && errors > 200);
        loop {
            match engine.drain() {
                Ok(chunks) if chunks.is_empty() => break,
                Ok(chunks) => stamped(&mut engine, chunks, &mut out),
                Err(_) => {}
            }
        }
        let played: Vec<_> = out.iter().map(|b| b.1).collect();
        let good: Vec<_> = (0..2000).filter(|&i| !failing(i)).map(Some).collect();
        assert_eq!(played, good, "offset {offset}");
    }
}

/// What a host got of a stream, its drain included.
#[derive(Default)]
struct Played {
    blocks: Vec<Stamped>,
    /// Calls that returned an error.
    errors: usize,
    /// Calls that rendered two packets.
    pairs: usize,
}

impl Played {
    fn stamps(&self) -> Vec<Option<i64>> {
        self.blocks.iter().map(|b| b.1).collect()
    }
}

/// Feed `packets` from the start of a stream, the `decode_thread` option on for
/// those before `on_until`, then drain as a host does: it stops at an error,
/// and nothing here lets it go on past one.
fn play_live(
    engine: &mut Engine,
    control: &RendererControl,
    on_until: usize,
    packets: &[[u8; 5]],
) -> Played {
    // A new thread each time: it measures the packets' length anew.
    control.live.write().options.decode_thread = false;
    engine.reset();
    assert!(!engine.decode_thread());
    let mut got = Played::default();
    for (i, packet) in packets.iter().enumerate() {
        control.live.write().options.decode_thread = i < on_until;
        engine.set_input_pts(Some(i as i64));
        match engine.process_raw(packet) {
            Ok(chunks) => {
                assert!(chunks.len() <= 2, "{} blocks", chunks.len());
                got.pairs += usize::from(chunks.len() == 2);
                stamped(engine, chunks, &mut got.blocks);
            }
            Err(_) => got.errors += 1,
        }
    }
    loop {
        let chunks = engine.drain().expect("a drain that goes on");
        if chunks.is_empty() {
            return got;
        }
        stamped(engine, chunks, &mut got.blocks);
    }
}

/// From this packet on the decode queue shrinks: the option is `turned_off`,
/// which shrinks it at once, or the packets are 10 times longer, which does
/// once they come out of it.
const CHANGE: usize = 40;

/// `n` packets that fill the queue up to its 32 at [`CHANGE`], for the one that
/// far back is slow to decode. Those `failing` picks fail.
fn shrinking(n: usize, turned_off: bool, failing: impl Fn(usize) -> bool) -> Vec<[u8; 5]> {
    let mut packets: Vec<_> = (0..n)
        .map(|i| {
            let long = !turned_off && i >= CHANGE;
            let length = if long { 400 } else { 40 };
            if failing(i) {
                failing_packet_in(length, 0)
            } else {
                packet_in(length, 0, false)
            }
        })
        .collect();
    packets[CHANGE - 33][2] = 30;
    packets
}

/// Without the look-ahead too, a packet the bridge fails on costs its own audio
/// only, wherever it falls while the decode thread's queue shrinks, and its
/// error reaches the host once: turned off live or with packets getting longer,
/// a call renders two packets, and the second one may be the one that failed.
#[test]
fn a_failed_packet_costs_no_other_while_the_decode_queue_shrinks() {
    const PACKETS: usize = 90;
    let (mut engine, _, control) = engine_with_control();
    engine
        .set_decode_thread_mode(DecodeThreadMode::Live)
        .unwrap();
    for (turned_off, places) in [
        (true, CHANGE - 32..CHANGE + 34),
        (false, CHANGE..CHANGE + 20),
    ] {
        let mut pairs = 0;
        // One packet that fails, then two in a row.
        for (first, run) in places
            .clone()
            .map(|first| (first, 1))
            .chain(places.step_by(5).map(|first| (first, 2)))
        {
            let case = format!("turned_off={turned_off}, {run} failing from {first}");
            let packets = shrinking(PACKETS, turned_off, |i| (first..first + run).contains(&i));

            let inline = play_live(&mut engine, &control, 0, &packets);
            assert_eq!(inline.errors, run, "{case}");

            let on_until = if turned_off { CHANGE } else { PACKETS };
            let got = play_live(&mut engine, &control, on_until, &packets);
            assert_eq!(engine.decode_thread(), !turned_off, "{case}");
            assert_eq!(got.errors, run, "{case}");
            assert_eq!(got.stamps(), inline.stamps(), "{case}");
            assert!(got.blocks == inline.blocks, "{case}: places and samples");
            pairs += got.pairs;
        }
        assert!(pairs > 0, "turned_off={turned_off}: the queue never shrank");
    }
}

/// The stream may end while the queue shrinks, on a call that left a failed
/// packet in it or not: the drain goes past it to the good packets behind, for
/// a host that gives up a drain at its first error.
#[test]
fn a_failed_packet_does_not_end_the_drain_of_a_shrinking_queue() {
    let (mut engine, _, control) = engine_with_control();
    engine
        .set_decode_thread_mode(DecodeThreadMode::Live)
        .unwrap();
    // Longer packets reach the end of a full queue 32 packets later.
    for (turned_off, shrinks_at) in [(true, CHANGE), (false, CHANGE + 32)] {
        let mut skipped = 0;
        for end in shrinks_at + 1..=shrinks_at + 6 {
            for place in 0..4 {
                let failing = |i: usize| i % 4 == place;
                let packets = shrinking(end, turned_off, failing);
                let on_until = if turned_off { CHANGE } else { end };
                let got = play_live(&mut engine, &control, on_until, &packets);
                let good: Vec<_> = (0..end)
                    .filter(|&i| !failing(i))
                    .map(|i| Some(i as i64))
                    .collect();
                assert_eq!(
                    got.stamps(),
                    good,
                    "turned_off={turned_off}, {end} packets, failing at {place} of 4"
                );
                skipped += end - good.len() - got.errors;
            }
        }
        assert!(skipped > 0, "turned_off={turned_off}: no drain met one");
    }
}

/// A packet the bridge fails on near the end costs its own audio only: a host
/// that gives up a failed drain would lose the half second held behind it.
#[test]
fn a_failed_packet_does_not_end_the_drain_of_the_look_ahead() {
    let (mut engine, _, _) = engine_with_control();
    engine.set_look_ahead(true);
    feed(&mut engine, (0..100).map(|_| packet_in(40, 0, false)));
    feed(&mut engine, [failing_packet_in(40, 0)]);
    feed(&mut engine, (0..100).map(|_| packet_in(40, 0, false)));
    assert_eq!(drain(&mut engine), [40; 200]);
}

/// A frame may have metadata and no sample: the audio that follows it still
/// comes out, one packet's a call, in a drain and when the bridge is told of
/// the end.
#[test]
fn packets_without_samples_do_not_end_a_drain() {
    for threaded in [false, true] {
        for look_ahead in [false, true] {
            for layout in [0, 3] {
                let (mut engine, _, _) = engine_with_control();
                engine.set_decode_thread(threaded).unwrap();
                engine.set_look_ahead(look_ahead);
                let played = |frames| packet_in(frames, layout, false);
                let without = sampleless_packet(layout);
                let packets = [
                    played(480),
                    without,
                    without,
                    played(480),
                    without,
                    played(480),
                ];
                let fed = feed(&mut engine, packets);
                let drained = drain(&mut engine);
                assert!(drained.iter().all(|&frames| frames == 480));
                assert_eq!(fed + drained.iter().sum::<usize>(), 3 * 480);
                assert!(!look_ahead || fed == 0, "held for what follows");
            }
        }
    }
}

/// Each packet's audio goes out with that packet's timestamp, whatever packets
/// without a sample come out in the same call, and those have no audio to
/// give a timestamp for.
#[test]
fn packets_without_samples_give_no_audio_their_timestamp() {
    fn check(engine: &mut Engine, blocks: Vec<RenderedAudio>, case: &str) {
        let sounds = blocks.iter().find(|block| block.n_frames > 0);
        // The packet a place in the stream comes from, by its length.
        let expected = sounds.map(|block| 1000 * (block.sample_pos / 40) as i64);
        let given = engine.last_output_input_pts();
        assert_eq!(given.map(|pts| pts / 1_000_000), expected, "{case}");
        // On the blocks themselves too, a block without a sample has none.
        for block in blocks.iter().filter(|block| block.n_frames == 0) {
            assert_eq!(block.input_pts_us, None, "{case}");
        }
        engine.recycle(blocks);
    }
    for threaded in [false, true] {
        for look_ahead in [false, true] {
            for without in 0..5 {
                let case = format!("threaded {threaded}, look-ahead {look_ahead}, {without}");
                let (mut engine, _, _) = engine_with_control();
                engine.set_decode_thread(threaded).unwrap();
                engine.set_look_ahead(look_ahead);
                let mut sent = 0;
                for i in 0..400 {
                    let silent = i % 40 >= 40 - without;
                    // The packet's place, in thousands, above its own number.
                    engine.set_input_pts(Some(1_000_000_000 * sent + i));
                    let packet = if silent {
                        sampleless_packet(0)
                    } else {
                        sent += 1;
                        packet_in(40, 0, false)
                    };
                    let blocks = engine
                        .process_raw_within(&packet, 1 << 20)
                        .unwrap()
                        .unwrap();
                    check(&mut engine, blocks, &case);
                    if i == 300 {
                        engine.set_look_ahead(false);
                    }
                }
                loop {
                    let blocks = engine.drain_with_capacity(1 << 20).unwrap().unwrap();
                    if blocks.is_empty() {
                        break;
                    }
                    check(&mut engine, blocks, &case);
                }
            }
        }
    }
}

/// What the bridge gives after metadata at the end of the input is stamped as
/// what it gives at once: with the timestamp of the player's empty packet.
#[test]
fn the_audio_of_the_end_has_the_timestamp_of_the_empty_packet() {
    for threaded in [false, true] {
        for look_ahead in [false, true] {
            for without in 0..3 {
                let (mut engine, _, _) = engine_with_control();
                engine.set_decode_thread(threaded).unwrap();
                engine.set_look_ahead(look_ahead);
                feed(&mut engine, vec![[0, 0, 0, 0, 6]; without]);
                feed(&mut engine, [held_packet(480)]);
                engine.set_input_pts(Some(777));
                let mut blocks = engine.process_raw_within(&[], 1 << 20).unwrap().unwrap();
                if blocks.iter().all(|block| block.n_frames == 0) {
                    assert_eq!(engine.last_output_input_pts(), None);
                    blocks = engine.drain_with_capacity(1 << 20).unwrap().unwrap();
                }
                assert_eq!(blocks[0].n_frames, 480);
                assert_eq!(engine.last_output_input_pts(), Some(777), "{without}");
            }
        }
    }
}

/// The same given back by the bridge only once it is told that the input ends,
/// to a player that goes by ABI.md, "End of stream": it is told of the end by
/// calls that return nothing, and has to be given all the audio before.
#[test]
fn packets_without_samples_do_not_end_the_input_of_a_player() {
    // What a call returns, taken with a buffer too short first.
    fn whole(mut call: impl FnMut(usize) -> Option<Vec<RenderedAudio>>) -> usize {
        let blocks = call(1).or_else(|| call(1 << 20)).unwrap();
        blocks.iter().map(|block| block.n_frames).sum()
    }
    for threaded in [false, true] {
        for look_ahead in [false, true] {
            let (mut engine, _, _) = engine_with_control();
            engine.set_decode_thread(threaded).unwrap();
            engine.set_look_ahead(look_ahead);
            let held = held_packet(480);
            let without = [0, 0, 0, 0, 6];
            feed(
                &mut engine,
                [held, without, without, held, without, held, without],
            );
            let drain = |engine: &mut Engine| {
                let mut played = 0;
                loop {
                    match whole(|room| engine.drain_with_capacity(room).unwrap()) {
                        0 => return played,
                        frames => {
                            assert_eq!(frames, 480, "one packet's audio a call");
                            played += frames;
                        }
                    }
                }
            };
            let case = format!("threaded {threaded}, look-ahead {look_ahead}");
            assert_eq!(
                drain(&mut engine),
                0,
                "a drain does not end the input: {case}"
            );
            let mut played = 0;
            loop {
                let given = whole(|room| engine.process_raw_within(&[], room).unwrap());
                let drained = drain(&mut engine);
                if given + drained == 0 {
                    break;
                }
                played += given + drained;
            }
            assert_eq!(played, 3 * 480, "{case}");
            // More input may follow, that a drain does not end either.
            feed(&mut engine, [held]);
            assert_eq!(drain(&mut engine), 0, "{case}");
            assert_eq!(finish(&mut engine), [480], "{case}");
        }
    }
}

/// A bridge that fails on what it held back is at its end, and a drain has no
/// error to give for it, whether the host or the drain asked.
#[test]
fn a_bridge_that_fails_at_the_end_ends_the_drain() {
    for threaded in [false, true] {
        for look_ahead in [false, true] {
            for ended_by_host in [false, true] {
                let (mut engine, _, _) = engine_with_control();
                engine.set_decode_thread(threaded).unwrap();
                engine.set_look_ahead(look_ahead);
                feed(
                    &mut engine,
                    [held_packet(480), [0, 0, 0, 0, 6], [0, 0, 0, 0, 7]],
                );
                let mut played = 0;
                if ended_by_host {
                    for _ in 0..2 {
                        played += feed(&mut engine, [[0u8; 0]]);
                        played += drain(&mut engine).iter().sum::<usize>();
                    }
                } else {
                    played += finish(&mut engine).iter().sum::<usize>();
                }
                assert_eq!(played, 480, "{threaded}, {look_ahead}, {ended_by_host}");
                assert!(drain(&mut engine).is_empty());
            }
        }
    }
}

/// A bridge that has nothing but metadata to give, for ever, is left alone.
#[test]
fn metadata_for_ever_does_not_hold_the_end_up() {
    for threaded in [false, true] {
        let (mut engine, _, _) = engine_with_control();
        engine.set_decode_thread(threaded).unwrap();
        feed(&mut engine, (0..5000).map(|_| [0, 0, 0, 0, 6]));
        feed(&mut engine, [held_packet(480)]);
        assert!(finish(&mut engine).is_empty());
    }
}

/// Where nothing plays, an error reaches the host as soon as without the
/// look-ahead: at the start of a stream and after a seek, whatever the packets
/// with nothing to play that come before it.
#[test]
fn an_error_does_not_wait_where_nothing_plays() {
    let first_errors = |engine: &mut Engine, without_samples: bool| -> Vec<usize> {
        // Declares a layout, and has no audio.
        let mut packets = vec![packet_in(0, 1, false).to_vec()];
        if without_samples {
            packets = vec![sampleless_packet(1).to_vec()];
        }
        packets.extend(vec![failing_packet_in(40, 1).to_vec(); 200]);
        let failed = |p: &Vec<u8>| engine.process_raw(p).is_err();
        let failed: Vec<bool> = packets.iter().map(failed).collect();
        (0..failed.len()).filter(|&i| failed[i]).collect()
    };
    for (threaded, without_samples) in [(false, false), (false, true), (true, false), (true, true)]
    {
        let mut seen = Vec::new();
        for look_ahead in [false, true] {
            let (mut engine, _, _) = engine_with_control();
            engine.set_decode_thread(threaded).unwrap();
            engine.set_look_ahead(look_ahead);
            let start = first_errors(&mut engine, without_samples);
            engine.reset();
            feed(&mut engine, (0..300).map(|_| packet_in(40, 0, false)));
            engine.reset();
            seen.push((start, first_errors(&mut engine, without_samples)));
        }
        if threaded {
            // When the thread hands one back depends on its speed, up to the
            // packets it may hold.
            for (start, after_seek) in seen {
                assert!(start[0] <= 40 && after_seek[0] <= 40);
            }
        } else {
            assert_eq!(seen[0].0, (1..=200).collect::<Vec<_>>());
            assert_eq!(seen[0], seen[1]);
        }
    }
}

/// A walk across the room, a step every eight packets, then a rest.
fn walk() -> Vec<Vec<u8>> {
    (0..400i32)
        .map(|i| object_packet(1536, ((i / 8).min(30) - 15) as i8).to_vec())
        .collect()
}

/// The `object_curves` option off, or refused by the host, or with nothing to
/// redraw: the same samples as an engine without it, and no wait but in the
/// last case.
#[test]
fn without_a_movement_to_redraw_the_audio_is_the_same() {
    let still = vec![object_packet(1536, 4).to_vec(); 200];
    let cases = [
        (walk(), LookAheadMode::Live, false, 0, "idle"),
        (walk(), LookAheadMode::Off, true, 0, "live_input"),
        (walk(), LookAheadMode::Unasked, true, 0, "unsupported"),
        (still, LookAheadMode::Live, true, 16, "idle"),
    ];
    for (packets, mode, on, held, state) in cases {
        let (mut engine, _, _) = engine_with_control();
        let expected = play(&mut engine, &packets);
        let (mut engine, _, control) = engine_with_control();
        engine.set_look_ahead_mode(mode);
        control.live.write().options.object_curves = on;
        let mut out = Vec::new();
        for (i, packet) in packets.iter().enumerate() {
            engine.set_input_pts(Some(i as i64));
            let chunks = engine.process_raw(packet).unwrap();
            assert_eq!(chunks.is_empty(), i < held, "{state}: packet {i}");
            stamped(&mut engine, chunks, &mut out);
        }
        assert_eq!(control.object_curves_state().as_str(), state);
        out.extend(play(&mut engine, &[]));
        assert!(out == expected, "{state}");
    }
}

/// An object that takes a step of the grid every four packets, for `n`.
fn brisk_walk(n: i32) -> Vec<Vec<u8>> {
    (0..n)
        .map(|i| object_packet(1536, (i / 4 - 15) as i8).to_vec())
        .collect()
}

/// The option is followed while what is held comes out, too: turned off before
/// a drain or on its way, the objects are the stream's again from there, and
/// turned on again they stay so: what is held is over before the second the
/// renderer may hold older updates for.
#[test]
fn a_drain_follows_the_option() {
    let packets = &brisk_walk(120);
    let (mut engine, _, _) = engine_with_control();
    let expected = play(&mut engine, packets);
    // After how many of the held blocks the option is off, then on again.
    let run = |off: Option<usize>, on: Option<usize>| {
        let (mut engine, _, control) = engine_with_control();
        engine.set_look_ahead_mode(LookAheadMode::Live);
        control.live.write().options.object_curves = true;
        let mut out = Vec::new();
        for (i, packet) in packets.iter().enumerate() {
            engine.set_input_pts(Some(i as i64));
            let chunks = engine.process_raw(packet).unwrap();
            stamped(&mut engine, chunks, &mut out);
        }
        let held = packets.len() - out.len();
        for drained in 0.. {
            if off == Some(drained) {
                control.live.write().options.object_curves = false;
            }
            if on == Some(drained) {
                control.live.write().options.object_curves = true;
            }
            let chunks = engine.drain().unwrap();
            if chunks.is_empty() {
                break;
            }
            stamped(&mut engine, chunks, &mut out);
        }
        assert_eq!(out.len(), expected.len());
        // Which of the held blocks are the stream's own. Not to the bit: the
        // gains come to them from where they were.
        let own = |i: &usize| {
            let (a, b) = (&out[*i].2, &expected[*i].2);
            a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-5)
        };
        let first = expected.len() - held;
        (first..expected.len())
            .map(|i| own(&i))
            .collect::<Vec<bool>>()
    };
    let redrawn = run(None, None);
    assert_eq!(redrawn.len(), 16);
    assert!(redrawn.iter().filter(|own| !**own).count() > 8);
    for off in [0, 5] {
        // The objects take up to a quarter of a second to go back.
        let given_back = run(Some(off), None);
        assert!(given_back[off + 8..].iter().all(|own| *own), "off at {off}");
        assert!(!redrawn[off + 8..].iter().all(|own| *own));
    }
    let again = run(Some(0), Some(2));
    assert!(again[8..].iter().all(|own| *own), "on again");
}

/// A movement is told of when it is redrawn, be it while the last packets
/// held come out.
#[test]
fn a_movement_redrawn_in_a_drain_is_told_of() {
    let rest = vec![object_packet(1536, -15).to_vec(); 100];
    let late: Vec<_> = rest.iter().chain(&brisk_walk(32)).cloned().collect();
    for packets in [brisk_walk(16), late] {
        let (mut engine, _, control) = engine_with_control();
        engine.set_look_ahead_mode(LookAheadMode::Live);
        control.live.write().options.object_curves = true;
        for packet in &packets {
            engine.process_raw(packet).unwrap();
        }
        let mut told = Vec::new();
        loop {
            let chunks = engine.drain().unwrap();
            told.push(control.object_curves_state().as_str());
            if chunks.is_empty() {
                break;
            }
            engine.recycle(chunks);
        }
        assert!(told.contains(&"active"), "{told:?}");
        assert_eq!(told.last(), Some(&"idle"));
    }
}

/// Picked up on another output, a stream with packets held back goes on: no
/// block is missing and the timeline, which says what the listener hears, does
/// not go back. With none held it starts over.
#[test]
fn a_stream_picked_up_goes_on_with_what_is_held() {
    let packets = walk();
    let run = |on: bool, at: Option<usize>| {
        let (mut engine, _, control) = engine_with_control();
        engine.set_look_ahead_mode(LookAheadMode::Live);
        control.live.write().options.object_curves = on;
        let mut out = Vec::new();
        for (i, packet) in packets.iter().enumerate() {
            if at == Some(i) {
                engine.pick_up();
            }
            engine.set_input_pts(Some(i as i64));
            let chunks = engine.process_raw(packet).unwrap();
            stamped(&mut engine, chunks, &mut out);
        }
        out.extend(play(&mut engine, &[]));
        out
    };
    assert!(run(true, None) == run(true, Some(200)));
    let over = run(false, Some(200));
    assert_eq!(over.len(), packets.len());
    assert_eq!(over[200].0, 0, "the timeline starts over");
}

/// A ramp mode that goes by the targets alone would hear the points a path is
/// made of as so many jumps, and what moves on another axis held back by them:
/// nothing is redrawn then, and nothing waits. It is followed as it changes.
#[test]
fn a_ramp_mode_without_the_ramps_leaves_the_movements_alone() {
    let packets = walk();
    let set = |control: &RendererControl, mode| control.live.write().options.ramp_mode = mode;
    for mode in [RampMode::Off, RampMode::Interp] {
        let (mut engine, _, control) = engine_with_control();
        set(&control, mode);
        let expected = play(&mut engine, &packets);
        let (mut engine, _, control) = engine_with_control();
        set(&control, mode);
        engine.set_look_ahead_mode(LookAheadMode::Live);
        control.live.write().options.object_curves = true;
        let mut out = Vec::new();
        for (i, packet) in packets.iter().enumerate() {
            engine.set_input_pts(Some(i as i64));
            let chunks = engine.process_raw(packet).unwrap();
            assert!(!chunks.is_empty(), "{mode:?}: packet {i} was held back");
            stamped(&mut engine, chunks, &mut out);
            assert_eq!(control.object_curves_state().as_str(), "idle");
        }
        assert!(out == expected, "{mode:?}");

        // Chosen in the middle of the movement, and left again.
        for threaded in [false, true] {
            let (mut engine, _, control) = engine_with_control();
            engine.set_decode_thread(threaded).unwrap();
            engine.set_look_ahead_mode(LookAheadMode::Live);
            control.live.write().options.object_curves = true;
            let mut out = play_on(&mut engine, &packets[..80]);
            assert_eq!(control.object_curves_state().as_str(), "active");
            set(&control, mode);
            let from = out.len();
            out.extend(play_on(&mut engine, &packets[80..160]));
            assert_eq!(control.object_curves_state().as_str(), "idle");
            // (The gains of a block may start from those of the one before.)
            for i in from + 2..out.len() {
                let same = out[i].2.iter().zip(&expected[i].2);
                let most = same.map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
                assert!(most < 1e-5, "{mode:?}, {threaded}, block {i}: {most}");
            }
            set(&control, RampMode::Sample);
            // (A second until what the renderer holds is known, and the look-ahead.)
            out.extend(play_on(&mut engine, &packets[160..250]));
            assert_eq!(control.object_curves_state().as_str(), "active");
            out.extend(play(&mut engine, &packets[250..]));
            let places = |blocks: &[Stamped]| -> Vec<_> { blocks.iter().map(|b| b.0).collect() };
            assert_eq!(places(&out), places(&expected));
        }
    }
}

/// A frame that states no rate is at the one before it, or at the renderer's:
/// it waits as long as one that states it, and is heard the same.
#[test]
fn a_rate_left_out_counts_in_the_look_ahead() {
    // Which packets state it, and what the host does before one.
    let stated: [fn(usize) -> bool; 4] = [|i| i == 0, |i| i % 50 == 0, |i| i > 90, |_| false];
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Host {
        Plays,
        Drains,
        Seeks,
        TurnsOn,
    }
    for rate in [48_000, 96_000] {
        for (which, stated) in stated.iter().enumerate() {
            if rate != 48_000 && which > 1 {
                continue;
            }
            for host in [Host::Plays, Host::Drains, Host::Seeks, Host::TurnsOn] {
                let run = |stated: &dyn Fn(usize) -> bool| {
                    let (mut engine, _, control) = engine_with_control();
                    engine.set_look_ahead_mode(LookAheadMode::Live);
                    control.live.write().options.object_curves = host != Host::TurnsOn;
                    let mut out = Vec::new();
                    let mut calls = Vec::new();
                    for i in 0..300 {
                        if i == 60 {
                            match host {
                                Host::Plays => {}
                                Host::Drains => out.extend(play(&mut engine, &[])),
                                Host::Seeks => engine.reset(),
                                Host::TurnsOn => control.live.write().options.object_curves = true,
                            }
                        }
                        let step = ((i / 8).min(30) as i32 - 15) as i8;
                        let rate = if stated(i) { rate } else { 0 };
                        let packet = object_packet_at(1536, step, rate);
                        let chunks = engine.process_raw(&packet).unwrap();
                        calls.push(chunks.len());
                        stamped(&mut engine, chunks, &mut out);
                    }
                    out.extend(play(&mut engine, &[]));
                    (calls, out)
                };
                let (every, some) = (run(&|_| true), run(stated));
                let case = format!("{rate}, {which}, {host:?}");
                let held = every.0.iter().filter(|&&blocks| blocks == 0).count();
                assert!(held >= 16, "{case}: {held}");
                assert_eq!(every.0, some.0, "{case}");
                assert!(every.1 == some.1, "{case}");
            }
        }
    }
}

/// The places drawn in frames that state neither a rate nor a place are told
/// of with the time they are at.
#[test]
fn what_is_drawn_without_a_stated_rate_has_its_time() {
    use runtime_control::osc_contract::TIMESTAMP;

    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let (mut engine, _, control) = engine_with_control();
    engine
        .enable_osc(orender_engine::OscOptions {
            host: "127.0.0.1".into(),
            port_out: socket.local_addr().unwrap().port(),
            port_in: 0,
            metering: false,
            bind: std::net::Ipv4Addr::LOCALHOST,
            remote_control: None,
        })
        .unwrap();
    engine.set_look_ahead_mode(LookAheadMode::Live);
    control.live.write().options.object_curves = true;
    let mut told = Vec::new();
    for i in 0..60 {
        let packet = match i % 4 {
            0 => object_packet_at(1536, (i / 4) as i8, 96_000),
            _ => bare_packet(1536),
        };
        let chunks = engine.process_raw(&packet).unwrap();
        engine.recycle(chunks);
        told.extend(osc_messages(&socket, Duration::from_millis(5)));
    }
    let times: Vec<_> = told
        .iter()
        .filter(|m| m.addr == TIMESTAMP)
        .map(|m| match m.args[..] {
            [rosc::OscType::Long(at), rosc::OscType::Double(seconds)] => (at, seconds),
            _ => panic!("{m:?}"),
        })
        .collect();
    // (The bridge counts from each payload of its own.)
    assert!(times.iter().any(|&(at, _)| at > 0), "{times:?}");
    for (at, seconds) in times {
        assert!(
            (seconds - at as f64 / 96_000.0).abs() < 1e-9,
            "{at}, {seconds}"
        );
    }
}

/// Positions stated as angles are not on the grid: nothing is held back for
/// them, whoever asks, and nothing is redrawn.
#[test]
fn positions_in_angles_are_left_alone() {
    let packets = walk();
    let (mut engine, _, _) = engine_on(RCoordinateFormat::Polar);
    let expected = play(&mut engine, &packets);
    let (mut engine, _, control) = engine_on(RCoordinateFormat::Polar);
    engine.set_look_ahead_mode(LookAheadMode::Live);
    control.live.write().options.object_curves = true;
    let mut out = Vec::new();
    for (i, packet) in packets.iter().enumerate() {
        engine.set_input_pts(Some(i as i64));
        let chunks = engine.process_raw(packet).unwrap();
        assert!(!chunks.is_empty(), "packet {i} was held back");
        stamped(&mut engine, chunks, &mut out);
        assert_eq!(control.object_curves_state().as_str(), "idle");
    }
    assert!(out == expected);
}

/// Nor once the option is off and what was held has come out, whether or not
/// there is a sample to give the objects back with.
#[test]
fn no_movement_is_told_of_once_the_option_is_off() {
    for threaded in [false, true] {
        for last in [
            object_packet(1536, 4).to_vec(),
            sampleless_packet(3).to_vec(),
        ] {
            let (mut engine, _, control) = engine_with_control();
            engine.set_decode_thread(threaded).unwrap();
            engine.set_look_ahead_mode(LookAheadMode::Live);
            control.live.write().options.object_curves = true;
            for packet in &walk()[..120] {
                let blocks = engine.process_raw(packet).unwrap();
                engine.recycle(blocks);
            }
            assert_eq!(control.object_curves_state().as_str(), "active");
            drain(&mut engine);
            control.live.write().options.object_curves = false;
            let blocks = engine.process_raw(&last).unwrap();
            engine.recycle(blocks);
            drain(&mut engine);
            assert_eq!(control.object_curves_state().as_str(), "idle", "{threaded}");
        }
    }
}

/// What comes out as `packets` go in: more of the stream is to come.
fn play_on(engine: &mut Engine, packets: &[Vec<u8>]) -> Vec<Stamped> {
    let mut out = Vec::new();
    for (i, packet) in packets.iter().enumerate() {
        engine.set_input_pts(Some(i as i64));
        if let Ok(chunks) = engine.process_raw(packet) {
            stamped(engine, chunks, &mut out);
        }
    }
    out
}

/// Objects silenced by metadata alone where the option is turned off stay
/// silent, the one that was being redrawn and the one beside it: whether the
/// next audio is in the same packet or the next, played on or drained.
#[test]
fn an_object_silenced_where_the_curves_stop_stays_silent() {
    silenced_where_the_curves_stop(false);
}

/// Nor with the decode on its own thread.
#[test]
fn an_object_silenced_where_the_curves_stop_stays_silent_threaded() {
    silenced_where_the_curves_stop(true);
}

fn silenced_where_the_curves_stop(threaded: bool) {
    // The packets that silence, and those after them. (One without samples is
    // rendered with the packet before it: it takes a second one to stop at.)
    let packets = |muted: u8, together: bool| -> Vec<Vec<u8>> {
        let silencing = match together {
            true => vec![unstated_packet(1536, muted)],
            false => vec![
                unstated_packet(0, 4),
                unstated_packet(0, muted),
                unstated_packet(1536, 0),
            ],
        };
        let rest = std::iter::repeat_n(unstated_packet(1536, 0), 20);
        let after = silencing.into_iter().chain(rest).map(|p| p.to_vec());
        walk().into_iter().take(60).chain(after).collect()
    };
    // A quarter of a second later the walker is back on its path.
    let settled = |blocks: Vec<Stamped>| -> Vec<f32> {
        let sounds = blocks.into_iter().map(|block| block.2);
        let sounds: Vec<_> = sounds.filter(|samples| !samples.is_empty()).collect();
        assert_eq!(sounds.len(), 81);
        sounds.into_iter().skip(70).flatten().collect()
    };
    for (muted, together) in [(1, true), (1, false), (2, true), (2, false), (3, true)] {
        let packets = packets(muted, together);
        let (mut engine, _, _) = engine_with_control();
        let expected = settled(play(&mut engine, &packets));
        assert_eq!(expected.iter().all(|&s| s == 0.0), muted == 3);
        for off in 75..79 {
            for drained in [false, true] {
                let (mut engine, _, control) = engine_with_control();
                engine.set_decode_thread(threaded).unwrap();
                engine.set_look_ahead_mode(LookAheadMode::Live);
                control.live.write().options.object_curves = true;
                let mut out = play_on(&mut engine, &packets[..off]);
                assert_eq!(control.object_curves_state().as_str(), "active");
                control.live.write().options.object_curves = false;
                if drained {
                    out.extend(play(&mut engine, &[]));
                }
                out.extend(play(&mut engine, &packets[off..]));
                let out = settled(out);
                assert_eq!(out.len(), expected.len());
                let off_by = out.iter().zip(&expected).map(|(a, b)| (a - b).abs());
                let most = off_by.fold(0f32, f32::max);
                assert!(
                    most < 1e-5,
                    "{muted} silenced, {together}, off at {off}, drained {drained}: {most}"
                );
            }
        }
    }
}

/// Once the stream is over, or left by a seek, no movement is being redrawn.
#[test]
fn no_movement_is_told_of_after_the_end_nor_a_seek() {
    for seek in [false, true] {
        let (mut engine, _, control) = engine_with_control();
        engine.set_look_ahead_mode(LookAheadMode::Live);
        control.live.write().options.object_curves = true;
        for packet in &walk()[..120] {
            engine.process_raw(packet).unwrap();
        }
        assert_eq!(control.object_curves_state().as_str(), "active");
        if seek {
            engine.reset();
        } else {
            play(&mut engine, &[]);
        }
        assert_eq!(control.object_curves_state().as_str(), "idle", "{seek}");
    }
}

/// On, a movement is redrawn: the audio is in the same place and is not the
/// same, and once the object rests it is the same again. Turned off in the
/// middle of the movement it is the stream's again too.
#[test]
fn object_curves_redraw_a_movement_and_let_go_of_it() {
    let packets = walk();
    let (mut engine, _, _) = engine_with_control();
    let expected = play(&mut engine, &packets);
    let places = |blocks: &[Stamped]| -> Vec<_> { blocks.iter().map(|b| (b.0, b.1)).collect() };
    for threaded in [false, true] {
        for off_at in [None, Some(120)] {
            let (mut engine, _, control) = engine_with_control();
            engine.set_decode_thread(threaded).unwrap();
            engine.set_look_ahead_mode(LookAheadMode::Live);
            control.live.write().options.object_curves = true;
            let mut out = Vec::new();
            for (i, packet) in packets.iter().enumerate() {
                if off_at == Some(i) {
                    assert_eq!(control.object_curves_state().as_str(), "active");
                    control.live.write().options.object_curves = false;
                }
                engine.set_input_pts(Some(i as i64));
                let chunks = engine.process_raw(packet).unwrap();
                stamped(&mut engine, chunks, &mut out);
            }
            out.extend(play(&mut engine, &[]));
            assert_eq!(places(&out), places(&expected), "threaded={threaded}");
            let same = |blocks: std::ops::Range<usize>| {
                blocks.filter(|&i| out[i].2 == expected[i].2).count()
            };
            assert!(same(20..100) < 20, "{} blocks alike", same(20..100));
            // From where it was turned off, or from the rest on: a block
            // later the gains have settled.
            let rest = off_at.map_or(270, |at| at + 3)..400;
            for i in rest {
                for (a, b) in out[i].2.iter().zip(&expected[i].2) {
                    assert!(
                        (a - b).abs() < 1e-5,
                        "block {i}, off at {off_at:?}: {a} {b}"
                    );
                }
            }
        }
    }
}

/// Turned off where the next packets have nothing to play, the objects are
/// given back on the first that has; turned on again before that, nothing is
/// lost. And after a seek nothing is left of what was before it.
#[test]
fn object_curves_let_go_past_packets_that_do_not_play_and_a_seek() {
    let mut packets = walk();
    for at in [150, 151] {
        packets.insert(at, packet(0, 0).to_vec());
        packets.insert(at + 1, failing_packet_in(1536, 3).to_vec());
    }
    let play_all = |engine: &mut Engine, turn: &dyn Fn(usize)| {
        let mut out = Vec::new();
        for (i, packet) in packets.iter().enumerate() {
            turn(i);
            engine.set_input_pts(Some(i as i64));
            if let Ok(chunks) = engine.process_raw(packet) {
                stamped(engine, chunks, &mut out);
            }
        }
        out.extend(play(engine, &[]));
        out
    };
    let (mut engine, _, _) = engine_with_control();
    let expected = play_all(&mut engine, &|_| ());
    // Off where what is held runs out on the packets that do not play, and
    // for good or not.
    for off in 130..152 {
        for on_again in [None, Some(3), Some(20)] {
            let (mut engine, _, control) = engine_with_control();
            engine.set_look_ahead_mode(LookAheadMode::Live);
            control.live.write().options.object_curves = true;
            let turn = |i: usize| {
                if i == off {
                    control.live.write().options.object_curves = false;
                } else if on_again.is_some_and(|after| i == off + after) {
                    control.live.write().options.object_curves = true;
                }
            };
            let out = play_all(&mut engine, &turn);
            assert_eq!(out.len(), expected.len(), "off at {off}, on {on_again:?}");
            // On again, the movement is redrawn from a second later on.
            let mut later = out[200..230].iter().zip(&expected[200..230]);
            let own = later.all(|(a, b)| a.2.iter().zip(&b.2).all(|(a, b)| (a - b).abs() < 1e-5));
            assert_eq!(own, on_again.is_none(), "off at {off}, on {on_again:?}");
            // At rest, whatever was drawn is over.
            for (a, b) in out.iter().zip(&expected).skip(300) {
                assert!(a.0 == b.0 && a.2.len() == b.2.len());
                let near = a.2.iter().zip(&b.2).all(|(a, b)| (a - b).abs() < 1e-5);
                assert!(near, "off at {off}, on {on_again:?}");
            }
        }
    }
    // A seek.
    let (mut engine, _, control) = engine_with_control();
    engine.set_look_ahead_mode(LookAheadMode::Live);
    control.live.write().options.object_curves = true;
    let first = play_all(&mut engine, &|_| ());
    for packet in &packets[..120] {
        engine.process_raw(packet).unwrap();
    }
    engine.reset();
    let again = play_all(&mut engine, &|_| ());
    assert_eq!(first.len(), again.len());
    assert!(first.iter().zip(&again).all(|(a, b)| a.2 == b.2));
}

/// With the host leaving it to the live option, the engine starts the thread
/// when the option turns on and, when it turns off with packets in flight,
/// winds the thread down a packet per call and goes back inline — losing no
/// audio and reordering none.
#[test]
fn the_live_option_switches_the_thread_both_ways_mid_stream() {
    let (mut engine, _, control) = engine_with_control();
    engine
        .set_decode_thread_mode(DecodeThreadMode::Live)
        .unwrap();
    assert!(
        !engine.decode_thread(),
        "off until the option says otherwise"
    );

    let mut positions = Vec::new();
    let mut run = |engine: &mut Engine, n: usize| {
        for _ in 0..n {
            let chunks = engine.process_raw(&packet(40, 1)).unwrap();
            positions.extend(chunks.iter().map(|c| (c.sample_pos, c.n_frames)));
            engine.recycle(chunks);
        }
    };
    run(&mut engine, 20);
    assert!(!engine.decode_thread());

    control.live.write().options.decode_thread = true;
    run(&mut engine, 60);
    assert!(engine.decode_thread(), "on at the next packet");

    control.live.write().options.decode_thread = false;
    run(&mut engine, 1);
    assert!(
        engine.decode_thread(),
        "still winding down with packets in flight"
    );
    run(&mut engine, 80);
    assert!(
        !engine.decode_thread(),
        "inline again once the queue emptied"
    );
    assert!(
        engine.drain().unwrap().is_empty(),
        "nothing left on a thread"
    );

    // 161 packets of 40 samples, in order, none missing or repeated.
    let expected: Vec<(u64, usize)> = (0..161).map(|i| (i * 40, 40)).collect();
    assert_eq!(positions, expected);
}

/// The host keeps the last word: forcing the thread off ignores the option.
#[test]
fn a_host_that_forces_the_thread_ignores_the_option() {
    let (mut engine, _, control) = engine_with_control();
    control.live.write().options.decode_thread = true;
    engine
        .set_decode_thread_mode(DecodeThreadMode::Off)
        .unwrap();
    feed(&mut engine, (0..10).map(|_| packet(40, 0)));
    assert!(!engine.decode_thread());
    engine
        .set_decode_thread_mode(DecodeThreadMode::Live)
        .unwrap();
    assert!(
        engine.decode_thread(),
        "live mode picks the option up at once"
    );
}

/// The render path never waits for the live parameters (#670): with a control
/// write held open on another thread, mid-edit as an OSC handler is, packets
/// still decode and render — the engine's DRC and decode-thread sync, the
/// stream's DRC and dialogue gains, the channel stages and the renderer all
/// read them.
#[test]
fn a_control_write_in_progress_does_not_stall_the_render_path() {
    let (mut engine, _, control) = engine_with_control();
    feed(&mut engine, (0..4).map(|_| packet_in(40, 1, false)));

    let (held_tx, held_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let writer = {
        let control = Arc::clone(&control);
        std::thread::spawn(move || {
            let mut live = control.live.write();
            live.master_gain = 0.5;
            held_tx.send(()).unwrap();
            // Held until the render below is done. A render that waits for
            // it gets it after the timeout, so the test fails, not hangs.
            done_rx.recv_timeout(Duration::from_secs(5)).is_err()
        })
    };
    held_rx.recv().unwrap();
    let rendered = feed(&mut engine, (0..20).map(|_| packet_in(40, 1, false)));
    let _ = done_tx.send(());
    let timed_out = writer.join().unwrap();

    assert!(!timed_out, "the render path waited for the live write");
    assert_eq!(rendered, 20 * 40);
    assert_eq!(control.live.read().master_gain, 0.5, "published on release");
}

/// A params generation bumped while the live write guard is still held could
/// be seen with the params from before the write, and the render thread's
/// cache would keep them under the new generation: debug builds refuse it.
#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "while their write guard is held")]
fn a_params_generation_bumped_inside_the_write_guard_is_refused() {
    let (_engine, _, control) = engine_with_control();
    let mut live = control.live.write();
    live.objects.entry(0).or_default().muted = true;
    control.mark_object_params_dirty();
}

/// Every OSC message that reached `socket` within `wait`, bundles flattened,
/// in arrival order.
fn osc_messages(socket: &std::net::UdpSocket, wait: Duration) -> Vec<rosc::OscMessage> {
    fn flatten(packet: rosc::OscPacket, out: &mut Vec<rosc::OscMessage>) {
        match packet {
            rosc::OscPacket::Message(m) => out.push(m),
            rosc::OscPacket::Bundle(b) => b.content.into_iter().for_each(|p| flatten(p, out)),
        }
    }
    let deadline = std::time::Instant::now() + wait;
    let mut out = Vec::new();
    let mut buf = vec![0u8; 65_536];
    while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
        socket
            .set_read_timeout(Some(left.max(Duration::from_millis(1))))
            .unwrap();
        let Ok(n) = socket.recv(&mut buf) else { break };
        if let Ok((_, packet)) = rosc::decoder::decode_udp(&buf[..n]) {
            flatten(packet, &mut out);
        }
    }
    out
}

/// Feed `count` 1536-sample packets slowly enough for the meter cadence to
/// publish, and collect what the OSC target received meanwhile.
fn feed_and_listen(
    engine: &mut Engine,
    socket: &std::net::UdpSocket,
    count: usize,
) -> Vec<rosc::OscMessage> {
    let mut messages = Vec::new();
    for _ in 0..count {
        feed(engine, [packet(1536, 0)]);
        messages.extend(osc_messages(socket, Duration::from_millis(60)));
    }
    messages
}

fn long_arg(m: &rosc::OscMessage, i: usize) -> Option<i64> {
    match m.args.get(i) {
        Some(rosc::OscType::Long(v)) => Some(*v),
        _ => None,
    }
}

/// The engine says where each block starts and where the listener is, once a
/// host has said the latter, and never holds anything back: a client of a host
/// that does not report sees the stream exactly as before.
#[test]
fn heard_us_publishes_the_listener_and_marks_each_block() {
    use runtime_control::osc_contract::{METER_MASTER, PLAYOUT_BLOCK, PLAYOUT_HEARD};

    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let (mut engine, _, _) = engine_with_control();
    engine
        .enable_osc(orender_engine::OscOptions {
            host: "127.0.0.1".into(),
            port_out: socket.local_addr().unwrap().port(),
            port_in: 0,
            metering: true,
            bind: std::net::Ipv4Addr::LOCALHOST,
            remote_control: None,
        })
        .unwrap();

    let before = feed_and_listen(&mut engine, &socket, 8);
    assert!(
        before.iter().any(|m| m.addr == METER_MASTER),
        "the meters must flow for this test to mean anything"
    );
    assert!(
        !before
            .iter()
            .any(|m| m.addr == PLAYOUT_BLOCK || m.addr == PLAYOUT_HEARD),
        "nothing about playout before a host reports"
    );

    // Half a second in: 24 000 samples at 48 kHz.
    engine.set_heard_us(500_000);
    let after = feed_and_listen(&mut engine, &socket, 8);
    let heard: Vec<_> = after.iter().filter(|m| m.addr == PLAYOUT_HEARD).collect();
    assert_eq!(heard.len(), 1, "{heard:?}");
    assert_eq!(long_arg(heard[0], 0), Some(24_000));
    assert_eq!(heard[0].args.get(1), Some(&rosc::OscType::Int(48_000)));

    // Every meter bundle is preceded by the marker of its block, and the
    // markers name 1536-sample blocks, in order, each once. From the heard
    // message on: the telemetry thread sends what the render path queued in
    // order, so a meter of a block rendered before the report, late past
    // the listening window above on a slow runner, comes first, unmarked.
    let mut last_block = None;
    let mut blocks = Vec::new();
    for m in after.iter().skip_while(|m| m.addr != PLAYOUT_HEARD) {
        if m.addr == PLAYOUT_BLOCK {
            let pos = long_arg(m, 0).unwrap();
            assert_eq!(pos % 1536, 0, "{pos}");
            last_block = Some(pos);
            blocks.push(pos);
        } else if m.addr == METER_MASTER {
            assert!(last_block.is_some(), "a meter bundle before any marker");
        }
    }
    assert!(!blocks.is_empty());
    assert!(blocks.windows(2).all(|w| w[0] < w[1]), "{blocks:?}");
    assert!(blocks[0] >= 8 * 1536, "the timeline runs on: {blocks:?}");

    // A reset starts the timeline again, and its first block is marked even
    // though it starts where an earlier one did. Markers of blocks rendered
    // before the reset can still arrive first, for the same reason as above
    // (block 15 on a macOS runner): they carry on the old timeline, past the
    // last block heard from it, so the new timeline's first marker is the
    // first one at or before that.
    let last_before = *blocks.last().unwrap();
    engine.reset();
    let again = feed_and_listen(&mut engine, &socket, 4);
    let first = again
        .iter()
        .filter(|m| m.addr == PLAYOUT_BLOCK)
        .filter_map(|m| long_arg(m, 0))
        .find(|&pos| pos <= last_before);
    assert!(first.is_some_and(|pos| pos < 4 * 1536), "{first:?}");
}

fn float_arg(m: &rosc::OscMessage, i: usize) -> Option<f32> {
    match m.args.get(i) {
        Some(rosc::OscType::Float(v)) => Some(*v),
        _ => None,
    }
}

/// A host that plays the rendered audio itself reports its output stage, and
/// the meter bundle carries it: the latency it holds, the latency it
/// measures, its resampling ratio. A host that reports nothing publishes
/// none of them, as before.
#[test]
fn a_host_output_stage_rides_the_meter_bundle() {
    use orender_engine::osc::MeterTimings;
    use runtime_control::osc_contract::{
        METER_MASTER, STATE_LATENCY_INSTANT, STATE_LATENCY_TARGET, STATE_RESAMPLE_RATIO,
    };

    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let (mut engine, _, _) = engine_with_control();
    engine
        .enable_osc(orender_engine::OscOptions {
            host: "127.0.0.1".into(),
            port_out: socket.local_addr().unwrap().port(),
            port_in: 0,
            metering: true,
            bind: std::net::Ipv4Addr::LOCALHOST,
            remote_control: None,
        })
        .unwrap();
    let output_stage = [
        STATE_LATENCY_TARGET,
        STATE_LATENCY_INSTANT,
        STATE_RESAMPLE_RATIO,
    ];

    let before = feed_and_listen(&mut engine, &socket, 8);
    assert!(
        before.iter().any(|m| m.addr == METER_MASTER),
        "the meters must flow for this test to mean anything"
    );
    assert!(
        !before
            .iter()
            .any(|m| output_stage.contains(&m.addr.as_str())),
        "no output stage before a host reports one"
    );

    engine.set_output_timings(MeterTimings {
        latency_target_ms: Some(150.0),
        latency_instant_ms: Some(150.25),
        resample_ratio: Some(1.0001),
        ..MeterTimings::default()
    });
    let after = feed_and_listen(&mut engine, &socket, 8);
    let last = |addr: &str| {
        after
            .iter()
            .rev()
            .find(|m| m.addr == addr)
            .and_then(|m| float_arg(m, 0))
    };
    assert_eq!(last(STATE_LATENCY_TARGET), Some(150.0));
    assert_eq!(last(STATE_LATENCY_INSTANT), Some(150.25));
    assert_eq!(last(STATE_RESAMPLE_RATIO), Some(1.0001));
}

/// The host's diag channels are only serialised for a client that asked for
/// them: with none, the bundle is never built.
#[test]
fn diag_channels_are_not_built_without_a_client() {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let (mut engine, _, _) = engine_with_control();
    // Without an OSC server there is nobody to publish to.
    engine.publish_diag(|| panic!("no OSC server, no bundle"));
    engine
        .enable_osc(orender_engine::OscOptions {
            host: "127.0.0.1".into(),
            port_out: socket.local_addr().unwrap().port(),
            port_in: 0,
            metering: true,
            bind: std::net::Ipv4Addr::LOCALHOST,
            remote_control: None,
        })
        .unwrap();
    engine.publish_diag(|| panic!("no diag client, no bundle"));
}

/// The object path, end to end on the engine: a stream whose frames carry
/// objects is declared and counted as one, its bed is reported as the bed,
/// its objects render and their positions go out over OSC; the same stream
/// turning into plain channels drops the object state — a live fact, not a
/// latched one (docs/channel-object-contract.md).
#[test]
fn an_object_stream_is_rendered_counted_and_broadcast() {
    use runtime_control::osc_contract::SPATIAL_FRAME;
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let (mut engine, _, _) = engine_with_control();
    engine
        .enable_osc(orender_engine::OscOptions {
            host: "127.0.0.1".into(),
            port_out: socket.local_addr().unwrap().port(),
            port_in: 0,
            metering: false,
            bind: std::net::Ipv4Addr::LOCALHOST,
            remote_control: None,
        })
        .unwrap();

    let mut peak = 0.0f32;
    for _ in 0..8 {
        let chunks = engine.process_raw(&packet_in(480, 3, false)).unwrap();
        for c in &chunks {
            assert!(c.samples.iter().all(|s| s.is_finite()), "non-finite output");
            peak = c.samples.iter().fold(peak, |m, s| m.max(s.abs()));
        }
        engine.recycle(chunks);
    }
    assert!(engine.has_objects(), "the stream carries objects");
    assert_eq!(engine.object_count(), 2);
    assert_eq!(engine.bed_labels(), &[RChannelLabel::L, RChannelLabel::R]);
    assert!(peak > 0.0, "the objects render (the bed is silent)");
    let messages = osc_messages(&socket, Duration::from_millis(300));
    // The frame announces the bed's two channels and the two objects, and the
    // objects' positions follow it: an empty object list would still send
    // the frame header.
    assert!(
        messages
            .iter()
            .any(|m| m.addr == SPATIAL_FRAME && m.args.get(2) == Some(&rosc::OscType::Int(4))),
        "the objects' frame is broadcast with four entries"
    );
    let position = |id: usize| {
        messages
            .iter()
            .rev()
            .find(|m| m.addr == format!("/omniphony/object/{id}/xyz"))
            .map(|m| {
                m.args[..3]
                    .iter()
                    .map(|a| match a {
                        rosc::OscType::Float(v) => *v,
                        other => panic!("position argument {other:?}"),
                    })
                    .collect::<Vec<_>>()
            })
    };
    assert_eq!(position(2), Some(vec![-1.0, 1.0, 0.0]), "{messages:?}");
    assert_eq!(position(3), Some(vec![1.0, 1.0, 0.0]), "{messages:?}");

    // The same stream, now plain stereo: no objects left.
    feed(&mut engine, (0..4).map(|_| packet_in(480, 0, false)));
    assert!(!engine.has_objects(), "has_objects follows the stream");
    assert_eq!(engine.object_count(), 0);
}

/// Claims nothing: these tests hand their bridge every packet themselves.
extern "C" fn probe(
    data: abi_stable::std_types::RSlice<'_, u8>,
    _transport: bridge_api::RInputTransport,
    _data_type: u8,
) -> bridge_api::RProbe {
    bridge_api::RProbe::none(data.len() as u32)
}

extern "C" fn input_codecs() -> abi_stable::std_types::RVec<abi_stable::std_types::RString> {
    abi_stable::std_types::RVec::new()
}

/// Silence rendered for a host that plays the audio itself is silent, of the
/// length asked for, and is what a speaker test is injected into: with the
/// test on, the same call makes sound on the speaker under test and nowhere
/// else.
#[test]
fn rendered_silence_carries_a_speaker_test() {
    use renderer::live_params::{SpeakerTest, TestIsolation};

    let (mut engine, _, control) = engine_with_control();
    // The stereo preset's layout: L, R and what follows them.
    let width = engine.channel_count() as usize;
    assert!(width >= 2);
    let quiet = engine.render_silence(4800).unwrap().expect("a block");
    assert_eq!(quiet.n_frames, 4800);
    assert_eq!(quiet.n_channels as usize, width);
    assert!(quiet.samples.iter().all(|s| *s == 0.0));
    engine.recycle(vec![quiet]);

    control.live.write().speaker_test = Some(SpeakerTest {
        speaker_idx: 1,
        level: 0.25,
        isolation: TestIsolation::TestOnly,
    });
    let tested = engine.render_silence(4800).unwrap().expect("a block");
    let peak = |channel: usize| {
        tested
            .samples
            .chunks_exact(width)
            .map(|frame| frame[channel].abs())
            .fold(0.0f32, f32::max)
    };
    for other in (0..width).filter(|c| *c != 1) {
        assert_eq!(peak(other), 0.0, "speaker {other} stays silent");
    }
    assert!(peak(1) > 0.01, "the speaker under test plays: {}", peak(1));
    assert!(peak(1) <= 0.25 + 1e-4, "within its level: {}", peak(1));
}

/// Linear PCM the host captured itself is rendered by its labels, with no
/// bridge involved, and the stream is declared as PCM until the next reset.
#[test]
fn host_pcm_is_rendered_by_its_labels() {
    use bridge_api::{I32_PCM_FULL_SCALE, RChannelLabel, RDecodedFrame};

    let (mut engine, declaration_reads, _) = engine_with_control();
    let frames = 4800usize;
    // Half scale on the left channel only.
    let mut pcm = vec![0i32; frames * 2];
    for left in pcm.iter_mut().step_by(2) {
        *left = I32_PCM_FULL_SCALE / 2;
    }
    let frame = RDecodedFrame {
        sampling_frequency: 48_000,
        sample_count: frames as u32,
        channel_count: 2,
        pcm: pcm.into(),
        channel_labels: vec![RChannelLabel::L, RChannelLabel::R].into(),
        metadata: Vec::new().into(),
        drc_gain: 1.0,
        drc_ramp_duration: 0,
        dialogue_level: abi_stable::std_types::ROption::RNone,
        is_new_segment: false,
    };
    let width = engine.channel_count() as usize;
    let block = engine.render_host_pcm(&frame).unwrap().expect("a block");
    assert_eq!((block.n_frames, block.n_channels as usize), (frames, width));
    // Past the renderer's start ramp: the left speaker plays, the right not.
    let tail = &block.samples[(frames - 480) * width..];
    let left = tail
        .chunks_exact(width)
        .map(|f| f[0].abs())
        .fold(0.0, f32::max);
    let right = tail
        .chunks_exact(width)
        .map(|f| f[1].abs())
        .fold(0.0, f32::max);
    assert!(left > 0.1, "left {left}");
    assert!(right < left / 10.0, "right {right} against left {left}");
    assert!(
        declaration_reads.lock().unwrap().is_empty(),
        "the bridge is not asked about a stream it never saw"
    );
}

/// What the correction filters still hold where the stream changes. After a
/// seek, or a bridge that started over, it is not played: the sound broke
/// off there. Into a new segment it is: the sound goes on, and a filter that
/// delays it by 40 ms must not leave a gap as long.
#[test]
fn the_output_correction_drops_its_sound_on_a_seek_and_not_on_a_new_segment() {
    use renderer::output_correction::{FilterSamples, FilterSource, OutputFilters, settled_key};
    use std::sync::atomic::Ordering;
    const DELAY: usize = 1920;
    const FRAMES: u16 = 480;
    let after = |change: &dyn Fn(&mut Engine) -> Vec<RenderedAudio>| -> Vec<f32> {
        let (mut engine, _, control) = engine_with_control();
        let mut taps = vec![0.0; DELAY + 1];
        taps[DELAY] = 1.0;
        let samples = Arc::new(FilterSamples::new(48_000, taps, 48_000).unwrap());
        let filters = OutputFilters::new(vec![Some(FilterSource::Samples(samples)); 2]);
        let settled = settled_key(filters.generation, true);
        control.live.write().output_filters = filters;
        let plain = packet_in(FRAMES, 0, false);
        // Until the filters are resident, then a full level behind them.
        let since = std::time::Instant::now();
        while control.output_correction_settled.load(Ordering::Acquire) != settled {
            assert!(since.elapsed() < Duration::from_secs(600));
            engine.process_raw(&plain).unwrap();
            std::thread::sleep(Duration::from_millis(1));
        }
        for _ in 0..40 {
            engine.process_raw(&plain).unwrap();
        }
        let width = engine.channel_count() as usize;
        let mut out: Vec<f32> = Vec::new();
        for block in change(&mut engine) {
            out.extend(block.samples.chunks_exact(width).map(|f| f[0]));
        }
        while out.len() < DELAY {
            for block in engine.process_raw(&plain).unwrap() {
                out.extend(block.samples.chunks_exact(width).map(|f| f[0]));
            }
        }
        out.truncate(DELAY);
        out
    };
    let segment = after(&|engine| engine.process_raw(&packet_in(FRAMES, 0, true)).unwrap());
    assert!(
        segment.iter().all(|v| v.abs() > 0.05),
        "a gap in a stream that goes on"
    );
    let seek = after(&|engine| {
        engine.reset();
        Vec::new()
    });
    assert!(seek.iter().all(|&v| v == 0.0), "the sound before the seek");
    let resync = after(&|engine| engine.process_raw(&resync_packet_in(FRAMES, 0)).unwrap());
    assert!(resync.iter().all(|&v| v == 0.0), "the stream that was lost");
}

#[test]
fn measurement_sweep_reaches_one_output_with_existing_gain_and_delay() {
    use renderer::live_params::SpeakerLiveParams;
    use renderer::measurement::{Configuration, Signal};
    use std::sync::atomic::Ordering;
    use std::time::Instant;
    let (mut engine, _, control) = engine_with_control();
    let width = engine.channel_count() as usize;
    control.live.write().speakers.insert(
        1,
        SpeakerLiveParams {
            gain: 0.5,
            delay_ms: 10.0,
            ..Default::default()
        },
    );
    control.mark_speaker_params_dirty();
    let now = Instant::now();
    let signal = Signal::prepare(
        runtime_control::osc_contract::measurement::Sweep {
            duration_ms: 100,
            peak_dbfs: -20.0,
            start_hz: 200.0,
            end_hz: 10000.0,
        },
        1,
        Configuration {
            sample_rate: 48000,
            width,
            speaker_generation: control.speaker_params_generation.load(Ordering::Acquire),
            geometry_generation: control.geometry_generation.load(Ordering::Acquire),
            master_gain_bits: control.live.read().master_gain.to_bits(),
        },
        now,
    )
    .unwrap();
    control.measurement.install(signal.clone());
    control.measurement.renew(now, Duration::from_secs(3));
    let mut samples = Vec::new();
    for _ in 0..60 {
        let block = engine.render_silence(512).unwrap().expect("rendered audio");
        samples.extend_from_slice(&block.samples);
        engine.recycle(vec![block]);
    }
    assert_eq!(
        signal.state(),
        runtime_control::osc_contract::measurement::SignalState::Completed
    );
    let peak = samples
        .chunks_exact(width)
        .map(|f| f[1].abs())
        .fold(0.0_f32, f32::max);
    assert!(
        peak > 0.04 && peak <= 0.05001,
        "existing gain is applied: {peak}"
    );
    assert!(
        samples
            .chunks_exact(width)
            .all(|f| f.iter().enumerate().all(|(i, x)| i == 1 || *x == 0.0))
    );
    let first = samples
        .chunks_exact(width)
        .position(|f| f[1].abs() > 1e-8)
        .unwrap();
    assert!(
        (12480..12500).contains(&first),
        "250 ms settling + 10 ms output delay: {first}"
    );
    control.measurement.end();
}

/// The end of the input for a host that has no `finish` (`ABI.md`, "End of
/// stream"): a drain after each empty packet, because the decode thread may
/// not have decoded it when the call that passes it returns.
#[test]
fn a_drain_after_each_empty_packet_gives_what_the_bridge_held_back() {
    for thread in [true, false] {
        for decode_ms in [0, 5] {
            let (mut engine, _) = engine();
            engine.set_decode_thread(thread).unwrap();
            let held = |frames| {
                let mut packet = held_packet(frames);
                packet[2] = decode_ms;
                packet
            };
            let mut played = feed(&mut engine, [packet(512, decode_ms)]);
            played += feed(&mut engine, [held(100), held(200)]);
            played += drain(&mut engine).iter().sum::<usize>();
            assert_eq!(played, 512, "a drain does not end the input");
            loop {
                let mut round = feed(&mut engine, [[0u8; 0]]);
                round += drain(&mut engine).iter().sum::<usize>();
                if round == 0 {
                    break;
                }
                played += round;
            }
            assert_eq!(played, 812, "thread {thread}, {decode_ms} ms");
        }
    }
}

/// What a failed packet declared goes to the next frames there are, even past
/// a packet that has none, whether packets are held back or not.
#[test]
fn a_failed_packets_declaration_outlives_an_empty_packet() {
    for ahead in [false, true] {
        let (mut engine, _, _) = engine_with_control();
        engine.set_look_ahead(ahead);
        let mut packets = vec![packet(1536, 0).to_vec(); 20];
        packets.push(failing_packet_in(1536, 1).to_vec());
        packets.push(packet(0, 0).to_vec());
        packets.extend(vec![packet_in(1536, 1, false).to_vec(); 20]);
        for packet in &packets {
            // The one that fails says so, when it is rendered.
            let _ = engine.process_raw(packet);
        }
        while !engine.drain().unwrap().is_empty() {}
        assert_eq!(engine.source_label(), "3 channels", "look-ahead {ahead}");
    }
}
