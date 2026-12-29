//! What the host does with the audio the engine holds back while it reads
//! ahead of a file: where it plays across a gap, an output opened again and a
//! standby. With a decoder scripted in-process and outputs that keep what they
//! are given.

use std::cell::RefCell;
use std::ops::RangeInclusive;
use std::rc::Rc;
use std::sync::Arc;

use abi_stable::prefix_type::PrefixTypeTrait;
use abi_stable::sabi_trait::prelude::TD_Opaque;
use abi_stable::std_types::{ROption, RSlice, RStr, RString, RVec};
use audio_rt::{Consumer, frame_ring};
use bridge_api::*;
use orender_engine::bridge_loader::{BridgeLibs, LoadedBridge};
use orender_engine::bridge_set::BridgeSet;
use orender_engine::decode_step::LogLevelSync;
use orender_engine::renderer_build::{HostBuildOptions, build_spatial_renderer};
use renderer::speaker_layout::SpeakerLayout;

use super::device::{Device, OpenOutput, OutputStream};
use super::*;

/// The samples of a packet, and the bytes of its burst's period.
const PACKET: usize = 1536;
const PERIOD: usize = 4 * PACKET;
/// Those of the layout: left, right, and one above.
const SPEAKERS: usize = 3;

/// From this level on, packets are at another rate.
const OTHER_RATE: u8 = 64;

/// A decoder whose packet `[n, …]` is a stereo frame at the level `n`: what
/// comes out says which packet it is.
struct Levels;

