//! Wherever the redraw of the objects' movements is turned off, what is heard
//! is soon what an engine that never had it on plays, to the bit: whatever the
//! stream states around there, of objects or of fixed channels, in frames with
//! audio or without.

use abi_stable::prefix_type::PrefixTypeTrait;
use abi_stable::sabi_trait::prelude::TD_Opaque;
use abi_stable::std_types::{ROption, RSlice, RStr, RString, RVec};
use bridge_api::*;
use orender_engine::bridge_loader::{BridgeLibs, LoadedBridge};
use orender_engine::bridge_set::BridgeSet;
use orender_engine::decode_step::LogLevelSync;
use orender_engine::renderer_build::{HostBuildOptions, build_spatial_renderer};
use orender_engine::{Engine, LookAheadMode, RenderedAudio};
use renderer::live_params::RendererControl;
use renderer::speaker_layout::SpeakerLayout;
use std::sync::Arc;

/// The first object walks, the others stand; one fixed channel.
const OBJECTS: u32 = 3;
const CHANNELS: u32 = OBJECTS + 1;

/// A stream, as far as it goes.
const LENGTH: u64 = 110_000;

/// What the engine holds back.
const AHEAD: u64 = 24_000;

/// From where the curves are turned off to where nothing is left of them: a
/// quarter of a second for the way back, and the ramps and frames around it.
const SETTLED: usize = 24_000;

/// The same numbers each time (xorshift).
struct Random(u64);

impl Random {
    fn below(&mut self, most: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) % most
    }

    fn one_in(&mut self, times: u64) -> bool {
        self.below(times) == 0
    }

    fn gain(&mut self) -> i8 {
        [0, -3, -20, i8::MIN][self.below(4) as usize]
    }
}

#[derive(Clone, Debug, Default)]
struct Payload {
    events: Vec<REvent>,
    /// The gain of the fixed channel.
    gain: Option<i8>,
}

#[derive(Clone, Debug)]
struct Frame {
    at: u64,
    samples: u64,
    payloads: Vec<Payload>,
}

/// Where the walker is at `at`, as a payload states it.
fn walker(at: u64) -> [f64; 3] {
    let steps = (at as f64 / 48_000.0 * 4.0).round() - 8.0;
    [steps * 2.0 / 62.0, 1.0, 0.0]
}

/// A stream's packets: where the walker's code changes, it is stated. Now and
/// then so are the others, or a gain or a size alone, of an object or of the
/// fixed channel, in the frame the audio is in, in one without audio in the
/// same packet, or in a packet of its own. All of it is dated `ahead`. After
/// `last` there is only the walk: what went wrong there is not put right.
fn stream(random: &mut Random, samples: u64, ahead: u64, last: u64) -> Vec<Vec<Frame>> {
    const RAMP: u64 = 1536;
    let mut packets = Vec::new();
    let mut gains = [0; OBJECTS as usize];
    let mut places = [walker(0), [1.0, 1.0, 0.0], [-1.0, -1.0, 0.0]];
    let mut sizes = [0.0; OBJECTS as usize];
    for at in (0..LENGTH).step_by(samples as usize) {
        let date = if at == 0 { 0 } else { at + ahead };
        let event = |id: usize, place: [f64; 3], gain: i8, size: f64| REvent {
            id: id as u32,
            sample_pos: date,
            has_pos: true,
            pos: place,
            gain_db: gain,
            size: [size; 3],
            ramp_duration: RAMP as u32,
        };
        // What is stated beside the walk.
        let mut aside = |random: &mut Random| {
            let mut payload = Payload::default();
            for id in 0..OBJECTS as usize {
                if !random.one_in(3) {
                    continue;
                }
                gains[id] = random.gain();
                let alone = random.one_in(2);
                if id > 0 && !alone {
                    places[id][1] = random.below(3) as f64 - 1.0;
                    sizes[id] = random.below(3) as f64 / 4.0;
                }
                // (Its place is where it was last stated.)
                let mut event = event(id, places[id], gains[id], sizes[id]);
                event.has_pos = !alone;
                payload.events.push(event);
            }
            payload.gain = random.one_in(2).then(|| random.gain());
            payload
        };
        let frame = |samples: u64, payloads: Vec<Payload>| Frame {
            at,
            samples,
            payloads,
        };
        let mut packet = Vec::new();
        if at > 0 && at <= last {
            for _ in 0..random.below(3) {
                let silent = frame(0, vec![aside(random)]);
                match random.one_in(2) {
                    true => packets.push(vec![silent]),
                    false => packet.push(silent),
                }
            }
        }
        let mut payloads = Vec::new();
        let stated = at + ahead;
        if at == 0 {
            let events = (0..OBJECTS as usize).map(|id| event(id, places[id], 0, 0.0));
            payloads.push(Payload {
                events: events.collect(),
                gain: Some(-3),
            });
        } else if walker(stated) != places[0] {
            places[0] = walker(stated);
            payloads.push(Payload {
                events: vec![event(0, places[0], gains[0], 0.0)],
                gain: None,
            });
        }
        packet.push(frame(samples, payloads));
        packets.push(packet);
    }
    packets
}

