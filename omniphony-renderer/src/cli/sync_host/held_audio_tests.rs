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

/// A decoder whose packet `[n, …]` is a stereo frame at the level `n`: what
/// comes out says which packet it is.
struct Levels;

impl FormatBridge for Levels {
    fn push_packet(&mut self, data: RSlice<'_, u8>, _: RInputTransport, _: u8) -> RPushResult {
        let frame = data.first().map(|&level| RDecodedFrame {
            sampling_frequency: 48_000,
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

/// An output that plays, and never asks for anything.
struct Playing;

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
        false
    }
}

/// The host, reading a file whose movements are to be redrawn or not.
struct Host {
    engine: Engine,
    epoch: Option<Epoch>,
    telemetry: HostTelemetry,
    config: HostConfig,
    controls: Controls,
    open_output: Box<OpenOutput>,
    /// What each output opened was given, in order.
    outputs: Rc<RefCell<Vec<Consumer>>>,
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
        let outputs = Rc::<RefCell<Vec<Consumer>>>::default();
        let opened = Rc::clone(&outputs);
        Self {
            engine,
            epoch: None,
            telemetry: HostTelemetry::new(config.target_latency_ms),
            controls: Controls::new(&config, control),
            config,
            open_output: Box::new(move |_, engine, _, format, _, _| {
                assert_eq!(format.channels, SPEAKERS);
                let capacity = 10 * 48_000;
                let (producer, consumer) = frame_ring(format.channels, capacity);
                opened.borrow_mut().push(consumer);
                let mapping = engine.output_channel_mapping();
                let device = Device::playing(Box::new(Playing), producer, format, mapping);
                Ok((device, Some(capacity)))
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

    fn chunk(&mut self, bytes: &[u8]) {
        self.with(|engine, epoch, telemetry, ctx| {
            let ep = epoch_of_stream(engine, epoch, telemetry, None);
            feed_chunk(engine, ep, ctx, 0.0, bytes, 0);
        });
    }

    fn packets(&mut self, levels: RangeInclusive<u8>) {
        levels.for_each(|level| self.chunk(&[level; 16]));
    }

    fn end(&mut self) {
        self.with(|engine, epoch, _, ctx| end_stream(engine, epoch, ctx));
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
        let mut outputs = self.outputs.borrow_mut();
        let played = outputs.iter_mut().map(|ring| {
            let mut samples = vec![0.0; ring.available() * SPEAKERS];
            assert!(ring.read_exact(&mut samples));
            samples.iter().copied().step_by(SPEAKERS).collect()
        });
        played.collect()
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

/// The silence of a gap plays after all that came before the gap, held back
/// or not.
#[test]
fn a_gap_is_filled_after_what_is_held() {
    let play = |object_curves| {
        let mut stream = Vec::new();
        for level in 1..=40 {
            let payload = [level; 64];
            // AC-3's type: its burst lasts on its carrier what it plays.
            stream.extend([0x72, 0xF8, 0x1F, 0x4E, 1, 0]);
            stream.extend((8 * payload.len() as u16).to_le_bytes());
            stream.extend(payload);
            stream.resize(stream.len().next_multiple_of(PERIOD), 0);
            if level == 25 {
                stream.resize(stream.len() + 2 * PERIOD, 0);
            }
        }
        let mut host = Host::new(object_curves);
        stream.chunks(5000).for_each(|bytes| host.chunk(bytes));
        assert_eq!(host.engine.holds_back(), object_curves);
        host.end();
        host.played()
    };
    let (straight, held) = (play(false), play(true));
    assert_eq!(straight.len(), 1);
    assert_eq!(straight[0].len(), 42 * PACKET + LAST_CYCLE);
    let silent = |played: &[f32]| played.iter().all(|&sample| sample == 0.0);
    let packets: Vec<_> = straight[0].chunks(PACKET).take(42).map(silent).collect();
    let gap: Vec<_> = (0..42).map(|n| (25..27).contains(&n)).collect();
    assert_eq!(packets, gap);
    assert!(held == straight, "not the same samples in the same place");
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
