//! What a stream is heard as with the movements redrawn, against what it is
//! heard as without, whatever it states: objects that swap channels, leave
//! theirs, come back or share one, gains and places stated again or left out,
//! objects that stand beside one that moves, updates of a few objects or of
//! none, no rate, drains, seeks and resets, the option turned off and on again,
//! decoded inline or on its thread.
//!
//! A channel at a time, each with a level that does not change: what is heard
//! is then where it is and how loud, sample by sample.

use super::MOST_DRAWN;
use crate::bridge_loader::{BridgeLibs, LoadedBridge};
use crate::bridge_set::BridgeSet;
use crate::decode_step::LogLevelSync;
use crate::renderer_build::{HostBuildOptions, build_spatial_renderer};
use crate::{Engine, LookAheadMode, RenderedAudio};
use abi_stable::prefix_type::PrefixTypeTrait;
use abi_stable::sabi_trait::prelude::TD_Opaque;
use abi_stable::std_types::{ROption, RSlice, RStr, RString, RVec};
use bridge_api::*;
use renderer::live_params::{RampMode, RendererControl, SurroundPlacement};
use renderer::speaker_layout::SpeakerLayout;
use std::ops::Range;
use std::sync::Arc;

/// One fixed channel, then one for each object there can be at once.
const FIXED: u32 = 1;
const CHANNELS: u32 = 5;
/// More objects than channels: some are left out. The first ones walk.
const OBJECTS: u32 = 6;
/// The stereo layout: left, right and the low frequencies.
const SPEAKERS: usize = 3;
const RATE: u64 = 48_000;

/// Nothing is stated from this long before the end: an object is known to have
/// stopped after two seconds, and goes back to its path in a quarter of one.
const QUIET: u64 = 150_000;

/// How much louder or softer in a speaker an object is for being drawn, at
/// most, as a part of its level: that of half a step on one axis, and on two
/// at once or up the room, where a step is twice as long.
const HALF_A_STEP: f32 = 0.08;
const HALF_A_STEP_TWICE: f32 = 0.14;

/// The same numbers each time (xorshift).
struct Random(u64);

impl Random {
    fn new(seed: u64) -> Self {
        let mut random = Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        random.below(2);
        random
    }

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

/// What the host does before a packet.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Host {
    Feed,
    /// It takes all there is.
    Drain,
    /// It takes all there is, and goes elsewhere in the stream.
    Seek,
    /// The option is turned off, or on again.
    Turn,
    /// It takes all there is, then the option is turned.
    DrainTurn,
}

struct Packet {
    host: Host,
    did_reset: bool,
    frames: Vec<RDecodedFrame>,
}

struct Stream {
    packets: Vec<Packet>,
    /// The channels one that walks was ever on.
    walked: Vec<bool>,
    samples: u64,
    half_a_step: f32,
    /// Where audio comes after a frame without any. The renderer starts a
    /// movement there from the gains of another object, curves or not, and is
    /// on its own ones a stride of the ramps later: these are not compared.
    after_none: Vec<usize>,
}

/// The samples in a millisecond, at most.
const MISSED: usize = RATE as usize / 1000;

/// The samples the renderer looks an object's gains up once for.
const STRIDE: usize = 8;

fn place(place: [f64; 3]) -> [f64; 3] {
    let step = |v: f64, codes: f64| (v * codes).round() / codes;
    [
        step(place[0], 31.0),
        step(place[1], 31.0),
        step(place[2], 15.0),
    ]
}