fn frame_of(frame: &Frame) -> RDecodedFrame {
    let metadata = frame.payloads.iter().map(|payload| RMetadataFrame {
        events: payload.events.clone().into(),
        object_channels: (0..OBJECTS)
            .filter(|_| frame.at == 0)
            .map(|id| RObjectChannel {
                id,
                channel: id + 1,
            })
            .collect(),
        channel_gains: payload
            .gain
            .iter()
            .map(|&gain_db| RChannelGain {
                channel: 0,
                gain_db,
            })
            .collect(),
        name_updates: RVec::new(),
        sample_pos: frame.at,
        ramp_duration: 0,
    });
    // Each channel its own sound, so that none hides another.
    let sound = |at: u64, channel: u32| {
        let period = [97, 89, 83, 79][channel as usize];
        (((at % period) as i32) - 40) << 14
    };
    RDecodedFrame {
        sampling_frequency: 48_000,
        sample_count: frame.samples as u32,
        channel_count: CHANNELS,
        pcm: (frame.at..frame.at + frame.samples)
            .flat_map(|at| (0..CHANNELS).map(move |channel| sound(at, channel)))
            .collect(),
        channel_labels: std::iter::once(RChannelLabel::L)
            .chain((0..OBJECTS).map(|_| RChannelLabel::Object))
            .collect(),
        metadata: metadata.collect(),
        drc_gain: 1.0,
        drc_ramp_duration: 0,
        dialogue_level: ROption::RNone,
        is_new_segment: false,
    }
}

/// A bridge that finds the next packet of a stream in each packet.
struct Scripted {
    packets: std::vec::IntoIter<Vec<Frame>>,
}

impl FormatBridge for Scripted {
    fn push_packet(&mut self, data: RSlice<'_, u8>, _: RInputTransport, _: u8) -> RPushResult {
        // (An empty one asks for what is held back: nothing.)
        let packet = (!data.is_empty()).then(|| self.packets.next()).flatten();
        RPushResult {
            frames: packet.iter().flatten().map(frame_of).collect(),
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

fn engine(packets: Vec<Vec<Frame>>, threaded: bool) -> (Engine, Arc<RendererControl>) {
    let scripted = Scripted {
        packets: packets.into_iter(),
    };
    let bridge = FormatBridge_TO::from_value(scripted, TD_Opaque);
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
    let loaded = LoadedBridge {
        libs: BridgeLibs::single(lib),
        bridge: BridgeSet::single(bridge),
        log_level: LogLevelSync::new(),
    };
    let mut engine = Engine::new(loaded, renderer, 48_000);
    engine.set_decode_thread(threaded).unwrap();
    engine.set_look_ahead_mode(LookAheadMode::Live);
    (engine, control)
}

/// What is heard of a stream.
#[derive(Default)]
struct Heard {
    samples: Vec<f32>,
    channels: usize,
}

impl Heard {
    fn take(&mut self, engine: &mut Engine, blocks: Vec<RenderedAudio>) -> bool {
        for block in &blocks {
            self.channels = block.n_channels as usize;
            self.samples.extend_from_slice(&block.samples);
        }
        let any = !blocks.is_empty();
        engine.recycle(blocks);
        any
    }

    fn drain(&mut self, engine: &mut Engine) {
        loop {
            let blocks = engine.drain().unwrap();
            if !self.take(engine, blocks) {
                return;
            }
        }
    }
}

/// Play a stream with the option on for its packets before `off`. Returns
/// what is heard, how much of it was before that, and whether a movement was
/// being redrawn there.
fn play(packets: &[Vec<Frame>], off: usize, threaded: bool, drained: bool) -> (Heard, usize, bool) {
    let (mut engine, control) = engine(packets.to_vec(), threaded);
    let mut heard = Heard::default();
    let (mut before, mut active) = (0, false);
    for index in 0..packets.len() {
        if index == off {
            active = control.object_curves_state().as_str() == "active";
        }
        control.live.write().options.object_curves = index < off;
        if index == off {
            before = heard.samples.len();
            if drained {
                heard.drain(&mut engine);
            }
        }
        let blocks = engine.process_raw(&[0]).unwrap();
        heard.take(&mut engine, blocks);
    }
    heard.drain(&mut engine);
    (heard, before, active)
}

fn stopped_anywhere(seed: u64, samples: u64, ahead: u64) {
    let mut random = Random(seed);
    let mut stops = 0;
    for round in 0..9 {
        let last = 45_000 + random.below(15_000);
        let packets = stream(&mut random, samples, ahead, last);
        let (never, ..) = play(&packets, 0, false, false);
        // What comes in as the last things stated beside the walk are played.
        let there = packets
            .iter()
            .position(|p| p[0].at + samples > last + AHEAD);
        for _ in 0..3 {
            let off = there.unwrap() + random.below(6) as usize - 2;
            let (threaded, drained) = (random.one_in(2), random.one_in(2));
            let (heard, before, active) = play(&packets, off, threaded, drained);
            stops += usize::from(active);
            assert_eq!(heard.samples.len(), never.samples.len());
            let settled = before + SETTLED * heard.channels;
            assert!(settled + 8_000 * heard.channels < heard.samples.len());
            let differs = |at: &usize| heard.samples[*at] != never.samples[*at];
            let last = (0..heard.samples.len()).rev().find(differs);
            assert!(
                last.is_none_or(|last| last < settled),
                "stream {round}, off at {off}, threaded {threaded}, drained {drained}: \
                 {} samples after it",
                (last.unwrap() - before) / heard.channels,
            );
        }
    }
    assert!(stops > 12, "{stops} stops in a movement");
}

#[test]
fn stopped_anywhere_in_short_frames() {
    stopped_anywhere(1, 480, 0);
}

#[test]
fn stopped_anywhere_in_blocks() {
    stopped_anywhere(2, 1536, 0);
}

#[test]
fn stopped_anywhere_in_blocks_stated_ahead() {
    stopped_anywhere(3, 1536, 900);
}

#[test]
fn stopped_anywhere_in_long_frames() {
    stopped_anywhere(4, 4096, 0);
}
