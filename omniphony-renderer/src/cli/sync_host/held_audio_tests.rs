//! What the host does with the audio the engine holds back while it reads
//! ahead of a file: where it plays across a gap, an output opened again and a
//! standby. With a decoder scripted in-process and outputs that keep what they
//! are given.

use std::cell::{Cell, RefCell};
use std::ops::RangeInclusive;
use std::rc::Rc;
use std::sync::Arc;

use abi_stable::prefix_type::PrefixTypeTrait;
use abi_stable::sabi_trait::prelude::TD_Opaque;
use abi_stable::std_types::{ROption, RSlice, RStr, RString, RVec};
use audio_output::sync_output::{DeviceTiming, OutputCore, OutputCoreConfig, SyncTelemetry};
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
/// What a device takes at once.
const CYCLE: usize = 1024;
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
    /// By whole cycles at this rate, and since when: else all it has at once.
    pace: Option<(u32, Instant)>,
    telemetry: Arc<SyncTelemetry>,
    closed: bool,
}

impl Given {
    fn play(&mut self) {
        let from = self.played.len();
        let due = self.pace.map_or(usize::MAX, |(rate, since)| {
            let due = since.elapsed().as_secs_f64() * f64::from(rate);
            due as usize - from / SPEAKERS
        });
        let mut frames = self.ring.available().min(due);
        if self.pace.is_some() {
            frames -= frames % CYCLE;
        }
        self.played.resize(from + frames * SPEAKERS, 0.0);
        assert!(self.ring.read_exact(&mut self.played[from..]));
        let played = (self.played.len() / SPEAKERS) as f64;
        self.telemetry
            .publish_heard(reference_now_s(), played, 0.0, 0.0);
    }
}

/// An output that never asks for anything: it plays each time it is asked
/// whether it does, and nothing once it is closed.
struct Playing(Rc<RefCell<Given>>);

impl Drop for Playing {
    fn drop(&mut self) {
        let mut given = self.0.borrow_mut();
        given.play();
        given.closed = true;
    }
}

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

/// One that starts just after it has first said that it does not play.
struct Starting(Playing, Cell<bool>);

impl OutputStream for Starting {
    fn is_streaming(&self) -> bool {
        let streams = self.1.replace(true);
        if !streams {
            let mut given = self.0.0.borrow_mut();
            given.pace = given.pace.map(|(rate, _)| (rate, Instant::now()));
            given.play();
        }
        streams
    }
    fn refusal(&self) -> Option<String> {
        None
    }
    fn holds_device(&self) -> bool {
        false
    }
    fn invalidated(&self) -> bool {
        self.1.get() && self.0.invalidated()
    }
}

/// The part of a device's output that plays: its callback, run when the host
/// asks for its state.
struct Callback {
    core: OutputCore,
    cycle: usize,
    /// How much later it says a cycle is heard, and how much later it is, in
    /// frames.
    said: usize,
    delay: usize,
    /// When it starts, and stops for good.
    from: Instant,
    until: Instant,
    cycles: usize,
    /// All it was given to play.
    out: Vec<f32>,
    /// The frames of the first output that are not silence, of those played
    /// when it was closed.
    heard: Rc<Cell<usize>>,
    /// How many times it was asked for something once it had stopped.
    asked: Rc<Cell<usize>>,
}

impl Callback {
    /// When its next cycle is.
    fn due(&self) -> Instant {
        let at = (self.cycles * self.cycle) as f64 / 48_000.0;
        self.from + Duration::from_secs_f64(at)
    }

    /// Run it as often as it was due. (When the machine holds the host up, it
    /// holds this up too: whatever the clock says, it takes 8 ms at most each
    /// time, or a cycle, and only the host can leave it without.)
    fn run(&mut self) {
        let now = Instant::now();
        if now >= self.until {
            self.asked.set(self.asked.get() + 1);
        }
        let late = now.min(self.until).saturating_duration_since(self.due());
        let held_up = late.saturating_sub(Duration::from_millis(8));
        self.from += held_up;
        self.until += held_up;
        let mut out = vec![0.0; self.cycle * SPEAKERS];
        loop {
            let due = self.due();
            if due > now.min(self.until) {
                return;
            }
            let timing = DeviceTiming {
                t_s: reference_now_s() - due.elapsed().as_secs_f64(),
                position_frames: (self.cycles * self.cycle) as f64,
                heard_delay_s: self.said as f64 / 48_000.0,
            };
            self.core.process(timing, &mut out, SPEAKERS);
            self.out.extend(out.iter().step_by(SPEAKERS));
            self.cycles += 1;
        }
    }
}