fn stream(seed: u64) -> Stream {
    let random = &mut Random::new(seed);
    let lengths = [40, 480, 1536, 4096];
    let samples = lengths[random.below(4) as usize];
    let mixed = random.one_in(4);
    // Without a rate, all along or for a while.
    let rateless = random.one_in(8);
    let walkers = 1 + random.below(2) as u32;
    let ahead = [0, 0, 900, 5000][random.below(4) as usize];
    // How rare what is not a walk is: some streams state little else.
    let rare = [6, 20, 60][random.below(3) as usize] * (1536 / samples).max(1);
    // And what the host does: in some it is most of what happens.
    let turns = match random.one_in(3) {
        true => 25 * (1536 / samples).max(1),
        false => 6 * rare,
    };
    let length = 220_000 + random.below(30_000);

    let mut declared: Vec<(u32, u32)> = (0..CHANNELS - FIXED).map(|i| (i, FIXED + i)).collect();
    let mut walked = vec![false; CHANNELS as usize];
    let mut places = [[0.0; 3]; OBJECTS as usize];
    let mut sizes = [0.0; OBJECTS as usize];
    let mut gains = [0i8; OBJECTS as usize];
    for (id, place) in places.iter_mut().enumerate() {
        *place = [[1.0, -1.0, 0.0][id % 3], [1.0, 0.0, -1.0][id / 2], 0.0];
    }
    let speed: [f64; 2] = [0, 1].map(|_| 0.05 + random.below(20) as f64 / 100.0);
    let up = random.one_in(2);
    // In some, the first one walks towards the listener and goes some steps at
    // once to a side, now and then: that is what two speakers tell.
    let crossing = random.one_in(2);
    let every = 3000 + random.below(9000);
    let sides: Vec<f64> = (0..=(length + 8192) / every)
        .map(|_| match crossing {
            true => random.below(9) as f64 / 31.0,
            false => 0.0,
        })
        .collect();
    let walk = |id: u32, at: u64| {
        let way = at as f64 / RATE as f64 * speed[id as usize] - 0.3;
        match id {
            0 if crossing => place([sides[(at / every) as usize] - 0.1, -way, 0.0]),
            0 => place([way, 1.0, 0.0]),
            _ => place([-way, -way, if up { (way + 0.3).min(1.0) } else { 0.0 }]),
        }
    };
    let mut packets: Vec<Packet> = Vec::new();
    let mut after_none = Vec::new();
    let mut at = 0;
    let mut all_again = true;
    let mut no_rate_until = 0;
    let mut rate_is = RATE;
    while at < length {
        let samples = match mixed {
            true => [7, 480, 1000, 1536, 4096][random.below(5) as usize],
            false => samples,
        };
        let quiet = at + QUIET > length;
        let odd = |random: &mut Random, times: u64| !quiet && at > 0 && random.one_in(times);
        let mut packet = Packet {
            host: Host::Feed,
            did_reset: false,
            frames: Vec::new(),
        };
        let mut new_segment = false;
        if odd(random, turns) {
            let host = [Host::Drain, Host::Seek, Host::Turn, Host::DrainTurn];
            packet.host = host[random.below(4) as usize];
            all_again |= packet.host == Host::Seek;
        } else if odd(random, 20 * rare) {
            packet.did_reset = true;
            all_again = true;
        } else if odd(random, 20 * rare) {
            new_segment = true;
            all_again = true;
        }
        if odd(random, 40 * rare) {
            // Another rate: the renderer starts anew.
            rate_is = if rate_is == RATE { 44_100 } else { RATE };
            all_again |= random.one_in(2);
        }
        if odd(random, 30 * rare) {
            no_rate_until = at + random.below(6) * samples;
        }
        // What comes with what the host does is not known of ahead.
        let rare = if packet.host == Host::Feed { rare } else { 2 };
        let rate = if rateless || at < no_rate_until {
            0
        } else {
            rate_is
        };

        let event = |id: u32, at: u64, place: [f64; 3], gain: i8, size: f64, ramp: u32| REvent {
            id,
            sample_pos: at,
            has_pos: true,
            pos: place,
            gain_db: gain,
            size: [size; 3],
            ramp_duration: ramp,
        };
        let mut payloads: Vec<RMetadataFrame> = Vec::new();
        let payload = || RMetadataFrame {
            events: RVec::new(),
            object_channels: RVec::new(),
            channel_gains: RVec::new(),
            name_updates: RVec::new(),
            sample_pos: at,
            ramp_duration: 0,
        };
        let declaration = |declared: &[(u32, u32)]| -> RVec<RObjectChannel> {
            let all = declared.iter();
            all.map(|&(id, channel)| RObjectChannel { id, channel })
                .collect()
        };
        if std::mem::take(&mut all_again) {
            let mut first = payload();
            first.object_channels = declaration(&declared);
            for id in 0..OBJECTS {
                let slot = id as usize;
                if id < walkers {
                    places[slot] = walk(id, at);
                }
                first
                    .events
                    .push(event(id, at, places[slot], gains[slot], sizes[slot], 0));
            }
            let channel_gains = (0..FIXED).map(|channel| RChannelGain {
                channel,
                gain_db: -3,
            });
            first.channel_gains = channel_gains.collect();
            payloads.push(first);
        }
        // Who is on what channel.
        if odd(random, 2 * rare) {
            let last = declared.len();
            match random.below(7) {
                // Two swap, or one takes a channel another keeps.
                0 | 1 if last > 1 => {
                    let (a, b) = (random.below(last as u64), random.below(last as u64));
                    let (a, b) = (a as usize, b as usize);
                    (declared[a].1, declared[b].1) = (declared[b].1, declared[a].1);
                }
                2 if last > 1 => {
                    let a = random.below(last as u64) as usize;
                    declared[a].1 = FIXED + random.below(u64::from(CHANNELS - FIXED)) as u32;
                }
                // One leaves.
                3 if last > 1 => {
                    declared.remove(random.below(last as u64) as usize);
                }
                // One comes, or comes back, wherever that is.
                4 | 5 if last < 2 * CHANNELS as usize => declared.push((
                    random.below(u64::from(OBJECTS)) as u32,
                    FIXED + random.below(u64::from(CHANNELS - FIXED)) as u32,
                )),
                // In another order, or the same again.
                _ => declared.rotate_left(random.below(last as u64) as usize),
            }
            let mut told = payload();
            told.object_channels = declaration(&declared);
            if random.one_in(3) {
                for id in 0..OBJECTS {
                    if random.one_in(2) {
                        continue;
                    }
                    let slot = id as usize;
                    let mut event = event(id, at, places[slot], gains[slot], sizes[slot], 0);
                    event.has_pos = random.one_in(2);
                    told.events.push(event);
                }
            }
            if random.one_in(3) {
                after_none.push(at as usize);
                packet.frames.push(frame(0, rate, vec![told]));
            } else {
                payloads.push(told);
            }
        }
        for &(id, channel) in &declared {
            walked[channel as usize] |= id < walkers;
        }
        // The walk.
        let date = at + ahead;
        let mut steps = payload();
        for id in 0..walkers {
            let there = walk(id, date);
            if !quiet && there != places[id as usize] {
                places[id as usize] = there;
                let gain = gains[id as usize];
                steps.events.push(event(id, date, there, gain, 0.0, 1536));
            }
        }
        // The others with it, or not.
        if !steps.events.is_empty() {
            for id in walkers..OBJECTS {
                if random.one_in(4) {
                    let slot = id as usize;
                    let again = event(id, date, places[slot], gains[slot], sizes[slot], 1536);
                    steps.events.push(again);
                }
            }
            payloads.push(steps);
        }
        // What is stated beside it: a gain, a place, a size, of an object or
        // of several, once or twice, soon or later.
        let mut packets_before = Vec::new();
        while odd(random, rare) {
            let mut aside = payload();
            for _ in 0..random.below(4) {
                let id = random.below(u64::from(OBJECTS)) as u32;
                let slot = id as usize;
                gains[slot] = random.gain();
                let alone = random.one_in(2);
                if id >= walkers && !alone {
                    places[slot][1] = random.below(3) as f64 - 1.0;
                    sizes[slot] = random.below(3) as f64 / 4.0;
                }
                let date = match random.below(4) {
                    0 => date + random.below(3000),
                    1 => at.saturating_sub(random.below(3000)),
                    _ => date,
                };
                let ramp = [0, 1, 1536, 9000][random.below(4) as usize];
                let mut event = event(id, date, places[slot], gains[slot], sizes[slot], ramp);
                event.has_pos = !alone;
                aside.events.push(event);
            }
            if random.one_in(2) {
                let one_of = if random.one_in(3) { CHANNELS } else { FIXED };
                aside.channel_gains.push(RChannelGain {
                    channel: random.below(u64::from(one_of)) as u32,
                    gain_db: random.gain(),
                });
            }
            let way = random.below(4);
            if way < 2 {
                after_none.push(at as usize);
            }
            match way {
                // In a frame without audio, or a packet of its own.
                0 => packet.frames.push(frame(0, rate, vec![aside])),
                1 if packet.host == Host::Feed && !packet.did_reset => {
                    packets_before.push(Packet {
                        host: Host::Feed,
                        did_reset: false,
                        frames: vec![frame(0, rate, vec![aside])],
                    });
                }
                2 => payloads.insert(0, aside),
                _ => payloads.push(aside),
            }
        }
        if new_segment || packet.did_reset || packet.host == Host::Seek {
            // What starts anew comes first.
            packet.frames.clear();
        }
        let mut sounding = frame(samples, rate, payloads);
        sounding.is_new_segment = new_segment;
        if matches!(packet.host, Host::Turn | Host::DrainTurn)
            && !packet.frames.is_empty()
            && random.one_in(2)
        {
            // What has no audio, in a packet of its own.
            packets.push(Packet {
                host: std::mem::replace(&mut packet.host, Host::Feed),
                did_reset: false,
                frames: std::mem::take(&mut packet.frames),
            });
        }
        packet.frames.push(sounding);
        packets.append(&mut packets_before);
        packets.push(packet);
        at += samples;
    }
    if random.one_in(4) {
        // Several frames a packet.
        let mut fuller: Vec<Packet> = Vec::new();
        for mut packet in packets {
            match fuller.last_mut() {
                Some(last)
                    if last.frames.len() < 4 && packet.host == Host::Feed && !packet.did_reset =>
                {
                    last.frames.append(&mut packet.frames);
                }
                _ => fuller.push(packet),
            }
        }
        packets = fuller;
    }
    Stream {
        packets,
        walked,
        samples: at,
        half_a_step: if walkers > 1 || crossing {
            HALF_A_STEP_TWICE
        } else {
            HALF_A_STEP
        },
        after_none,
    }
}