impl FormatBridge for Levels {
    fn push_packet(&mut self, data: RSlice<'_, u8>, _: RInputTransport, _: u8) -> RPushResult {
        let frame = data.first().map(|&level| RDecodedFrame {
            sampling_frequency: if level < OTHER_RATE { 48_000 } else { 44_100 },
            sample_count: PACKET as u32,
            channel_count: 2,
            pcm: vec![i32::from(level) * 100_000; 2 * PACKET].into(),
            channel_labels: vec![RChannelLabel::L, RChannelLabel::R].into(),
            metadata: RVec::new(),
            drc_gain: 1.0,
            drc_ramp_duration: 0,
            dialogue_level: ROption::RNone,
            is_new_segment: false,
        });
        RPushResult {
            frames: frame.into_iter().collect(),
            error_message: RString::new(),
            did_reset: false,
        }
    }
    fn reset(&mut self) {}
    fn is_ready(&self) -> bool {
        true
    }
    fn has_objects(&self) -> bool {
        false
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
    FormatBridge_TO::from_value(Levels, TD_Opaque)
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

/// What an output was given, and what of it has played.
struct Given {
    ring: Consumer,
    played: Vec<f32>,
}

impl Given {
    fn play(&mut self) {
        let from = self.played.len();
        self.played
            .resize(from + self.ring.available() * SPEAKERS, 0.0);
        assert!(self.ring.read_exact(&mut self.played[from..]));
    }
}

/// An output that never asks for anything: it plays all it was given each time
/// it is asked whether it does.
struct Playing(Rc<RefCell<Given>>);

impl OutputStream for Playing {
    fn is_streaming(&self) -> bool {
        true
    }
    fn refusal(&self) -> Option<String> {
        None
    }
    fn holds_device(&self) -> bool {
        false
    }
    fn invalidated(&self) -> bool {
        self.0.borrow_mut().play();
        false
    }
}

/// The samples kept ahead of the output: a tenth of a second.
const AHEAD: usize = 4_800;

/// The host, reading a file whose movements are to be redrawn or not.
struct Host {
    engine: Engine,
    epoch: Option<Epoch>,
    telemetry: HostTelemetry,
    config: HostConfig,
    controls: Controls,
    open_output: Box<OpenOutput>,
    /// What each output opened was given, in order.
    outputs: Rc<RefCell<Vec<Rc<RefCell<Given>>>>>,
}

impl Host {
    fn new(object_curves: bool) -> Self {
        let lib = BridgeLib {
            new_bridge,
            set_host_log_sink: log_sink,
            source_families,
            probe,
            input_codecs,
        }
        .leak_into_prefix();
        let renderer = build_spatial_renderer(
            &HostBuildOptions::default(),
            SpeakerLayout::preset_stereo().unwrap(),
            48_000,
            Levels.vbap_cartesian_defaults(),
            RVbapTableMode::Cartesian,
            None,
        )
        .unwrap();
        let control = renderer.renderer_control();
        control.live.write().options.object_curves = object_curves;
        let mut engine = Engine::new(
            LoadedBridge {
                libs: BridgeLibs::single(lib),
                bridge: BridgeSet::single(new_bridge(false)),
                log_level: LogLevelSync::new(),
            },
            renderer,
            48_000,
        );
        let config = HostConfig {
            source: Source::File {
                path: "input".into(),
            },
            ..controls::tests::config()
        };
        engine.set_look_ahead_mode(config.source.look_ahead());
        let outputs = Rc::<RefCell<Vec<_>>>::default();
        let opened = Rc::clone(&outputs);
        Self {
            engine,
            epoch: None,
            telemetry: HostTelemetry::new(config.target_latency_ms),
            controls: Controls::new(&config, control),
            config,
            open_output: Box::new(move |_, engine, _, format, _, _| {
                assert_eq!(format.channels, SPEAKERS);
                let (producer, ring) = frame_ring(format.channels, 48_000);
                let given = Given {
                    ring,
                    played: Vec::new(),
                };
                let given = Rc::new(RefCell::new(given));
                opened.borrow_mut().push(Rc::clone(&given));
                let mapping = engine.output_channel_mapping();
                let device = Device::playing(Box::new(Playing(given)), producer, format, mapping);
                Ok((device, Some(AHEAD)))
            }),
            outputs,
        }
    }

    /// Do `f` with what the run gives a block to be played with.
    fn with<T>(
        &mut self,
        f: impl FnOnce(&mut Engine, &mut Option<Epoch>, &mut HostTelemetry, &PlayCtx<'_>) -> T,
    ) -> T {
        let settings = self.controls.settings();
        let env = EpochEnv {
            config: &self.config,
            controls: &self.controls,
            open_output: &*self.open_output,
        };
        let ctx = PlayCtx {
            env: &env,
            file: None,
            source: &self.config.source,
            settings: &settings,
            target_ms: self.config.target_latency_ms,
        };
        f(&mut self.engine, &mut self.epoch, &mut self.telemetry, &ctx)
    }

    fn set_object_curves(&mut self, on: bool) {
        let control = self.engine.renderer_control();
        control.live.write().options.object_curves = on;
    }

    fn chunk(&mut self, bytes: &[u8]) {
        self.with(|engine, epoch, telemetry, ctx| {
            let ep = epoch_of_stream(engine, epoch, telemetry, None);
            feed_chunk(engine, ep, ctx, 0.0, bytes, 0);
            wait(engine, ep);
        });
    }

    fn packets(&mut self, levels: RangeInclusive<u8>) {
        levels.for_each(|level| self.chunk(&[level; 16]));
    }

    fn end(&mut self) {
        self.with(|engine, epoch, _, ctx| {
            end_stream(engine, epoch, ctx);
            epoch.iter_mut().for_each(|ep| wait(engine, ep));
        });
    }

    /// The run closes the output for one with other settings.
    fn change_output(&mut self) {
        close_epoch(&mut self.telemetry, &mut self.epoch.take().unwrap());
    }

    /// A player takes the port, and hands it back.
    fn stand_by(&mut self) {
        let (_sender, messages) = std::sync::mpsc::channel();
        let capture = reader::Capture::new(messages, Arc::default(), Arc::default());
        sys::shutdown::request_resume();
        sit_out(
            &mut self.engine,
            &mut self.epoch,
            &mut self.telemetry,
            &capture,
        );
    }

    /// What each output was given: its left channel.
    fn played(&self) -> Vec<Vec<f32>> {
        let outputs = self.outputs.borrow();
        let played = outputs.iter().map(|given| {
            let given = &mut *given.borrow_mut();
            given.play();
            given.played.iter().copied().step_by(SPEAKERS).collect()
        });
        played.collect()
    }
}

/// The run takes nothing more of a file until all there is has its place in
/// the ring.
fn wait(engine: &mut Engine, ep: &mut Epoch) {
    while !ep.pending.is_empty() {
        assert!(!ep.device.as_ref().unwrap().output.invalidated());
        ep.pump_pending(engine);
    }
}

/// What a host that holds nothing back plays of `levels` and of the end.
fn straight(levels: RangeInclusive<u8>) -> Vec<f32> {
    let mut host = Host::new(false);
    host.packets(levels);
    host.end();
    host.played().remove(0)
}

/// The cycle of silence that ends a stream.
const LAST_CYCLE: usize = 1024 + 64;

#[test]
fn a_straight_stream_is_its_packets_in_order() {
    let played = straight(1..=40);
    assert_eq!(played.len(), 40 * PACKET + LAST_CYCLE);
    let middle = |n: usize| played[n * PACKET + PACKET / 2];
    assert!((0..39).all(|n| 0.0 < middle(n) && middle(n) < middle(n + 1)));
    assert_eq!(middle(40), 0.0);
}

/// The IEC 61937 stream of the packets `levels`, two periods missing after the
/// `before` first ones.
fn with_a_gap(levels: impl Iterator<Item = u8>, before: usize) -> Vec<u8> {
    let mut stream = Vec::new();
    for (n, level) in levels.enumerate() {
        if n == before {
            stream.resize(stream.len() + 2 * PERIOD, 0);
        }
        let payload = [level; 64];
        // AC-3's type: its burst lasts on its carrier what it plays.
        stream.extend([0x72, 0xF8, 0x1F, 0x4E, 1, 0]);
        stream.extend((8 * payload.len() as u16).to_le_bytes());
        stream.extend(payload);
        stream.resize(stream.len().next_multiple_of(PERIOD), 0);
    }
    stream
}

/// What each output plays of `stream`, held back but from chunk `off` on.
fn given(stream: &[u8], off: usize) -> Vec<Vec<f32>> {
    let mut host = Host::new(off > 0);
    for (n, bytes) in stream.chunks(PERIOD).enumerate() {
        if n == off {
            host.set_object_curves(false);
        }
        host.chunk(bytes);
    }
    assert!(host.engine.holds_back() || off < usize::MAX);
    host.end();
    host.played()
}

/// The silence of a gap plays after all that came before the gap, held back
/// or not.
#[test]
fn a_gap_is_filled_after_what_is_held() {
    let stream = with_a_gap(1..=40, 25);
    let (straight, held) = (given(&stream, 0), given(&stream, usize::MAX));
    assert_eq!(straight.len(), 1);
    assert_eq!(straight[0].len(), 42 * PACKET + LAST_CYCLE);
    let silent = |played: &[f32]| played.iter().all(|&sample| sample == 0.0);
    let packets: Vec<_> = straight[0].chunks(PACKET).take(42).map(silent).collect();
    let gap: Vec<_> = (0..42).map(|n| (25..27).contains(&n)).collect();
    assert_eq!(packets, gap);
    assert!(held == straight, "not the same samples in the same place");
}

/// Another rate in what is held is another output, for which that of the rate
/// before is closed: it plays what it was to play first, at the end of the
/// stream and before a gap, and the gap is filled all the same. So it is when
/// the option is turned off with packets held.
#[test]
fn another_rate_in_what_is_held_takes_nothing_away() {
    // The end, or a gap, comes `others` packets after the other rate.
    let streams = |others| {
        let levels = (1..=30).chain(OTHER_RATE..OTHER_RATE + others);
        let on = levels.clone().chain([OTHER_RATE + 7; 5]);
        let gap = 30 + usize::from(others);
        [with_a_gap(levels, usize::MAX), with_a_gap(on, gap)]
    };
    let same = |a: &[Vec<f32>], b: &[Vec<f32>]| {
        let lengths = |played: &[Vec<f32>]| played.iter().map(Vec::len).collect::<Vec<_>>();
        assert_eq!(lengths(a), lengths(b));
        assert!(a == b, "not the same samples in the same place");
    };
    for stream in streams(7) {
        let straight = given(&stream, 0);
        assert_eq!(straight.len(), 2, "one output for each rate");
        same(&given(&stream, usize::MAX), &straight);
    }
    // The packet at the other rate is the last one held.
    for stream in streams(1) {
        same(&given(&stream, 25), &given(&stream, usize::MAX));
    }
}

/// What is held when the output is closed for another plays on that one,
/// whether the stream goes on or ends there.
#[test]
fn what_is_held_plays_on_the_next_output() {
    for more in [false, true] {
        let mut host = Host::new(true);
        host.packets(1..=30);
        assert!(host.engine.holds_back());
        host.change_output();
        if more {
            host.packets(31..=40);
        }
        host.end();
        let played = host.played();
        assert_eq!(played.len(), 2, "one output, then the other");
        let whole = straight(1..=if more { 40 } else { 30 });
        assert!(played.concat() == whole, "all of it once, in order");
    }
    // With nothing held, no output is opened for the end alone.
    let mut host = Host::new(false);
    host.packets(1..=30);
    host.change_output();
    host.end();
    assert_eq!(host.played().len(), 1);
}

/// What is held when a player takes the port never plays: after it, the
/// stream is picked up where it is.
#[test]
fn a_standby_drops_what_is_held() {
    let mut host = Host::new(true);
    host.packets(1..=30);
    assert!(host.engine.holds_back());
    host.stand_by();
    host.packets(31..=60);
    host.end();
    let played = host.played();
    assert_eq!(played.len(), 2);
    assert!(played[1] == straight(31..=60), "something else plays too");
}