impl Drop for Callback {
    fn drop(&mut self) {
        self.run();
        let since = Instant::now().min(self.until) - self.from;
        let played = (since.as_secs_f64() * 48_000.0) as usize;
        let played = played.saturating_sub(self.delay).min(self.out.len());
        let sounds = self.out[..played].iter().filter(|s| s.abs() > 1e-6);
        self.heard.set(sounds.count());
    }
}

struct Core(RefCell<Callback>);

impl OutputStream for Core {
    fn is_streaming(&self) -> bool {
        let mut callback = self.0.borrow_mut();
        callback.run();
        (callback.from..callback.until).contains(&Instant::now())
    }
    fn refusal(&self) -> Option<String> {
        None
    }
    fn holds_device(&self) -> bool {
        false
    }
    fn invalidated(&self) -> bool {
        self.0.borrow_mut().run();
        false
    }
}

/// The samples kept ahead of the output: a fifth of a second.
const AHEAD: usize = 9_600;

/// The host, reading a file whose movements are to be redrawn or not.
struct Host {
    engine: Engine,
    epoch: Option<Epoch>,
    telemetry: HostTelemetry,
    config: HostConfig,
    controls: Controls,
    open_output: Box<OpenOutput>,
    /// Whether the outputs opened from here on play at their rate.
    paced: Rc<Cell<bool>>,
    /// Whether the next one opened is yet to start.
    starting: Rc<Cell<bool>>,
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
        let paced = Rc::<Cell<bool>>::default();
        let pace = Rc::clone(&paced);
        let starting = Rc::<Cell<bool>>::default();
        let starts = Rc::clone(&starting);
        Self {
            engine,
            epoch: None,
            telemetry: HostTelemetry::new(config.target_latency_ms),
            controls: Controls::new(&config, control),
            config,
            open_output: Box::new(move |_, engine, _, format, _, telemetry| {
                assert_eq!(format.channels, SPEAKERS);
                let (producer, ring) = frame_ring(format.channels, 48_000);
                let given = Given {
                    ring,
                    played: Vec::new(),
                    pace: pace.get().then(|| (format.rate, Instant::now())),
                    telemetry: Arc::clone(telemetry),
                    closed: false,
                };
                let given = Rc::new(RefCell::new(given));
                opened.borrow_mut().push(Rc::clone(&given));
                let output: Box<dyn OutputStream> = if starts.take() {
                    Box::new(Starting(Playing(given), Cell::default()))
                } else {
                    Box::new(Playing(given))
                };
                let mapping = engine.output_channel_mapping();
                let device = Device::playing(output, producer, format, mapping);
                Ok((device, Some(AHEAD)))
            }),
            paced,
            starting,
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

    /// What each output has played, the one still open to its end: its left
    /// channel.
    fn played(&self) -> Vec<Vec<f32>> {
        let outputs = self.outputs.borrow();
        let played = outputs.iter().map(|given| {
            let given = &mut *given.borrow_mut();
            if !given.closed {
                given.pace = None;
                given.play();
            }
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
const LAST_CYCLE: usize = CYCLE + 64;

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
    play(Host::new(off > 0), stream, off)
}

fn play(mut host: Host, stream: &[u8], off: usize) -> Vec<Vec<f32>> {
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
    // (The packet at the other rate may be the last one held; and nothing is
    // with the option off.)
    for (others, off) in [(7, usize::MAX), (1, usize::MAX), (1, 25), (7, 0), (1, 0)] {
        for stream in streams(others) {
            // Outputs that play all they are given as soon as they have it.
            // (With nothing held back, a gap one packet after the change is
            // not filled: the count has only just started over.)
            let held = others == 1 && off > 0;
            let whole = given(&stream, if held { usize::MAX } else { 0 });
            assert_eq!(whole.len(), 2, "one output for each rate");
            // Outputs that play at their rate, until they are closed.
            let host = Host::new(off > 0);
            host.paced.set(true);
            let played = play(host, &stream, off);
            assert_eq!(played.len(), 2, "{others}, {off}");
            let before = 30 * PACKET;
            assert!(played[0].len() >= before, "{}, {off}", played[0].len());
            assert!(played[0][..before] == whole[0][..before], "{others}, {off}");
            assert!(played[0][before..].iter().all(|&sample| sample == 0.0));
            assert_eq!(played[1].len(), whole[1].len(), "{others}, {off}");
            assert!(played[1] == whole[1], "{others}, {off}");
        }
    }
}

/// So it is whatever the device takes at once, however long it takes to start;
/// and one that stops is not waited for.
#[test]
fn another_rate_waits_for_the_device_as_it_is() {
    let ms = Duration::from_millis;
    let ever = ms(60_000);
    // With the option or not: the packets at the first rate, the cycle, how
    // much later it says it is heard and is, when it starts and stops.
    for (on, packets, cycle, [said, delay], starts, stops) in [
        // (Not every output knows the whole of its delay.)
        (true, 22, 1024, [1024, 4096], ms(0), ever),
        (true, 22, 4096, [4096, 4096], ms(0), ever),
        (true, 22, 8192, [8192, 16384], ms(0), ever),
        (true, 1, 8192, [8192, 8192], ms(0), ever),
        (true, 1, 4096, [4096, 4096], ms(0), ever),
        (true, 1, 8192, [1024, 1024], ms(0), ever),
        (true, 12, 64, [64, 64], ms(0), ever),
        (true, 3, 1024, [1024, 1024], ms(1300), ever),
        (true, 12, 1024, [1024, 1024], ms(0), ms(150)),
        (true, 7, 1024, [1024, 1024], ms(1000), ms(10)),
        (false, 22, 1024, [1024, 4096], ms(0), ever),
        (false, 12, 64, [64, 64], ms(0), ever),
        (false, 22, 8192, [8192, 8192], ms(0), ever),
        (false, 1, 8192, [8192, 16384], ms(0), ever),
    ] {
        let [heard, asked] = [(); 2].map(|()| Rc::<Cell<usize>>::default());
        let first = Cell::new(Some([&heard, &asked].map(Rc::clone)));
        let mut host = Host::new(on);
        // (Short cycles come with little ahead of them, and short blocks. It is
        // still more than they take in a turn of the wait, which asks twice.)
        let ahead = if cycle < CYCLE { 960 } else { AHEAD };
        host.config.quantum = cycle.min(CYCLE) as u32 / 4;
        host.open_output = Box::new(move |_, engine, _, format, tap, telemetry| {
            let (producer, ring) = frame_ring(format.channels, 48_000);
            let output: Box<dyn OutputStream> = match first.take() {
                Some([heard, asked]) => {
                    let (channels, rate) = (format.channels, format.rate);
                    let mut config = OutputCoreConfig::new(channels, rate, rate, cycle);
                    config.servo.pacing = audio_sync::Pacing::Device;
                    let from = Instant::now() + starts;
                    Box::new(Core(RefCell::new(Callback {
                        core: OutputCore::new(config, ring, tap.clone(), telemetry.clone()),
                        cycle,
                        said,
                        delay,
                        from,
                        until: from + stops,
                        cycles: 0,
                        out: Vec::new(),
                        heard,
                        asked,
                    })))
                }
                None => Box::new(Playing(Rc::new(RefCell::new(Given {
                    ring,
                    played: Vec::new(),
                    pace: None,
                    telemetry: Arc::clone(telemetry),
                    closed: false,
                })))),
            };
            let mapping = engine.output_channel_mapping();
            let device = Device::playing(output, producer, format, mapping);
            Ok((device, Some(ahead)))
        });
        host.packets(1..=packets);
        host.packets(OTHER_RATE..=OTHER_RATE + 1);
        assert_eq!(host.engine.holds_back(), on);
        host.end();
        let ep = host.epoch.as_ref().unwrap();
        let (dropped, starved) = (ep.dropped_frames, ep.closed[0].underruns);
        let (heard, all) = (heard.get(), usize::from(packets) * PACKET);
        if stops == ever {
            // (The first few are next to nothing each time it fades in, which
            // a slow machine makes it do again.)
            assert!(
                heard + CYCLE / 2 >= all,
                "{on}, {packets}, {cycle}, {delay}: {heard} of {all}"
            );
            assert_eq!(dropped, 0, "{on}, {packets}, {cycle}, {delay}");
            // (Never, but for a machine that is slow just as the wait starts or
            // ends.)
            assert!(starved < 5, "{on}, {packets}, {cycle}: {starved} times");
        } else {
            assert!(heard < all);
            // What the ring had no room for, and none of the silence behind it.
            assert!(dropped > 0 && dropped <= (all - ahead) as u64, "{dropped}");
            // (It is asked twice before each sleep of the wait.)
            assert!(asked.get() < 10, "{} times", asked.get());
        }
    }
}

/// One that starts between two looks at it is not taken for one that has
/// stopped: all of it plays.
#[test]
fn another_rate_waits_for_an_output_that_is_starting() {
    let whole = straight(1..=6);
    for on in [true, false] {
        let mut host = Host::new(on);
        host.paced.set(true);
        host.starting.set(true);
        host.packets(1..=6);
        host.packets(OTHER_RATE..=OTHER_RATE + 1);
        host.end();
        let (played, all) = (host.played(), 6 * PACKET);
        assert_eq!(played.len(), 2, "{on}");
        assert!(played[0].len() >= all, "{on}: {}", played[0].len());
        assert!(played[0][..all] == whole[..all], "{on}");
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