/// A frame without its audio: [`Scripted`] makes it, for one channel.
fn frame(samples: u64, rate: u64, metadata: Vec<RMetadataFrame>) -> RDecodedFrame {
    RDecodedFrame {
        sampling_frequency: rate as u32,
        sample_count: samples as u32,
        channel_count: CHANNELS,
        pcm: RVec::new(),
        channel_labels: (0..CHANNELS)
            .map(|channel| match channel < FIXED {
                true => RChannelLabel::L,
                false => RChannelLabel::Object,
            })
            .collect(),
        metadata: metadata.into(),
        drc_gain: 1.0,
        drc_ramp_duration: 0,
        dialogue_level: ROption::RNone,
        is_new_segment: false,
    }
}

/// A bridge that finds the next packet of a stream in each packet, with
/// nothing but `channel` in it.
struct Scripted {
    packets: std::vec::IntoIter<Packet>,
    channel: usize,
}

impl FormatBridge for Scripted {
    fn push_packet(&mut self, data: RSlice<'_, u8>, _: RInputTransport, _: u8) -> RPushResult {
        // (An empty one asks for what is held back: nothing.)
        let packet = (!data.is_empty()).then(|| self.packets.next()).flatten();
        let did_reset = packet.as_ref().is_some_and(|packet| packet.did_reset);
        let mut frames = packet.map(|packet| packet.frames).unwrap_or_default();
        for frame in &mut frames {
            let mut pcm = vec![0; frame.sample_count as usize * CHANNELS as usize];
            let channel = pcm.iter_mut().skip(self.channel);
            channel
                .step_by(CHANNELS as usize)
                .for_each(|s| *s = 1 << 22);
            frame.pcm = pcm.into();
        }
        RPushResult {
            frames: frames.into(),
            error_message: RString::new(),
            did_reset,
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

fn engine(packets: Vec<Packet>, channel: usize, threaded: bool) -> (Engine, Arc<RendererControl>) {
    let scripted = Scripted {
        packets: packets.into_iter(),
        channel,
    };
    let bridge = FormatBridge_TO::from_value(scripted, TD_Opaque);
    let renderer = build_spatial_renderer(
        &HostBuildOptions::default(),
        SpeakerLayout::preset_stereo().unwrap(),
        RATE as u32,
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
    let mut engine = Engine::new(loaded, renderer, RATE as u32);
    engine.set_decode_thread(threaded).unwrap();
    engine.set_look_ahead_mode(LookAheadMode::Live);
    (engine, control)
}

/// How the renderer is asked to follow a movement, and where to have the
/// surrounds: that places the fixed channels anew.
#[derive(Clone, Copy, Debug)]
struct Follow {
    mode: RampMode,
    stride: usize,
    surrounds: SurroundPlacement,
}

impl Follow {
    fn any(random: &mut Random) -> Self {
        let modes = [
            RampMode::Sample,
            RampMode::Sample,
            RampMode::Frame,
            RampMode::Interp,
            RampMode::Off,
        ];
        Self {
            mode: modes[random.below(5) as usize],
            stride: [1, 8, 32][random.below(3) as usize],
            surrounds: match random.one_in(2) {
                true => SurroundPlacement::Side,
                false => SurroundPlacement::Back,
            },
        }
    }
}

/// What the listener sets while a stream of `packets` plays: how to follow a
/// movement, from the start and at a few packets.
fn settings(seed: u64, packets: usize) -> Vec<(usize, Follow)> {
    let random = &mut Random::new(!seed);
    let changes = random.below(5);
    let mut at: Vec<usize> = (0..changes)
        .map(|_| random.below(packets as u64) as usize)
        .collect();
    at.push(0);
    at.sort_unstable();
    at.into_iter().map(|at| (at, Follow::any(random))).collect()
}

/// How long what has been handed to the renderer may play on once the ramps are
/// no longer followed: as far as a stream here dates ahead, and a block.
const PLAYS_ON: usize = 5000 + 3000 + 1536;

/// `stream` with the ramps of a block four times as long in one of two: a path
/// goes through several points on the way. (The gain of a fixed channel is then
/// not stated for the channel of an object, against the contract: the renderer
/// takes the length of that gain's ramp for that of the object's, curves or
/// not, and holds it where its own started.)
fn with_long_ramps(seed: u64, mut stream: Stream) -> Stream {
    if Random::new(!seed).one_in(2) {
        let frames = stream.packets.iter_mut().flat_map(|p| &mut p.frames);
        for payload in frames.flat_map(|frame| frame.metadata.iter_mut()) {
            let gains = payload.channel_gains.iter().copied();
            payload.channel_gains = gains.filter(|gain| gain.channel < FIXED).collect();
            for event in payload.events.iter_mut() {
                if event.ramp_duration == 1536 {
                    event.ramp_duration = 4 * 1536;
                }
            }
        }
    }
    stream
}

/// What is heard of a channel of a stream: the level in each speaker.
struct Heard {
    levels: Vec<[f32; SPEAKERS]>,
    /// The settings made, each with [where](Self::reached) it was heard from.
    set: Vec<((usize, usize), Follow)>,
    /// The blocks without a sample since the last one with any.
    silent: usize,
    /// The most an object was drawn in a frame.
    drawn: u32,
    active: bool,
}

impl Heard {
    fn reached(&self) -> (usize, usize) {
        (self.levels.len(), self.silent)
    }
}

/// Play `stream` with the option `on`, or off if not, each of `settings` made
/// before the packet it is given with, or [where](Heard::reached) it is given
/// for: without the option nothing waits.
fn play(
    stream: Stream,
    channel: usize,
    on: bool,
    threaded: bool,
    settings: &[((usize, usize), Follow)],
) -> Heard {
    let hosts: Vec<Host> = stream.packets.iter().map(|packet| packet.host).collect();
    let (mut engine, control) = engine(stream.packets, channel, threaded);
    control.live.write().options.object_curves = on;
    MOST_DRAWN.set(0);
    let mut heard = Heard {
        levels: Vec::new(),
        set: Vec::new(),
        silent: 0,
        drawn: 0,
        active: false,
    };
    fn take(heard: &mut Heard, engine: &mut Engine, blocks: Vec<RenderedAudio>) -> bool {
        for block in &blocks {
            assert_eq!(block.n_channels as usize, SPEAKERS);
            let (levels, _) = block.samples.as_chunks::<SPEAKERS>();
            heard.levels.extend_from_slice(levels);
            heard.silent = match levels.is_empty() {
                true => heard.silent + 1,
                false => 0,
            };
        }
        let any = !blocks.is_empty();
        engine.recycle(blocks);
        any
    }
    let drain = |heard: &mut Heard, engine: &mut Engine| {
        loop {
            let blocks = engine.drain().unwrap();
            if !take(heard, engine, blocks) {
                return;
            }
        }
    };
    let mut settings = settings.iter().peekable();
    for (index, host) in hosts.into_iter().enumerate() {
        let now = if on { (index, 0) } else { heard.reached() };
        while let Some(&(_, follow)) = settings.next_if(|(at, _)| *at <= now) {
            let options = &mut control.live.write().options;
            options.ramp_mode = follow.mode;
            options.sample_ramp_stride = follow.stride;
            options.surround_placement = follow.surrounds;
            heard.set.push((heard.reached(), follow));
        }
        if matches!(host, Host::Drain | Host::Seek | Host::DrainTurn) {
            drain(&mut heard, &mut engine);
        }
        if matches!(host, Host::Turn | Host::DrainTurn) && on {
            let object_curves = &mut control.live.write().options.object_curves;
            *object_curves = !*object_curves;
        }
        if host == Host::Seek {
            engine.reset();
        }
        let blocks = engine.process_raw(&[0]).unwrap();
        take(&mut heard, &mut engine, blocks);
        heard.active |= control.object_curves_state().as_str() == "active";
    }
    drain(&mut heard, &mut engine);
    heard.drawn = MOST_DRAWN.get();
    heard
}

/// What is wrong with how `stream` is heard with its movements redrawn, and
/// whether any was.
fn compared(
    name: &str,
    stream: &dyn Fn() -> Stream,
    channels: Range<usize>,
    threaded: bool,
    settings: &[(usize, Follow)],
) -> (Vec<String>, bool) {
    let Stream {
        walked,
        samples,
        half_a_step,
        after_none,
        ..
    } = stream();
    let mut wrong = Vec::new();
    let mut active = false;
    for channel in channels {
        let given: Vec<_> = settings.iter().map(|&(at, set)| ((at, 0), set)).collect();
        let mut on = play(stream(), channel, true, threaded, &given);
        let off = play(stream(), channel, false, false, &on.set);
        active |= on.active;
        let mut say = |what: String| wrong.push(format!("{name}, channel {channel}: {what}"));
        assert_eq!(off.levels.len() as u64, samples);
        assert_eq!(off.set.len(), on.set.len());
        if on.levels.len() != off.levels.len() {
            say(format!(
                "{} samples of {}",
                on.levels.len(),
                off.levels.len()
            ));
            continue;
        }
        let strides = settings.iter().map(|(_, follow)| follow.stride);
        let stride = strides.max().unwrap_or(STRIDE);
        for &at in &after_none {
            on.levels[at..at + stride].copy_from_slice(&off.levels[at..at + stride]);
        }
        // Where the ramps are not followed: from there on, once what the
        // renderer has is played, all is as without.
        let mut plays_on: Vec<Range<usize>> = Vec::new();
        let mut followed = true;
        for (i, &((from, _), follow)) in on.set.iter().enumerate() {
            let until = on.set.get(i + 1).map_or(on.levels.len(), |next| next.0.0);
            if follow.mode.follows_ramps() {
                followed = true;
                continue;
            }
            if followed {
                plays_on.push(from..from + PLAYS_ON);
            }
            followed = false;
            let same = plays_on.last().map_or(from, |last| last.end.max(from));
            if same < until && on.levels[same..until] != off.levels[same..until] {
                say(format!("not as without from {same} to {until}"));
            }
        }
        // A knot every 32 ms, and what the stream states and the renderer can
        // hold in a frame.
        if on.drawn > 32 {
            say(format!("objects drawn {} times in a frame", on.drawn));
        }
        let both = || off.levels.iter().zip(&on.levels);
        let first = |differs: &dyn Fn(&[f32; SPEAKERS], &[f32; SPEAKERS]) -> bool| {
            let count = both().filter(|(off, on)| differs(off, on)).count();
            let at = both().position(|(off, on)| differs(off, on));
            at.map(|at| (at, count, off.levels[at], on.levels[at]))
        };
        // (A fade to nothing may end a sample sooner, for a rounding.)
        const NEXT_TO_NOTHING: f32 = 1e-4;
        let silent = |levels: &[f32; SPEAKERS]| *levels == [0.0; SPEAKERS];
        let heard = |levels: &[f32; SPEAKERS]| levels.iter().any(|&l| l > NEXT_TO_NOTHING);
        if let Some(what) =
            first(&|off, on| (silent(off) && heard(on)) || (silent(on) && heard(off)))
        {
            say(format!("silent in one and not in the other: {what:?}"));
        }
        if !walked[channel]
            && let Some(what) = first(&|off, on| off != on)
        {
            say(format!("not what stands there: {what:?}"));
        }
        // But for the millisecond a corner may be passed over by.
        let last = off.levels.len() - 1;
        let far = |at: &usize| {
            let (off, on, all) = (&off.levels[*at], &on.levels[*at], &off.levels);
            let near = [
                &all[at.saturating_sub(MISSED)],
                &all[(at + MISSED).min(last)],
            ];
            let level = off.iter().map(|level| level * level).sum::<f32>().sqrt();
            (0..SPEAKERS).any(|speaker| {
                let missed = near.map(|near| (near[speaker] - off[speaker]).abs());
                let slack = half_a_step * level + missed[0].max(missed[1]) + 1e-4;
                (off[speaker] - on[speaker]).abs() > slack
            })
        };
        let plays_on = |at: &usize| plays_on.iter().any(|range| range.contains(at));
        let mut astray = (0..=last).filter(|at| !plays_on(at) && far(at));
        if let Some(at) = astray.next() {
            let what = (at, 1 + astray.count(), off.levels[at], on.levels[at]);
            say(format!("not on the path: {what:?}"));
        }
        if off.levels.last() != on.levels.last() {
            let (off, on) = (off.levels.last(), on.levels.last());
            say(format!("not where it ends: {off:?}, {on:?}"));
        }
    }
    (wrong, active)
}

/// How [`cut`] states what it does.
#[derive(Clone, Copy, Debug, PartialEq)]
enum How {
    /// In a frame that has audio, or in one without before it.
    Sounding,
    Silent,
    /// With no rate for a while.
    Rateless,
    /// To an option that has been turned off and on again since the objects
    /// were declared.
    Joined,
    /// To an option turned off for one packet, without audio, that gave the
    /// object that walks the channel it has.
    Away,
}

/// An object that walks and one that stands, until something is stated at
/// `until`, that is not known of ahead if the host has taken all there was
/// before it or turns the option off there. Nothing is stated after it.
fn cut(until: u64, host: Host, how: How, what: &RMetadataFrame) -> Stream {
    const SAMPLES: u64 = 480;
    // Once the option was off, it is told as the walk takes a step.
    let mut until = until;
    let walk = |at: u64| place([at as f64 / RATE as f64 * 0.15 - 0.3, 1.0, 0.0]);
    while matches!(how, How::Joined | How::Away) && walk(until) == walk(until - SAMPLES) {
        until += SAMPLES;
    }
    let payload = |events: Vec<REvent>, channels: &[(u32, u32)], at: u64| RMetadataFrame {
        events: events.into(),
        object_channels: channels
            .iter()
            .map(|&(id, channel)| RObjectChannel { id, channel })
            .collect(),
        channel_gains: RVec::new(),
        name_updates: RVec::new(),
        sample_pos: at,
        ramp_duration: 0,
    };
    let event = |id: u32, at: u64, pos: [f64; 3], gain_db: i8| REvent {
        id,
        sample_pos: at,
        has_pos: true,
        pos,
        gain_db,
        size: [0.0; 3],
        ramp_duration: 1536,
    };
    let mut packets = Vec::new();
    for at in (0..until + QUIET).step_by(SAMPLES as usize) {
        let mut packet = Packet {
            host: Host::Feed,
            did_reset: false,
            frames: Vec::new(),
        };
        let mut payloads = Vec::new();
        if at == 0 {
            let events = vec![event(0, 0, walk(0), 0), event(1, 0, [1.0, -1.0, 0.0], -20)];
            let first = if how == How::Away { 3 } else { 1 };
            payloads.push(payload(events, &[(0, first), (1, 2)], 0));
        } else if at <= until && walk(at) != walk(at - SAMPLES) {
            payloads.push(payload(vec![event(0, at, walk(at), 0)], &[], at));
        }
        if how == How::Joined && (at == 4800 || at == 9600) {
            packet.host = Host::Turn;
        }
        if how == How::Away && at == 96_000 {
            packets.push(Packet {
                host: Host::DrainTurn,
                did_reset: false,
                frames: vec![frame(
                    0,
                    RATE,
                    vec![payload(Vec::new(), &[(0, 1), (1, 2)], at)],
                )],
            });
            packet.host = Host::Turn;
        }
        if at == until {
            packet.host = host;
            let mut told = payload(Vec::new(), &[], at);
            told.object_channels = what.object_channels.clone();
            told.channel_gains = what.channel_gains.clone();
            match how {
                How::Silent => packet.frames.push(frame(0, RATE, vec![told])),
                _ => payloads.push(told),
            }
        }
        let rateless = how == How::Rateless && (until..until + 4800).contains(&at);
        let rate = if rateless { 0 } else { RATE };
        packet.frames.push(frame(SAMPLES, rate, payloads));
        packets.push(packet);
    }
    Stream {
        samples: (until + QUIET).next_multiple_of(SAMPLES),
        half_a_step: HALF_A_STEP,
        packets,
        // Either channel is where the walk was left.
        walked: (0..CHANNELS).map(|channel| channel == 1).collect(),
        after_none: vec![until as usize],
    }
}

/// Where it is too late to give an object back before its channel is another
/// one's, or before its gain is stated as a fixed channel's, it is given back
/// for what it was.
#[test]
fn what_is_not_known_of_ahead_is_not_undone() {
    let (swapped, left) = (vec![(0, 2), (1, 1)], vec![(1, 2)]);
    let (kept, gain) = (vec![], Some(i8::MIN));
    let mut wrong = Vec::new();
    let (mut drawn, mut runs) = (0, 0);
    for (index, (declared, gain)) in [(swapped, None), (left, None), (kept, gain)]
        .into_iter()
        .enumerate()
    {
        for host in [Host::Feed, Host::Drain, Host::Turn, Host::DrainTurn] {
            for how in [
                How::Sounding,
                How::Silent,
                How::Rateless,
                How::Joined,
                How::Away,
            ] {
                let object = |&(id, channel): &(u32, u32)| RObjectChannel { id, channel };
                let gains = gain.iter().map(|&gain_db| RChannelGain {
                    channel: 1,
                    gain_db,
                });
                let what = RMetadataFrame {
                    events: RVec::new(),
                    object_channels: declared.iter().map(object).collect(),
                    channel_gains: gains.collect(),
                    name_updates: RVec::new(),
                    sample_pos: 0,
                    ramp_duration: 0,
                };
                // (An option that joins has a movement to make out first.)
                let until = match how {
                    How::Joined | How::Away => 177_600,
                    _ => 105_600,
                };
                let name = format!("{index} {host:?} {how:?} {until}");
                let stream = || cut(until, host, how, &what);
                let (what, active) = compared(&name, &stream, 1..3, false, &[]);
                wrong.extend(what);
                drawn += usize::from(active);
                runs += 1;
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    assert_eq!(drawn, runs);
}

/// Streams enough for what they state to meet. More of them, or one, with
/// `CURVES_CONTRACT_SEEDS=<first>..<last>`.
#[test]
fn a_stream_is_heard_as_without_whatever_it_states() {
    // (The last ones found what the first do not.)
    streams((0..8).chain([9, 290, 596, 614, 2627]).collect(), false);
}

/// Nor whatever way of following a movement is set, and when.
#[test]
fn a_stream_is_heard_as_without_however_it_is_followed() {
    // (The last ones find a redraw where ramps are not followed, and updates
    // added that place the fixed channels anew.)
    streams((0..8).chain([62, 22, 40, 98, 134]).collect(), true);
}

/// Compare the streams of `seeds`, or those asked for, `set` while they play or
/// left as they are by default.
fn streams(seeds: Vec<u64>, set: bool) {
    let asked = std::env::var("CURVES_CONTRACT_SEEDS").ok();
    let asked = asked.and_then(|asked| {
        let (first, last) = asked.split_once("..")?;
        Some(first.parse().ok()?..last.parse().ok()?)
    });
    let asked: Option<Range<u64>> = asked;
    let seeds = asked.map_or(seeds, Iterator::collect);
    let (mut wrong, mut active, all) = (Vec::new(), 0, seeds.len());
    for seed in seeds {
        let settings = match set {
            true => settings(seed, stream(seed).packets.len()),
            false => Vec::new(),
        };
        let name = match set {
            true => format!("stream {seed} set {settings:?}"),
            false => format!("stream {seed}"),
        };
        let threaded = seed % 2 == 1;
        let channels = 0..CHANNELS as usize;
        let stream = || match set {
            true => with_long_ramps(seed, stream(seed)),
            false => stream(seed),
        };
        let (what, moved) = compared(&name, &stream, channels, threaded, &settings);
        wrong.extend(what);
        active += usize::from(moved);
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    // (Two ways of following a movement in five leave it alone.)
    let some = if set { 6 } else { 3 };
    assert!(all < 8 || active * some > all, "{active} of {all} drawn");
}
