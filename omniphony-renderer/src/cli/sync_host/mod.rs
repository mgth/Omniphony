//! The render host: what `orender render` runs
//! (`docs/latency-regulation.md`).
//!
//! ```text
//! capture (pipe reader, PipeWire sink, file) ─► engine thread: IEC 61937 deframe
//!        ─► Engine (decode + render) ─► ring ─► OutputCore ─► device
//!        └─ arrival time + frames ─► SourceTap ─────┘
//! ```
//!
//! The source has a clock of its own (`follow`: a pipe written in real time,
//! whose clock is the arrival of its bytes; `own`: the PipeWire sink the
//! renderer drives) or none (`none`: a file, a writer faster than real time,
//! which the device then paces). With a clock, the output resamples to hold
//! a fixed end-to-end latency against it. Each stream is an epoch with its
//! own ring and output, so nothing carries over from one to the next.
//!
//! The frames counted in (`N_in`) are counted in transport time: the carrier
//! bytes that have arrived, from the first burst, at the carrier's rate (the
//! `own` sink knows it from its format, a pipe from the IEC 61937 data type).
//! A pipe whose carrier is unknown (DTS-HD, raw PCM) counts the frames pushed
//! into the ring plus the codec's constant decoder hold instead, at the
//! arrival of the bytes that completed them: exact in rate, but the decoder's
//! burst granularity shows as up to a chunk of arrival lateness.
//!
//! With the OSC server on (`--osc`, or the config's `render.osc`), the host
//! publishes the latency it holds, the latency it measures and the servo's
//! quantities ([`telemetry`], `docs/archive/resampling-rework-plan.md` §16),
//! and takes its settings from its clients ([`controls`]).
//!
//! The output is PipeWire's on Linux and cpal's (ASIO or WASAPI, CoreAudio)
//! on Windows and macOS, or a file; the input is a pipe (a FIFO, a named pipe
//! on Windows), a file, or, on Linux, the PipeWire sink.

mod controls;
mod pcm;
mod telemetry;

use audio_input::cycle_wait;
#[cfg(target_os = "linux")]
use audio_input::own_sink;
use audio_input::reader;

use self::cycle_wait::paced_level;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use audio_output::sync_output::{
    ChannelMap, OutputCore, OutputCoreConfig, SourceTap, SyncOutput, SyncOutputConfig,
    SyncSnapshot, SyncTelemetry, negotiate,
};
use audio_rt::{Producer, frame_ring};
use audio_sync::{Accounting, DiscontinuityEvent, DiscontinuityReason, InFlightAudit, Stage};
use bridge_api::RInputTransport;
use orender_engine::OscSettings;
use orender_engine::engine::{Engine, HostSetup, RenderedAudio};
use renderer::live_params::OutputChannelMapping;
use spdif::SpdifParser;

use crate::cli::decode::idle_feed::{IdleFeedInputs, IdleFeeder};
use audio_input::InputMode;
use audio_output::control::SourceClock;
use audio_output::sync_output::reference_now_s;
use audio_output::{CafChannelDesc, FileAudioWriter, FileSinkFormat};
pub use controls::Controls;
use controls::OutputSettings;
use reader::{CarrierFormat, ReaderMsg, Transport, spawn_file_reader, spawn_reader};
use telemetry::HostTelemetry;

/// Latency held when neither the command line nor the config names one (ms).
const DEFAULT_TARGET_LATENCY_MS: f64 = 150.0;

/// The realign threshold (ms): the config's `render.realign_threshold_ms`,
/// else the default.
pub fn resolve_realign_threshold_ms(config: Option<f32>) -> f64 {
    f64::from(config.unwrap_or(audio_output::control::DEFAULT_REALIGN_THRESHOLD_MS))
}

/// The source clock asked for: the config's `render.source_clock`, else the
/// input's own. A name this build does not know is the input's own too.
pub fn resolve_source_clock(config: Option<&str>) -> SourceClock {
    config
        .and_then(SourceClock::from_name)
        .unwrap_or(SourceClock::Auto)
}

/// The end-to-end latency to hold (ms): the flag, else the config's
/// `render.latency_target`, else [`DEFAULT_TARGET_LATENCY_MS`].
pub fn resolve_target_latency_ms(flag: Option<f64>, config: Option<u32>) -> f64 {
    flag.or(config.map(f64::from))
        .unwrap_or(DEFAULT_TARGET_LATENCY_MS)
}

/// The rate the engine is built at: what it renders before a stream sets its
/// own (the render follows the stream's rate, and so does the output).
const ENGINE_RATE: u32 = 48_000;
/// Ring capacity: comfortably above any latency target.
const RING_SECONDS: f64 = 4.0;
/// The device's quantum is asked for as a duration: this many frames at
/// this rate, whatever the device's own rate.
const QUANTUM_RATE: u32 = 48_000;

/// The low point of what is in flight is taken over this long (s): longer
/// than any decoder's batch (TrueHD delivers every 20 ms).
const AUDIT_WINDOW_S: f64 = 0.2;
/// A change of what is in flight below this is nothing (frames).
const AUDIT_TOLERANCE_FRAMES: f64 = 8.0;
/// The longest gap in the source that is filled with silence (s). A longer
/// one is a stream that stopped: its count starts over when it resumes.
const MAX_GAP_FILL_S: f64 = 1.0;
/// `RenderedAudio::sample_pos` of a block the host made itself (silence for
/// a gap, the cycle that ends a stream): it has no place on the engine's
/// timeline.
const FILL_POS: u64 = u64::MAX;

/// Constant decoder hold (frames) by IEC 61937 data type (spike S4 §2).
/// E-AC-3 with objects holds nothing but cannot be told apart at this level;
/// slice 4d counts in transport time and makes this table unnecessary.
fn decoder_hold_frames(data_type: u8) -> u64 {
    match data_type {
        1 | 21 => 1536, // AC-3, E-AC-3
        11..=13 => 512, // DTS core
        _ => 0,         // TrueHD/MAT (22), DTS-HD (17), raw
    }
}

/// IEC 61937 carrier (frame rate, channels) a player writing a pipe uses for
/// a data type, as mpv's spdif wrapper sets it up. The rate is the nominal
/// one, for the log: the count goes by [`content_per_carrier_frame`]. DTS-HD
/// (17) is left out: HRA rides 2 channels and MA 8, which the burst alone
/// does not tell.
fn pipe_carrier(data_type: u8) -> Option<(u32, u32)> {
    match data_type {
        1 | 11..=13 => Some((48_000, 2)), // AC-3, DTS core
        21 => Some((192_000, 2)),         // E-AC-3
        22 => Some((192_000, 8)),         // TrueHD/MAT
        _ => None,
    }
}

/// Source frames one frame of a carrier stands for, for a stream rendered at
/// `stream_rate`; `None` while that rate is needed and not known yet (no
/// block rendered).
///
/// The IEC 61937 framing fixes it for the core codecs, whatever rate the
/// player declares for the carrier (mpv declares 192 kHz for every E-AC-3
/// and TrueHD stream): an AC-3 or DTS burst spans as many carrier frames as
/// it holds samples, an E-AC-3 one four times as many. A MAT frame holds
/// 1/200 s of the top rate of the content's family. Anything else (DTS-HD,
/// linear PCM) lasts on its carrier what it lasts played.
fn content_per_carrier_frame(
    tr: Transport,
    data_type: Option<u8>,
    stream_rate: Option<u32>,
) -> Option<f64> {
    match (tr.format, data_type) {
        (CarrierFormat::Iec958, Some(1 | 11..=13)) => Some(1.0),
        (CarrierFormat::Iec958, Some(21)) => Some(0.25),
        (CarrierFormat::Iec958, Some(22)) => stream_rate.map(|rate| {
            let family_top = if rate % 11_025 == 0 { 176_400 } else { 192_000 };
            f64::from(rate) / f64::from(family_top)
        }),
        _ => stream_rate.map(|rate| f64::from(rate) / f64::from(tr.rate.max(1))),
    }
}

/// What the clients have been told of an epoch's output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputReport {
    /// Opened, not seen playing yet.
    Pending,
    Playing,
    /// Not playing: said so.
    Missing,
}

/// How long an output may take to start playing before the clients are told
/// it is not (a device that is not there leaves the stream waiting for it).
const OUTPUT_WAIT: Duration = Duration::from_secs(2);

/// How often the devices are listed while the output is not playing, to see
/// the one asked for come back.
const OUTPUT_POLL: Duration = Duration::from_secs(3);

/// An output that is not playing, watched until its device is there again:
/// a DAC switched on after the renderer, a headset that reconnects. The
/// stream PipeWire refused for a missing target is not linked later, and a
/// cpal device that could not be opened is not opened again by itself.
struct OutputWatch {
    next_poll: Instant,
    /// The device was seen missing since the output stopped: its return is
    /// what reopens the output. One that was there all along failed for
    /// another reason, which opening it again would only repeat; except one
    /// that failed to open again after asking for its stream to be rebuilt
    /// (`Epoch::reopen_failed`), which is taken as if it had been missing.
    seen_absent: bool,
    /// That retry was set up.
    retry_armed: bool,
    /// Where an open would play at the last poll
    /// (`controls::output_device_for`), once polled.
    last_device: Option<Option<String>>,
}

impl OutputWatch {
    /// Take in where an open would play now (`device`: the device's name,
    /// `None` when there is none), and say whether there is a device. A
    /// device other than at the last poll (the default endpoint changed
    /// while none is named) counts as the old one gone and this one come:
    /// it reopens the output even though the list never emptied, as a
    /// default switched to an endpoint the output cannot open and back
    /// would otherwise leave it silent.
    fn observe(&mut self, device: Option<String>) -> bool {
        let present = device.is_some();
        if !present
            || self
                .last_device
                .as_ref()
                .is_some_and(|last| *last != device)
        {
            self.seen_absent = true;
        }
        self.last_device = Some(device);
        present
    }

    /// The device asked for its stream to be rebuilt and could not be
    /// opened then (`Epoch::reopen_failed`): it is tried once more, a poll
    /// after `now`, as if it had been gone. Once per watch.
    fn arm_retry(&mut self, now: Instant) {
        if !self.retry_armed {
            self.retry_armed = true;
            self.seen_absent = true;
            self.next_poll = now + OUTPUT_POLL;
        }
    }

    /// That retry was made on the device last observed and did not open it:
    /// it is used up. Only that device gone and back, or another one in its
    /// place, opens the output again; the same device a poll later does not.
    fn retry_failed(&mut self) {
        self.seen_absent = false;
    }
}

/// What an epoch plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EpochKind {
    /// A stream of the capture.
    Stream,
    /// Nothing: silence the host feeds on its own clock while a speaker or
    /// object test is armed, for the render to inject the test into.
    Idle,
}

/// What a rendered block is made of, and so what an output is opened for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BlockFormat {
    /// The stream's rate, which the render follows (Hz).
    rate: u32,
    /// The output's width: the layout's speakers, or the binaural pair.
    channels: usize,
}

/// The device side of an epoch: opened for the format of the first block
/// rendered, and again when that format changes (another stream rate, the
/// output switched between speakers and headphones) or when the channel
/// mapping does.
struct Device {
    producer: Producer,
    output: SyncOutput,
    /// The host the device belongs to, where a platform has several.
    host: Option<&'static str>,
    format: BlockFormat,
    mapping: OutputChannelMapping,
    /// The rate the device runs at: the stream's, or the one asked for.
    device_rate: u32,
    /// Included in the device's reported demand, in source frames.
    lookahead: f64,
    /// The device asked for its stream to be built again too often: the
    /// stream is kept as it is until [`INVALIDATION_WINDOW`] has room (said
    /// once).
    invalidation_deferred: bool,
}

/// How many times a device may have its stream built again in any
/// [`INVALIDATION_WINDOW`]; a request past that waits, the stream kept as it
/// is, until the oldest rebuild leaves the window. A device that asks again
/// after each rebuild (an externally clocked interface that keeps reverting
/// its rate) would otherwise have it rebuilt, its ring flushed and the servo
/// restarted, every half second; one that asked a few times in a row (the
/// default endpoint switched back and forth) is still followed, later.
const INVALIDATION_REOPENS: usize = 3;
const INVALIDATION_WINDOW: Duration = Duration::from_secs(30);

/// Whether a request to build the stream again is followed `now`, given the
/// earlier rebuilds in `reopens` (counted in when it is).
fn invalidation_reopen_allowed(reopens: &mut Vec<Instant>, now: Instant) -> bool {
    reopens.retain(|at| now.duration_since(*at) < INVALIDATION_WINDOW);
    if reopens.len() >= INVALIDATION_REOPENS {
        return false;
    }
    reopens.push(now);
    true
}

/// The file the run writes. One for the run, shared by its epochs: a capture
/// holds every stream of the run, and a regular file opened again would
/// start over.
type FileOut = Rc<RefCell<FileState>>;

/// See [`FileOut`]. The writer is opened for the first block's format. A
/// block in another format (a stream at another rate, another output width)
/// cannot continue what is there: the samples are written as they come, so
/// they would sit under a header that describes the ones before them. That
/// block starts the file over.
struct FileState {
    destination: String,
    container: FileSinkFormat,
    open: Option<(FileAudioWriter, BlockFormat)>,
}

impl FileState {
    /// The file `output` asks for, if it is one.
    fn for_output(output: &OutputKind) -> Option<FileOut> {
        match output {
            OutputKind::Device => None,
            OutputKind::File {
                destination,
                format,
            } => Some(Rc::new(RefCell::new(FileState {
                destination: destination.clone(),
                container: *format,
                open: None,
            }))),
        }
    }

    /// Write a block. `speakers` gives the speakers' positions (azimuth,
    /// elevation, distance) when the render is one of a speaker array.
    fn write(
        &mut self,
        format: BlockFormat,
        samples: &[f32],
        speakers: impl FnOnce() -> Option<Vec<[f32; 3]>>,
    ) -> Result<()> {
        if self.destination.is_empty() {
            anyhow::bail!("the output is a file and none is named (`output_file`)");
        }
        if self.open.as_ref().is_none_or(|(_, open)| *open != format) {
            if let Some((mut writer, was)) = self.open.take() {
                log::warn!(
                    "sync host: {} Hz x {} cannot continue the {} Hz x {} capture in '{}': \
                     starting the file over",
                    format.rate,
                    format.channels,
                    was.rate,
                    was.channels,
                    self.destination
                );
                let _ = writer.flush();
            }
            // A CAF capture of a speaker-array render says where its
            // speakers are.
            let speakers = speakers()
                .filter(|positions| positions.len() == format.channels)
                .map(|positions| {
                    positions
                        .into_iter()
                        .map(|[azimuth, elevation, distance]| {
                            CafChannelDesc::spherical(azimuth, elevation, distance)
                        })
                        .collect()
                });
            let writer = FileAudioWriter::new(
                &self.destination,
                self.container,
                format.rate,
                format.channels as u32,
                speakers,
            )
            .with_context(|| {
                format!(
                    "opening the audio output destination '{}'",
                    self.destination
                )
            })?;
            self.open = Some((writer, format));
        }
        let (writer, _) = self.open.as_mut().context("the writer just opened")?;
        writer
            .write_samples(samples)
            .with_context(|| format!("writing '{}'", self.destination))
    }

    fn flush(&mut self) {
        if let Some((writer, _)) = self.open.as_mut()
            && let Err(e) = writer.flush()
        {
            log::error!("sync host: flushing the output file: {e}");
        }
    }
}

/// One stream's playback: ring, clock tap and output stream.
struct Epoch {
    kind: EpochKind,
    /// The device's ring and stream, once a block has said what to open it
    /// for; always `None` when the output is a file.
    device: Option<Device>,
    /// The device could not be opened, or its stream failed and was released
    /// ([`Self::release_failed_output`]): not tried again for this epoch (the
    /// host opens another epoch when the device is there again).
    device_failed: bool,
    /// The device asked for its stream to be built again and could not be
    /// opened then (a driver still reconfiguring): the host tries again
    /// once it lists the device, without waiting to see it gone first.
    reopen_failed: bool,
    /// The next open follows [`Self::follow_invalidation`].
    reopening_after_invalidation: bool,
    /// The file the run writes, when the output is one.
    file: Option<FileOut>,
    /// The stream's rate, once a block has been rendered: what its frames
    /// are counted at on the transport.
    stream_rate: Option<u32>,
    tap: Arc<SourceTap>,
    telemetry: Arc<SyncTelemetry>,
    /// The device paces the source: rendered blocks wait in `pending` until
    /// the ring is below `pace_limit_frames` (or what the device needs, when
    /// that is more: [`paced_level`]), and nothing is dropped.
    paced: bool,
    pace_limit_frames: usize,
    /// Highest paced buffer override reported for this device.
    reported_pace_limit: usize,
    /// Rendered blocks not in the ring yet, each with the frames of it
    /// already pushed.
    pending: VecDeque<(RenderedAudio, usize)>,
    /// The stream is over: the epoch closes once `pending` is empty and what
    /// is in the ring has played.
    finishing: bool,
    hold: u64,
    parser: SpdifParser,
    is_spdif: Option<bool>,
    pushed_frames: u64,
    dropped_frames: u64,
    /// Where the transport count starts: a byte offset and the source frames
    /// counted up to it. The first burst the parser found is frame 0 of the
    /// epoch; a pipe's carrier change rebases it.
    transport_base: Option<(u64, f64)>,
    last_transport: Option<Transport>,
    /// The capture's byte count where this epoch's first chunk started: 0
    /// for a stream the epoch saw open, more for one picked up on the way.
    transport_origin: Option<u64>,
    /// `follow` source on a pipe: the carrier (frame rate, channels) its
    /// bytes are counted on, set from the data type of its bursts. `None`
    /// counts decoded frames instead.
    pipe_carrier: Option<(u32, u32)>,
    pipe_carrier_known: bool,
    /// IEC 61937 data type of the last burst: a change is a new stream.
    data_type: Option<u8>,
    /// A burst has given audio since the count last started: what
    /// [`counts_from`] asks.
    burst_decoded: bool,
    parser_bytes: u64,
    /// Where on the transport the bytes the parser was last reset on start:
    /// a burst's place is this plus the parser's own count.
    parser_origin: u64,
    /// How far the stream is covered on its transport, to find its gaps.
    coverage: Coverage,
    /// The fraction of a frame the last gap fill left over.
    fill_carry: f64,
    /// Frames to drop from what the decoder delivers next: what a burst cut
    /// short holds beyond the time it was given on the transport.
    trim_frames: u64,
    /// Frames the full ring refused since the device was opened: delivered
    /// by the decoder all the same.
    refused_frames: u64,
    /// Finds the frames a stage lost or made up without saying so.
    audit: InFlightAudit,
    accounting: Accounting,
    /// What was lost or made up, for the host to log and count.
    events: Vec<DiscontinuityEvent>,
    /// The render's own delay (frames) the source's count allows for;
    /// `None` until it was first read.
    render_delay: Option<u64>,
    /// A ring frame and the engine's sample that sits there: where the
    /// listener is on the engine's timeline, from where it is in the ring.
    anchor: Option<(u64, u64)>,
    started: Instant,
    /// When the device was last opened: how long it has had to start.
    device_opened: Instant,
    /// The servo's last state on each device this epoch closed on the way
    /// (the output reopened for another format): the host adds their counts
    /// to its totals.
    closed: Vec<SyncSnapshot>,
    /// The output file could not be written: the run ends on it.
    fatal: Option<anyhow::Error>,
    /// What the clients were last told of this epoch's output.
    output_report: OutputReport,
    /// Set at end of stream: the epoch is dropped once what it queued has
    /// played. The engine thread never waits for it.
    ending_at: Option<Instant>,
    write_error_logged: bool,
    /// A PCM chunk on another channel count than the fixed input map's was
    /// refused, and said so.
    pcm_shape_logged: bool,
    /// `ORENDER_SYNC_TRACE`: one stderr line per chunk (arrival time, bytes
    /// so far, frames pushed so far), for studying a source's delivery.
    trace: bool,
    bytes_in: u64,
}

/// Where the stream comes from, and with it the source clock.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// A pipe a player writes on its own clock (`follow`).
    Pipe { path: PathBuf, drain: bool },
    /// orender's own PipeWire sink, on orender's clock (`own`).
    OwnSink {
        node_name: String,
        description: String,
        /// `priority.session`, if set.
        session_priority: Option<u32>,
        /// A carrier sink of this many channels: bursts on linear PCM, and
        /// never audio (`docs/iamf-transport-plan.md`).
        carrier_channels: Option<u16>,
    },
    /// A regular file, or standard input (`-`): one stream read to its end,
    /// with no clock (`none`).
    File { path: PathBuf },
}

/// The name and description the `own` sink is published under when the
/// config names none.
pub const DEFAULT_SINK_NODE: &str = "omniphony";
pub const DEFAULT_SINK_DESCRIPTION: &str = "Omniphony Bridge Input";

/// The input as it is asked for: the mode, and the sink's identity when one
/// is named. What the config states and what a client writes, not what a
/// run resolved it to (an offline render reads its file whatever this says).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputRequest {
    pub mode: InputMode,
    pub node: Option<String>,
    pub description: Option<String>,
    /// The sink as a carrier sink of this many channels.
    pub carrier_channels: Option<u16>,
}

impl InputRequest {
    /// The source this asks for. `path` is what a `pipe_bridge` input reads;
    /// `session_priority` is the sink's, when it has one.
    pub fn source(
        &self,
        path: Option<PathBuf>,
        drain: bool,
        session_priority: Option<u32>,
    ) -> Result<Source> {
        match self.mode {
            InputMode::Pipewire => Ok(Source::OwnSink {
                node_name: self
                    .node
                    .clone()
                    .unwrap_or_else(|| DEFAULT_SINK_NODE.to_string()),
                description: self
                    .description
                    .clone()
                    .unwrap_or_else(|| DEFAULT_SINK_DESCRIPTION.to_string()),
                session_priority,
                carrier_channels: self.carrier_channels,
            }),
            InputMode::Bridge => {
                let path = path.context(
                    "no input given. orender renders one stream: a file, a named pipe, \
                     or `-` for stdin (`orender render <INPUT>`).",
                )?;
                Ok(Source::of_path(path, drain))
            }
        }
    }
}

impl Source {
    /// What reading `path` is: a regular file and standard input (`-`) are
    /// read to their end, with no clock; anything else is a pipe (created
    /// when missing) that writers come to.
    pub fn of_path(path: PathBuf, drain: bool) -> Self {
        if path.as_os_str() == "-" || path.is_file() {
            Source::File { path }
        } else {
            Source::Pipe { path, drain }
        }
    }

    /// The sink's `priority.session`, when this is one that has it.
    fn session_priority(&self) -> Option<u32> {
        match self {
            Source::OwnSink {
                session_priority, ..
            } => *session_priority,
            _ => None,
        }
    }

    /// Whether the device paces this source under the clock asked for: it
    /// has no clock of its own, so playback runs at the device's pace and the
    /// source is held back. Always for a file; for a pipe when its writer is
    /// said to have none (`none`: faster than real time); never for the sink,
    /// which the renderer drives. A clock the input cannot have is the
    /// input's own instead.
    fn device_paced(&self, clock: SourceClock) -> bool {
        match self {
            Source::File { .. } => true,
            Source::Pipe { .. } => clock == SourceClock::None,
            Source::OwnSink { .. } => false,
        }
    }

    /// Whether the source's clock is read from the arrival of its bytes.
    fn follows_the_writer(&self, clock: SourceClock) -> bool {
        matches!(self, Source::Pipe { .. }) && !self.device_paced(clock)
    }

    /// Whether `a` and `b` play this source the same way: they differ at
    /// most by a source clock that makes no difference for it.
    fn same_playback(&self, a: &OutputSettings, b: &OutputSettings) -> bool {
        let same_clock = self.device_paced(a.source_clock) == self.device_paced(b.source_clock)
            && self.follows_the_writer(a.source_clock) == self.follows_the_writer(b.source_clock);
        same_clock
            && OutputSettings {
                source_clock: b.source_clock,
                ..a.clone()
            } == *b
    }
}

/// Where the rendered audio goes.
#[derive(Debug, Clone, PartialEq)]
pub enum OutputKind {
    /// The audio device, through the sync output.
    Device,
    /// A file, a FIFO or standard output (`-`): no device and no clock, the
    /// samples are written as they are rendered.
    File {
        destination: String,
        format: FileSinkFormat,
    },
}

/// Everything a run of the host is given: what `render` resolves from its
/// arguments and the config. The latency, the
/// loop settings and the output device are what the run starts with: OSC
/// clients change them while it runs ([`controls`]).
#[derive(Debug, Clone)]
pub struct HostConfig {
    pub config_path: Option<PathBuf>,
    /// The config as the host resolved it (the file with its own flags
    /// folded in), with whether a live-handoff sidecar came with it; `None`
    /// lets the engine read `config_path` itself.
    pub resolved_config: Option<(renderer::config::Config, bool)>,
    /// A speaker layout file that overrides the config's.
    pub speaker_layout: Option<PathBuf>,
    /// The channel render mode a host pins, over the config's.
    pub channel_render_mode: Option<renderer::live_params::ChannelRenderMode>,
    /// The decoder bridges, in load order; empty takes the config's, else
    /// auto-discovery (as [`Engine::from_paths`]).
    pub bridge_paths: Vec<PathBuf>,
    /// The source the run starts on. A client can ask for another while it
    /// runs (`input_request` is where its controls start from).
    pub source: Source,
    /// The input as the config states it: what the input controls start
    /// from, so that a Save writes back what was read.
    pub input_request: InputRequest,
    /// The path the run was given as its INPUT, if any: what a switch to
    /// `pipe_bridge` reads until a client names another.
    pub input_path: Option<PathBuf>,
    /// Whether a pipe's stale content is drained when it is opened.
    pub drain_pipe: bool,
    /// End-to-end latency to hold (ms).
    pub target_latency_ms: f64,
    /// Phase-loop bandwidth (Hz); `None` is the source's own default.
    pub loop_bandwidth_hz: Option<f64>,
    /// Latency error beyond which the output realigns (ms).
    pub realign_threshold_ms: f64,
    /// PipeWire sink to play into (pinned); `None` is the session's choice.
    pub output_target: Option<String>,
    /// Rate the device is opened at (Hz); `None` is each stream's own.
    pub output_rate_hz: Option<u32>,
    /// Where the rendered audio goes as the run starts. A client can ask for
    /// the other kind, or another file, while it runs.
    pub output: OutputKind,
    /// The file the config names for the `file` backend, if any: what a
    /// switch to it writes until a client names another.
    pub output_file: Option<String>,
    /// A precomputed VBAP table to load, and whether the objects' positions
    /// are logged: the renderer settings that are the command line's alone.
    pub vbap_table: Option<PathBuf>,
    pub log_object_positions: bool,
    /// The clock the source is taken to run on, as asked for.
    pub source_clock: SourceClock,
    /// Stay up after a stream ends, for the next one. Without it the run
    /// ends with the first stream.
    pub continuous: bool,
    /// An offline render (a file in, a file out, once): nothing waits on the
    /// output, so the render holds a frame for what it needs instead of
    /// building it in the background.
    pub offline: bool,
    /// PipeWire quantum requested (frames).
    pub quantum: u32,
    pub osc: OscSettings,
    /// Stop after this many seconds (tests).
    pub seconds: Option<f64>,
    /// Print the servo telemetry every this many seconds (0 = never).
    pub report_every: f64,
}

/// What outlives a run of the host: the capture.
///
/// A restart from the config builds a new engine, but the pipe must not lose
/// its reader meanwhile (its writer would be killed by `SIGPIPE`), nor the
/// sink leave the graph (its player would be moved elsewhere). The capture
/// is kept as long as the next run asks for the same one.
#[derive(Default)]
pub struct HostSession {
    capture: Option<(CaptureKey, reader::Capture)>,
}

/// What a capture was opened with: a change in any of it opens another.
#[derive(Debug, Clone, PartialEq)]
struct CaptureKey {
    source: Source,
    /// The quantum the `own` sink asks for; the pipe has none. (The latency
    /// it advertises is not here: the sink advertises a new one in place.)
    sink_quantum: u32,
}

impl CaptureKey {
    fn of(source: &Source, config: &HostConfig) -> Self {
        let own = matches!(source, Source::OwnSink { .. });
        Self {
            source: source.clone(),
            sink_quantum: if own { config.quantum } else { 0 },
        }
    }
}

impl HostSession {
    /// Open the capture of `source`: the one already running when it is the
    /// same, with what it queued meanwhile discarded; else a new one in its
    /// place, with all it reads. A sink replaces the one running only once that one is closed
    /// (it must leave the graph before one of the same name joins it); a
    /// pipe or a file is opened first, so that one that cannot be opened
    /// leaves what runs as it is.
    fn open(&mut self, source: &Source, config: &HostConfig) -> Result<()> {
        let key = CaptureKey::of(source, config);
        // A file is read once: a run on the same file reads it again.
        let reusable = !matches!(source, Source::File { .. });
        if reusable && self.capture.as_ref().is_some_and(|(k, _)| *k == key) {
            log::info!("sync host: keeping the capture open");
            // What it queued while no run was taking it is not this run's.
            self.current()?.discard_pending();
        } else {
            let capture = match source {
                Source::File { path } => spawn_file_reader(path)
                    .with_context(|| format!("opening the input {}", path.display()))?,
                Source::Pipe { path, drain } => spawn_reader(path.clone(), *drain)
                    .with_context(|| format!("opening the pipe {}", path.display()))?,
                #[cfg(target_os = "linux")]
                Source::OwnSink {
                    node_name,
                    description,
                    session_priority,
                    carrier_channels,
                } => {
                    self.capture = None;
                    own_sink::spawn_own_sink(own_sink::OwnSinkConfig {
                        node_name: node_name.clone(),
                        description: description.clone(),
                        latency_ns: (config.target_latency_ms * 1e6) as i64,
                        quantum: config.quantum,
                        session_priority: *session_priority,
                        carrier_channels: carrier_channels.map(u32::from),
                    })
                    .with_context(|| format!("publishing the sink {node_name}"))?
                }
                #[cfg(not(target_os = "linux"))]
                Source::OwnSink { node_name, .. } => anyhow::bail!(
                    "the sink input ({node_name}) is PipeWire's: on this platform the input \
                     is a pipe or a file"
                ),
            };
            // (Nothing to discard: what a capture opened here has queued
            // already is the start of what this run plays, a file's first
            // bytes among it.)
            self.capture = Some((key, capture));
        }
        Ok(())
    }

    fn is_open(&self) -> bool {
        self.capture.is_some()
    }

    /// The capture that is open.
    fn current(&self) -> Result<&reader::Capture> {
        let (_, capture) = self.capture.as_ref().context("no capture is open")?;
        Ok(capture)
    }
}

/// How a run of the host ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRun {
    pub exit: HostExit,
    /// The bridges in force when it ended: a live change of the bridge path
    /// is what a restart from the config must load.
    pub bridge_paths: Vec<PathBuf>,
}

/// Why a run of the host ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostExit {
    /// The capture ended or the time given ran out.
    Finished,
    /// The process was asked to stop.
    Shutdown,
    /// A reload of the config was asked for: the caller builds a new run.
    RestartFromConfig,
}

/// Run the host until its capture ends, its time runs out, or the process is
/// asked to stop or to restart from the config. `session` carries the
/// capture from one run to the next.
pub fn run(config: &HostConfig, session: &mut HostSession) -> Result<HostRun> {
    let mut engine = match &config.resolved_config {
        Some((resolved, live_restored)) => Engine::from_host(HostSetup {
            config_yaml_path: config.config_path.as_deref(),
            config: Some(resolved.clone()),
            live_restored: *live_restored,
            speaker_layout_path: config.speaker_layout.as_deref(),
            bridge_paths: &config.bridge_paths,
            input_codec: None,
            sample_rate: ENGINE_RATE,
            vbap_table: config.vbap_table.clone(),
            log_object_positions: config.log_object_positions,
        }),
        None => Engine::from_paths(
            config.config_path.as_deref(),
            config.speaker_layout.as_deref(),
            &config.bridge_paths,
            None,
            ENGINE_RATE,
        ),
    }
    .context("building the render engine")?;
    if let Some(mode) = config.channel_render_mode {
        engine.renderer_control().live.write().channel_render_mode = mode;
    }
    if config.offline {
        engine.set_synchronous_stage_builds(true);
    }
    let controls = Controls::new(config, engine.renderer_control());
    let mut settings = controls.settings();
    log::info!(
        "sync host: target {} ms, output {}",
        settings.target_ms,
        settings
            .output_target
            .as_deref()
            .unwrap_or("<session default>")
    );

    if let Some(options) = config.osc.options() {
        log::info!("sync host: OSC on {}:{}", options.host, options.port_out);
        engine
            .enable_osc_with_host(options, Some(controls.handler()))
            .context("starting the OSC server")?;
    }
    let mut telemetry = HostTelemetry::new(settings.target_ms);
    let mut idle_feeder = IdleFeeder::default();
    // The capture is done (a file read to its end): nothing more will come.
    let mut capture_gone = false;
    // A stream has ended: without `continuous`, the run ends with it.
    let mut stream_ended = false;
    // The output is not playing: its device is watched for.
    let mut output_watch: Option<OutputWatch> = None;
    // When an output's stream was last built again at its device's request
    // (`Epoch::follow_invalidation`), the latest last. Kept across epochs:
    // the retry after a failed reopen opens a new one.
    let mut invalidation_reopens: Vec<Instant> = Vec::new();

    // The path the run was given is the input path a client is shown and a
    // Save writes.
    if let Some(path) = &config.input_path {
        engine
            .renderer_control()
            .set_input_path(Some(path.display().to_string()));
    }
    let mut source = config.source.clone();
    session.open(&source, config)?;
    let mut capture = session.current()?;
    // The file the run writes, while its output is one: kept across the
    // epochs (a capture holds every stream), replaced when the output is.
    let mut file_out = FileState::for_output(&settings.output);
    let env = EpochEnv {
        config,
        controls: &controls,
    };
    sys::notify_ready();
    let started = Instant::now();
    let mut epoch: Option<Epoch> = None;
    let mut next_report = config.report_every;

    let exit = loop {
        if sys::ShutdownHandle::is_requested() {
            break HostExit::Shutdown;
        }
        if sys::ShutdownHandle::is_restart_from_config_requested() {
            break HostExit::RestartFromConfig;
        }
        if sys::shutdown::is_standby_requested() {
            sys::shutdown::take_standby_request();
            // The audio output goes with the port: the player that asked for
            // it plays through its own.
            if let Some(mut ep) = epoch.take() {
                close_epoch(&mut telemetry, &mut ep);
            }
            stand_by(&mut engine, capture);
            continue;
        }
        if let Some(limit) = config.seconds
            && started.elapsed().as_secs_f64() >= limit
        {
            break HostExit::Finished;
        }
        // An Apply of the input: the capture asked for replaces the one
        // running, in place. The engine and the output settings stay.
        if controls.take_input_apply() {
            let path = engine
                .renderer_control()
                .input_path()
                .map(PathBuf::from)
                .or_else(|| config.input_path.clone());
            let wanted =
                controls
                    .input_request()
                    .source(path, config.drain_pipe, source.session_priority());
            match wanted {
                Ok(wanted)
                    if CaptureKey::of(&wanted, config) == CaptureKey::of(&source, config) =>
                {
                    controls.input_applied(&source);
                }
                Ok(wanted) => {
                    log::info!("sync host: input {source:?} -> {wanted:?}");
                    let opened = session.open(&wanted, config);
                    // The stream playing was the old capture's: it ends
                    // with it, and goes on when that capture still runs.
                    if (opened.is_ok() || !session.is_open())
                        && let Some(mut ep) = epoch.take()
                    {
                        close_epoch(&mut telemetry, &mut ep);
                    }
                    match opened {
                        Ok(()) => {
                            source = wanted;
                            controls.input_applied(&source);
                            capture_gone = false;
                            stream_ended = false;
                        }
                        Err(e) => {
                            // Still on the capture that ran (opened again
                            // if it had to be closed first), with why the
                            // other one could not be had.
                            log::error!("sync host: {e:#}");
                            if !session.is_open() {
                                session.open(&source, config)?;
                            }
                            controls.input_applied(&source);
                            controls.input_failed(format!("{e:#}"));
                        }
                    }
                    capture = session.current()?;
                }
                Err(e) => controls.input_failed(format!("{e:#}")),
            }
        }
        // What a client asked for since the last turn. The stream playing is
        // closed; its next chunk opens it again with the new settings, as
        // for a run that takes a running stream over.
        let wanted = controls.settings();
        if wanted != settings && source.same_playback(&settings, &wanted) {
            // Another clock asked for where the input has only one (the
            // renderer's own on its sink, the device's for a file): nothing
            // to reopen.
            log::info!(
                "sync host: source clock {:?} asked for, no change for this input",
                wanted.source_clock
            );
            settings = wanted;
        } else if wanted != settings {
            log::info!("sync host: output settings changed: {wanted:?}");
            if wanted.target_ms != settings.target_ms {
                telemetry.set_configured_target(wanted.target_ms);
                controls.held_target(None);
            }
            if wanted.output != settings.output {
                if let Some(file) = &file_out {
                    file.borrow_mut().flush();
                }
                file_out = FileState::for_output(&wanted.output);
            }
            settings = wanted;
            // Another output: the old one's requests to be rebuilt are not
            // counted against it.
            invalidation_reopens.clear();
            if let Some(mut ep) = epoch.take() {
                close_epoch(&mut telemetry, &mut ep);
            }
        }
        // What a block needs to open the output it is for.
        let ctx = PlayCtx {
            env: &env,
            file: file_out.as_ref(),
            source: &source,
            settings: &settings,
            target_ms: telemetry.held_target_ms(),
        };
        // The setpoint the player syncs to: the target, or what the servo
        // had to raise it to. (A store of the same value changes nothing.)
        capture.advertise_latency_ms(telemetry.held_target_ms());
        capture.set_paced(source.device_paced(settings.source_clock));
        if let Some(ep) = epoch.as_mut() {
            ep.follow_mapping(engine.output_channel_mapping());
            ep.follow_invalidation(&mut invalidation_reopens);
            ep.pump_pending(&mut engine);
            ep.finish_when_played(telemetry.held_target_ms());
        }
        if epoch
            .as_ref()
            .and_then(|ep| ep.ending_at)
            .is_some_and(|at| Instant::now() >= at)
            && let Some(mut ep) = epoch.take()
        {
            if let Some(file) = &ep.file {
                file.borrow_mut().flush();
            }
            close_epoch(&mut telemetry, &mut ep);
            log::info!(
                "sync host: {} after {:.1} s; {}",
                match ep.kind {
                    EpochKind::Stream => "stream ended",
                    EpochKind::Idle => "idle epoch closed",
                },
                ep.started.elapsed().as_secs_f64(),
                describe(&ep, &capture.stats)
            );
        }
        // Nothing left to play, and nothing more to come: the run is over,
        // unless it stays up for what a client may ask of it.
        if epoch.is_none() && (stream_ended || capture_gone) && !config.continuous {
            break HostExit::Finished;
        }
        // A paced source is held back here: while rendered audio waits for
        // room in the ring, nothing more is taken from it.
        let msg = if let Some(ep) = epoch.as_ref().filter(|ep| !ep.pending.is_empty()) {
            ep.wait_for_room();
            None
        } else if capture_gone {
            std::thread::sleep(Duration::from_millis(20));
            None
        } else {
            match capture.recv_timeout(Duration::from_millis(20)) {
                Ok(m) => Some(m),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    capture_gone = true;
                    None
                }
            }
        };
        match msg {
            Some(ReaderMsg::Start) => {
                // A new stream replaces whatever was still playing out.
                if let Some(mut ep) = epoch.take() {
                    close_epoch(&mut telemetry, &mut ep);
                }
                engine.reset();
                stream_ended = false;
                epoch = Some(open_epoch(EpochKind::Stream, file_out.as_ref()));
                log::info!("sync host: stream opened, new epoch");
            }
            Some(ReaderMsg::Chunk {
                t,
                bytes,
                transport,
                skipped,
            }) => {
                // No epoch for it: the stream was already running when this
                // run took the capture over (a restart from the config, the
                // end of a standby). It is picked up where it is.
                // (Or the idle feed was playing: the stream takes over.)
                if epoch.as_ref().is_none_or(|ep| ep.kind == EpochKind::Idle) {
                    if let Some(mut idle) = epoch.take() {
                        close_epoch(&mut telemetry, &mut idle);
                    }
                    engine.reset();
                    epoch = Some(open_epoch(EpochKind::Stream, file_out.as_ref()));
                    log::info!("sync host: stream already running, new epoch");
                }
                idle_feeder.note_real_frame(Instant::now());
                if let Some(ep) = epoch.as_mut() {
                    ep.last_transport =
                        transport_in_epoch(&mut ep.transport_origin, transport, bytes.len());
                    feed_chunk(&mut engine, ep, &ctx, t, &bytes, skipped);
                }
            }
            Some(ReaderMsg::End) => {
                stream_ended = true;
                // (An idle epoch is not the stream's to end.)
                if let Some(ep) = epoch
                    .as_mut()
                    .filter(|ep| ep.kind == EpochKind::Stream && !ep.finishing)
                {
                    finish_stream(&mut engine, ep, &ctx);
                }
            }
            None => {}
        }
        // With no stream playing, a speaker or object test is only heard if
        // something is rendered for it to be injected into: silence, paced on
        // the host's clock, through an epoch of its own.
        let stream_playing = epoch
            .as_ref()
            .is_some_and(|ep| ep.kind == EpochKind::Stream);
        if !stream_playing && settings.output == OutputKind::Device {
            let t = reference_now_s();
            match idle_feeder.poll(Instant::now(), &idle_feed_inputs(&engine)) {
                Some(chunk) => {
                    if epoch.is_none() {
                        engine.reset();
                        epoch = Some(open_epoch(EpochKind::Idle, None));
                        log::info!("sync host: test armed with nothing playing, idle epoch");
                    }
                    if let Some(ep) = epoch.as_mut().filter(|ep| ep.ending_at.is_none()) {
                        feed_silence(&mut engine, ep, &ctx, t, chunk.sample_count);
                    }
                }
                None if !idle_feeder.is_feeding() => {
                    // Disarmed: let what is queued play out, then close.
                    if let Some(ep) = epoch.as_mut().filter(|ep| ep.ending_at.is_none()) {
                        ep.ending_at = Some(
                            Instant::now()
                                + Duration::from_secs_f64(telemetry.held_target_ms() / 1e3 + 0.05),
                        );
                    }
                }
                None => {}
            }
        }
        if let Some(ep) = epoch.as_mut().filter(|ep| ep.ending_at.is_none()) {
            ep.report_output(&controls, &settings);
            ep.release_failed_output();
        }
        // An output that is not playing is opened again when its device is
        // back: the epoch is closed, and the stream's next chunk opens one.
        let lost = settings.output == OutputKind::Device
            && epoch
                .as_ref()
                .is_some_and(|ep| ep.ending_at.is_none() && ep.output_lost());
        if !lost {
            output_watch = None;
        } else {
            let now = Instant::now();
            // A device that could not be opened again after asking for its
            // stream to be rebuilt was there all along: it is tried once
            // more, a poll later (time for its driver to settle), if it is
            // listed then. The epoch that retry opens is an ordinary one.
            let reopen_failed = epoch.as_ref().is_some_and(Epoch::reopen_failed);
            let watch = output_watch.get_or_insert(OutputWatch {
                next_poll: now,
                seen_absent: false,
                retry_armed: false,
                last_device: None,
            });
            if reopen_failed {
                watch.arm_retry(now);
            }
            if now >= watch.next_poll {
                watch.next_poll = now + OUTPUT_POLL;
                let target = settings.output_target.as_deref();
                let present = watch.observe(controls::output_device_for(target));
                if let Some(ep) = epoch.as_mut().filter(|ep| ep.holds_for_retry()) {
                    // What a paced source rendered waited for this retry:
                    // it plays on the device if it opens.
                    if present {
                        log::info!(
                            "sync host: opening {} again for the audio held for it",
                            target.unwrap_or("the output device")
                        );
                        let tried = ep.retry_held(&mut engine, &ctx);
                        if !ep.output_lost() {
                            output_watch = None;
                        } else if tried {
                            watch.retry_failed();
                        }
                    } else {
                        engine.recycle(ep.release_held());
                    }
                } else if present && watch.seen_absent {
                    log::info!(
                        "sync host: {} is there, output reopened",
                        target.unwrap_or("the default output device")
                    );
                    output_watch = None;
                    if let Some(mut ep) = epoch.take() {
                        close_epoch(&mut telemetry, &mut ep);
                    }
                }
            }
        }
        if let Some(ep) = epoch.as_mut() {
            // A file that cannot be written ends the run: there is nothing
            // else it was asked for.
            if let Some(e) = ep.fatal.take() {
                return Err(e);
            }
            for closed in ep.closed.drain(..) {
                telemetry.close_epoch(&closed);
            }
            ep.follow_render_delay(engine.output_latency_samples());
            for event in ep.events.drain(..) {
                telemetry.note_discontinuity(&event);
            }
            // Where the listener is, for a client to show each block when
            // it is heard.
            if let Some((sample, rate)) = ep.heard_position(reference_now_s()) {
                engine.set_heard_at(sample, rate);
            }
        }
        telemetry.publish(
            &mut engine,
            epoch.as_ref().map(|ep| ep.telemetry.snapshot()).as_ref(),
        );
        if let Some(held_ms) = telemetry.take_raise() {
            controls.held_target(Some(held_ms));
        }
        if config.report_every > 0.0 && started.elapsed().as_secs_f64() >= next_report {
            next_report += config.report_every;
            if let Some(ep) = epoch.as_ref() {
                println!(
                    "t={:7.1}s {}",
                    started.elapsed().as_secs_f64(),
                    describe(ep, &capture.stats)
                );
            }
        }
    };
    drop(epoch);
    if let Some(file) = &file_out {
        file.borrow_mut().flush();
    }
    if exit == HostExit::Shutdown {
        sys::notify_stopping();
    }
    Ok(HostRun {
        exit,
        bridge_paths: engine.bridge_paths(),
    })
}

/// An epoch is over: its counts, and those of the devices it closed on the
/// way, stay in the totals.
fn close_epoch(telemetry: &mut HostTelemetry, ep: &mut Epoch) {
    for event in ep.events.drain(..) {
        telemetry.note_discontinuity(&event);
    }
    for closed in ep.closed.drain(..) {
        telemetry.close_epoch(&closed);
    }
    telemetry.close_epoch(&ep.telemetry.snapshot());
}

/// Standby: a player on this machine asked for the OSC port (an
/// mpv-embedded engine). The port is released, nothing is played and what
/// the capture delivers is discarded, until the player hands the port back
/// or the process is asked to stop or restart.
fn stand_by(engine: &mut Engine, capture: &reader::Capture) {
    loop {
        log::info!("sync host: standby, OSC port and audio output released");
        engine.osc_enter_standby();
        loop {
            if sys::ShutdownHandle::is_requested()
                || sys::ShutdownHandle::is_restart_from_config_requested()
            {
                return;
            }
            if sys::shutdown::take_resume_request() {
                break;
            }
            capture.discard_pending();
            std::thread::sleep(Duration::from_millis(50));
        }
        if engine.osc_resume() {
            log::info!("sync host: resumed from standby");
            return;
        }
        // The port is still held (a resume that came early, the player still
        // owns it): running on without a listener would strand the Studio.
        // Stand by again; the port probe resumes for real once it is free.
        log::warn!("sync host: the OSC port is still held, standing by again");
    }
}

impl Epoch {
    /// Tell the clients what became of the output: playing on the device
    /// asked for, or not playing (the stream waits for a device that is not
    /// there, or lost it). A device that comes back is reported again.
    fn report_output(&mut self, controls: &Controls, settings: &OutputSettings) {
        let Some(device) = &self.device else {
            return;
        };
        let playing = device.output.is_streaming();
        let report = match (self.output_report, playing) {
            (OutputReport::Pending | OutputReport::Missing, true) => {
                controls.opened(settings, device.device_rate, device.host);
                OutputReport::Playing
            }
            (OutputReport::Playing, false) => OutputReport::Missing,
            (OutputReport::Pending, false) if self.device_opened.elapsed() >= OUTPUT_WAIT => {
                OutputReport::Missing
            }
            (report, _) => report,
        };
        if report == OutputReport::Missing && self.output_report != OutputReport::Missing {
            let device = settings
                .output_target
                .as_deref()
                .unwrap_or("the session's default output");
            // What the audio system said of it, when it said anything: a
            // target that is not there, or one that is and takes no format
            // this stream has (a sink with a channel map of its own).
            let reason = self
                .device
                .as_ref()
                .and_then(|device| device.output.refusal());
            match reason {
                Some(reason) => {
                    log::warn!("sync host: {device} is not playing: {reason}");
                    controls.failed(format!("{device} is not playing: {reason}"));
                }
                None => {
                    log::warn!("sync host: {device} is not playing");
                    controls.failed(format!("{device} is not playing: is the device there?"));
                }
            }
        }
        self.output_report = report;
    }

    fn new(kind: EpochKind, file: Option<FileOut>) -> Self {
        Self {
            kind,
            device: None,
            device_failed: false,
            reopen_failed: false,
            reopening_after_invalidation: false,
            file,
            stream_rate: None,
            tap: Arc::new(SourceTap::new()),
            telemetry: Arc::new(SyncTelemetry::new()),
            paced: false,
            pace_limit_frames: 0,
            reported_pace_limit: 0,
            pending: VecDeque::new(),
            finishing: false,
            hold: 0,
            parser: SpdifParser::new(),
            is_spdif: None,
            pushed_frames: 0,
            dropped_frames: 0,
            transport_base: None,
            last_transport: None,
            transport_origin: None,
            pipe_carrier: None,
            pipe_carrier_known: false,
            data_type: None,
            burst_decoded: false,
            parser_bytes: 0,
            parser_origin: 0,
            coverage: Coverage::default(),
            fill_carry: 0.0,
            trim_frames: 0,
            refused_frames: 0,
            audit: InFlightAudit::new(AUDIT_WINDOW_S, AUDIT_TOLERANCE_FRAMES),
            accounting: Accounting::new(),
            events: Vec::new(),
            render_delay: None,
            anchor: None,
            started: Instant::now(),
            device_opened: Instant::now(),
            closed: Vec::new(),
            fatal: None,
            output_report: OutputReport::Pending,
            ending_at: None,
            write_error_logged: false,
            pcm_shape_logged: false,
            trace: std::env::var_os("ORENDER_SYNC_TRACE").is_some(),
            bytes_in: 0,
        }
    }

    /// Open the device for `format`, in place of the one open for another
    /// format if there is one.
    fn open_device(&mut self, engine: &Engine, ctx: &PlayCtx<'_>, format: BlockFormat) {
        if let Some(old) = &self.device {
            log::info!(
                "sync host: output format {} Hz x {} -> {} Hz x {}, output reopened",
                old.format.rate,
                old.format.channels,
                format.rate,
                format.channels
            );
        }
        self.close_device();
        let after_invalidation = std::mem::take(&mut self.reopening_after_invalidation);
        if self.stream_rate.is_some_and(|rate| rate != format.rate) {
            // Another rate with no new stream announced: what was counted
            // was in the old rate's frames. The count starts over at the
            // next burst.
            self.restart_transport();
        }
        self.stream_rate = Some(format.rate);
        self.device_opened = Instant::now();
        match start_device(self.kind, engine, ctx, format, &self.tap, &self.telemetry) {
            Ok((device, pace_limit)) => {
                self.paced = pace_limit.is_some();
                self.pace_limit_frames = pace_limit.unwrap_or(0);
                self.device = Some(device);
            }
            Err(e) => {
                log::error!("sync host: opening the output: {e:#}");
                ctx.env.controls.failed(format!("{e:#}"));
                self.device_failed = true;
                self.reopen_failed = after_invalidation;
            }
        }
    }

    /// Whether this epoch's output plays nothing: it could not be opened, or
    /// it is not playing and the clients were told.
    fn output_lost(&self) -> bool {
        self.device_failed || self.output_report == OutputReport::Missing
    }

    /// `frames` rendered for an output that is not playing: they go nowhere.
    /// Its ring would only fill and then refuse them block after block, and
    /// nothing was playing for them to be missing from, so this is neither
    /// an event nor a loss. The count moves as for frames a full ring
    /// refuses: what plays when the output is back has the latency it has.
    fn drop_unplayed(&mut self, frames: u64) {
        self.dropped_frames += frames;
        self.refused_frames += frames;
        if self.counts_transport() {
            self.tap.account(-(frames as i64));
        }
    }

    /// Close the device, if one is open: the next block opens another.
    fn close_device(&mut self) {
        if self.device.take().is_some() {
            self.closed.push(self.telemetry.snapshot());
            self.restart_count();
        }
    }

    /// A device was closed under a stream that goes on: the next one starts
    /// with an empty ring, a new servo and a new clock tap, and counts its
    /// frames from 0. The source's count is moved by what went to the old
    /// ring, so the next ring's first frame is still the stream's frame that
    /// follows them, and the decoder's hold stays inside the measurement.
    fn restart_count(&mut self) {
        // What waited for the old ring was made for it.
        let waiting: u64 = self
            .pending
            .drain(..)
            .map(|(block, offset)| (block.n_frames - offset) as u64)
            .sum();
        self.dropped_frames += waiting;
        let gone = (self.pushed_frames + waiting) as f64;
        self.transport_base = self
            .transport_base
            .map(|(bytes, frames)| (bytes, frames - gone));
        self.pushed_frames = 0;
        self.refused_frames = 0;
        // What the count allows for (frames lost, the render's delay) is
        // still true of the stream.
        let allowed = self.tap.offset() as i64;
        self.tap = Arc::new(SourceTap::new());
        self.tap.account(allowed);
        self.audit.reset();
        self.anchor = None;
        self.telemetry = Arc::new(SyncTelemetry::new());
        self.reported_pace_limit = 0;
        self.output_report = OutputReport::Pending;
    }

    /// Whether the source is counted on its transport. The frames lost on
    /// the way to the ring then have to be said; counted as what the decoder
    /// delivered, they never were in the count.
    fn counts_transport(&self) -> bool {
        self.transport_base.is_some() && transport(self).is_some()
    }

    /// The count of the source's frames starts over at the next burst (a
    /// new phase: another content, another rate, a stream that stopped).
    /// What was lost before is behind the new origin; the render's own
    /// delay is not.
    fn restart_transport(&mut self) {
        self.transport_base = None;
        self.burst_decoded = false;
        self.coverage = Coverage::default();
        self.fill_carry = 0.0;
        self.trim_frames = 0;
        self.audit.reset();
        self.tap
            .account(self.render_delay.unwrap_or(0) as i64 - self.tap.offset() as i64);
    }

    /// `delta` frames were made up (positive) or lost (negative) between the
    /// capture point and the ring. With `counted`, the source's count is
    /// moved by as much, so the latency stays the one a frame really has;
    /// without, the frames are in step already (silence that fills a gap of
    /// the same length).
    fn note(&mut self, stage: Stage, delta: i64, reason: DiscontinuityReason, counted: bool) {
        if delta == 0 {
            return;
        }
        if counted {
            self.tap.account(delta);
        }
        self.events.push(
            self.accounting
                .note(stage, self.pushed_frames, delta, reason),
        );
    }

    /// The render's own delay (a linear-phase filter): the content sits that
    /// many frames later in the blocks, and the count allows for it, so the
    /// latency held is the content's.
    fn follow_render_delay(&mut self, frames: u64) {
        match self.render_delay.replace(frames) {
            // What the render is built with, taken in as the epoch starts.
            None => self.tap.account(frames as i64),
            Some(before) => self.note(
                Stage::Renderer,
                frames as i64 - before as i64,
                DiscontinuityReason::RenderDelay,
                true,
            ),
        }
    }

    /// Where the listener is on the engine's timeline at `now_s`: the sample
    /// and the rate it plays at. `None` until the device plays.
    fn heard_position(&self, now_s: f64) -> Option<(u64, u32)> {
        let device = self.device.as_ref()?;
        if !device.output.is_streaming() {
            return None;
        }
        let heard = self.telemetry.heard_frame(now_s)?;
        let sample = heard_sample(self.anchor?, heard, self.render_delay.unwrap_or(0));
        Some((sample, device.format.rate))
    }

    /// The channel mapping is a live option: a device opened under another
    /// one is closed, and the next block opens it again.
    fn follow_mapping(&mut self, mapping: OutputChannelMapping) {
        if self.device.as_ref().is_some_and(|d| d.mapping != mapping) {
            log::info!("sync host: output channel mapping changed, output reopened");
            self.close_device();
        }
    }

    /// A stream the device asked to have built again (an ASIO reset or
    /// resync request, a rate changed on the device, the default endpoint
    /// changed) is closed, and the next block opens the device again; up to
    /// [`INVALIDATION_REOPENS`] times in any [`INVALIDATION_WINDOW`]; past
    /// that the stream is kept as it is until the window has room. A stream
    /// whose callback stopped stays invalidated, so it is rebuilt then too.
    fn follow_invalidation(&mut self, reopens: &mut Vec<Instant>) {
        let Some(device) = self.device.as_mut().filter(|d| d.output.invalidated()) else {
            return;
        };
        if !invalidation_reopen_allowed(reopens, Instant::now()) {
            if !device.invalidation_deferred {
                device.invalidation_deferred = true;
                log::warn!(
                    "sync host: the output device asked {} times in {} s for its stream to be \
                     built again: the stream is kept as it is for now",
                    INVALIDATION_REOPENS + 1,
                    INVALIDATION_WINDOW.as_secs()
                );
            }
            return;
        }
        log::info!("sync host: output stream invalidated by its device, output reopened");
        self.close_device();
        self.reopening_after_invalidation = true;
    }

    /// A failed stream that holds its device loaded (ASIO: one driver per
    /// process) is dropped once the clients were told, the epoch staying
    /// lost: alive, it would keep the host from listing the drivers, so the
    /// device could be seen neither gone nor back.
    fn release_failed_output(&mut self) {
        if self.output_report == OutputReport::Missing
            && self
                .device
                .as_ref()
                .is_some_and(|d| d.output.holds_device() && !d.output.is_streaming())
        {
            log::info!("sync host: output stream failed, its device released");
            self.close_device();
            self.device_failed = true;
        }
    }

    /// The device asked for its stream to be built again and could not be
    /// opened then.
    fn reopen_failed(&self) -> bool {
        self.reopen_failed
    }

    /// A paced source whose device asked for its stream to be built again
    /// and could not be opened then: what it renders waits for the retry
    /// (`Self::retry_held`), and the source with it, as the host takes
    /// nothing more from it while blocks wait. A source on its own clock
    /// cannot wait: what it renders meanwhile is dropped.
    fn holds_for_retry(&self) -> bool {
        self.paced && self.reopen_failed
    }

    /// A block there is no output for: held for the retry
    /// ([`Self::holds_for_retry`]) when it is in the format of those held
    /// already (the retry opens the device for one), else dropped and
    /// handed back.
    fn unplayable(&mut self, block: RenderedAudio) -> Option<RenderedAudio> {
        let format = BlockFormat {
            rate: block.sample_rate,
            channels: block.n_channels as usize,
        };
        if self.holds_for_retry() && self.held_format().is_none_or(|held| held == format) {
            self.pending.push_back((block, 0));
            return None;
        }
        self.dropped_frames += block.n_frames as u64;
        Some(block)
    }

    /// The format the blocks held for the retry are in: what it opens the
    /// device for.
    fn held_format(&self) -> Option<BlockFormat> {
        self.pending.front().map(|(block, _)| BlockFormat {
            rate: block.sample_rate,
            channels: block.n_channels as usize,
        })
    }

    /// The retry, in this epoch, of a device that could not be opened after
    /// asking for its stream to be built again, now that it is listed: the
    /// blocks held for it play on it. If it does not open, they are let go.
    /// Whether the device was tried: not with nothing held to open it for.
    fn retry_held(&mut self, engine: &mut Engine, ctx: &PlayCtx<'_>) -> bool {
        let Some(format) = self.held_format() else {
            self.reopen_failed = false;
            return false;
        };
        self.device_failed = false;
        self.reopen_failed = false;
        self.open_device(engine, ctx, format);
        if self.device.is_none() {
            engine.recycle(self.release_held());
        }
        true
    }

    /// The blocks held for a retry that will not come (the device is not
    /// listed, or did not open): dropped as for an output that is not
    /// playing, and handed back. The source is read again.
    fn release_held(&mut self) -> Vec<RenderedAudio> {
        self.reopen_failed = false;
        let held: Vec<(RenderedAudio, usize)> = self.pending.drain(..).collect();
        held.into_iter()
            .map(|(block, offset)| {
                self.drop_unplayed((block.n_frames - offset) as u64);
                block
            })
            .collect()
    }

    fn wait_for_room(&self) {
        let ceiling = Duration::from_millis(2);
        let Some(device) = &self.device else {
            std::thread::sleep(ceiling);
            return;
        };
        // A callback could have run since pump_pending. Read its hint
        // before checking whether it freed space or raised the limit.
        let next = self.telemetry.next_cycle_s();
        let demand = self.telemetry.paced_demand_frames();
        let after_gap = self.telemetry.underruns() != 0;
        let limit = paced_level(
            self.pace_limit_frames,
            demand,
            device.format.rate,
            after_gap,
        );
        let capacity = device.producer.capacity();
        let level = capacity - device.producer.free();
        if level >= limit.min(capacity) {
            let cap = cycle_wait::initial_cap(next, self.device_opened, ceiling);
            let now = reference_now_s();
            let hint = cycle_wait::refill_hint(
                next,
                now,
                level,
                demand,
                device.lookahead,
                device.format.rate,
                after_gap,
            );
            cycle_wait::sleep(hint, now, cap);
        }
    }

    /// Move rendered blocks that wait on a paced source into the ring, up to
    /// the level the source keeps ahead of the device.
    fn pump_pending(&mut self, engine: &mut Engine) {
        let Some(device) = self.device.as_mut() else {
            return;
        };
        // (Only a paced source has blocks waiting, or a level to keep.)
        if !self.paced {
            return;
        }
        let limit = paced_level(
            self.pace_limit_frames,
            self.telemetry.paced_demand_frames(),
            device.format.rate,
            self.telemetry.underruns() != 0,
        );
        if limit > self.pace_limit_frames.max(self.reported_pace_limit) {
            self.reported_pace_limit = limit;
            log::info!(
                "sync host: paced target {:.1} ms, keeping {:.1} ms for device reads and scheduling delays",
                self.pace_limit_frames as f64 * 1e3 / device.format.rate as f64,
                limit as f64 * 1e3 / device.format.rate as f64
            );
        }
        let (pushed, done) = pump_into(
            &mut self.pending,
            &mut device.producer,
            device.format.channels,
            limit,
        );
        self.pushed_frames += pushed;
        // The ring's last frame, on the engine's timeline.
        let last = match self.pending.front() {
            Some((block, offset)) if *offset > 0 => Some((block.sample_pos, *offset)),
            _ => done.last().map(|block| (block.sample_pos, block.n_frames)),
        };
        if let Some((pos, frames)) = last.filter(|(pos, _)| *pos != FILL_POS) {
            self.anchor = Some((self.pushed_frames, pos + frames as u64));
        }
        if !done.is_empty() {
            engine.recycle(done);
        }
    }

    /// Once the stream is over and everything rendered is in the ring (or
    /// the file): set when the epoch closes, after what is queued has played.
    fn finish_when_played(&mut self, held_target_ms: f64) {
        if !self.finishing || self.ending_at.is_some() || !self.pending.is_empty() {
            return;
        }
        let play_out_s = match &self.device {
            None => 0.0,
            // What the ring holds, at the device's pace.
            Some(device) if self.paced => {
                let level = device.producer.capacity() - device.producer.free();
                level as f64 / device.format.rate as f64 + 0.1
            }
            // What the latency holds.
            Some(_) => held_target_ms / 1e3 + 0.05,
        };
        self.ending_at = Some(Instant::now() + Duration::from_secs_f64(play_out_s));
    }
}

/// What every epoch of a run is opened with.
struct EpochEnv<'a> {
    config: &'a HostConfig,
    controls: &'a Controls,
}

/// What playing a block may need: the run's environment, and the settings
/// and latency in force now (an output is opened when a block says for what).
struct PlayCtx<'a> {
    env: &'a EpochEnv<'a>,
    /// The file the run writes, while its output is one.
    file: Option<&'a FileOut>,
    /// The source playing: its clock decides how the device is run.
    source: &'a Source,
    settings: &'a OutputSettings,
    /// The latency a device starts at: the configured target, or what an
    /// earlier stream showed the pipeline needs.
    target_ms: f64,
}

/// A new epoch. Its output is opened by its first block: the device, or
/// `file` for a stream when the run writes one.
fn open_epoch(kind: EpochKind, file: Option<&FileOut>) -> Epoch {
    // The idle feed plays on the device, whatever the run writes.
    let file = file.filter(|_| kind == EpochKind::Stream);
    Epoch::new(kind, file.map(Rc::clone))
}

/// Open the device for blocks of `format`: the ring, the output core with
/// its servo, and the PipeWire stream. Returns it with the level a paced
/// source keeps ahead, when the device paces this one.
fn start_device(
    kind: EpochKind,
    engine: &Engine,
    ctx: &PlayCtx<'_>,
    format: BlockFormat,
    tap: &Arc<SourceTap>,
    telemetry: &Arc<SyncTelemetry>,
) -> Result<(Device, Option<usize>)> {
    let (config, settings) = (ctx.env.config, ctx.settings);
    if let Some(reason) = own_sink_loop(ctx.source, settings.output_target.as_deref()) {
        anyhow::bail!(reason);
    }
    // The live option says how the device routes the channels: by the
    // position each speaker's name gives, or one to one in order, port N
    // being the layout's speaker N — which, on a device that routes by
    // position, is its own map taken in order.
    let mapping = engine.output_channel_mapping();
    let channel_map = match mapping {
        OutputChannelMapping::ByName => {
            let names = engine.output_channel_names();
            if names.len() == format.channels {
                ChannelMap::Named(names.iter().map(|n| pipewire_position_name(n)).collect())
            } else {
                log::warn!(
                    "sync host: {} channel names for {} channels: the channels are left untagged",
                    names.len(),
                    format.channels
                );
                ChannelMap::Unpositioned
            }
        }
        OutputChannelMapping::ByIndex => ChannelMap::DeviceOrder,
    };
    let map_label = match &channel_map {
        ChannelMap::Unpositioned => "untagged".to_string(),
        ChannelMap::DeviceOrder => "the device's map".to_string(),
        ChannelMap::Named(names) => names.join(","),
    };
    // The device is asked for the stream's rate unless another is asked
    // for. It runs at what it says: PipeWire at any rate (the graph
    // converts), a cpal device at one it has. The output core converts from
    // the stream's rate to that one (its drift resampler does both).
    let wanted_rate = settings.output_rate_hz.unwrap_or(format.rate);
    let quantum = (u64::from(config.quantum) * u64::from(wanted_rate) / u64::from(QUANTUM_RATE))
        .clamp(64, 8192) as u32;
    let negotiated = negotiate(&SyncOutputConfig {
        node_name: "omniphony-sync".into(),
        target: settings.output_target.clone(),
        channels: format.channels as u32,
        channel_map,
        rate: wanted_rate,
        quantum,
    })?;
    let device_rate = negotiated.rate();
    let host = negotiated.host_label();
    let capacity = (RING_SECONDS * format.rate as f64) as usize;
    let (producer, consumer) = frame_ring(format.channels, capacity);
    let mut core_config = OutputCoreConfig::new(format.channels, format.rate, device_rate, 8192);
    // The device paces a source with no clock: nothing to measure or hold.
    let paced = kind == EpochKind::Stream && ctx.source.device_paced(settings.source_clock);
    if paced {
        core_config.servo.pacing = audio_sync::Pacing::Device;
    }
    // The idle feed is the host's own clock, read exactly: nothing to follow.
    if kind == EpochKind::Stream && ctx.source.follows_the_writer(settings.source_clock) {
        let follow = audio_sync::ServoConfig::follow();
        core_config.servo = audio_sync::ServoConfig {
            source_rate_hz: core_config.servo.source_rate_hz,
            output_rate_hz: core_config.servo.output_rate_hz,
            resampler_lookahead_frames: core_config.servo.resampler_lookahead_frames,
            ..follow
        };
    }
    if let Some(hz) = settings.loop_bandwidth_hz {
        core_config.servo.loop_bandwidth_hz = hz;
    }
    core_config.servo.realign_threshold_s = settings.realign_threshold_ms / 1e3;
    core_config.servo.target_latency_s = ctx.target_ms / 1e3;
    let lookahead = core_config.servo.resampler_lookahead_frames;
    let core = OutputCore::new(
        core_config,
        consumer,
        Arc::clone(tap),
        Arc::clone(telemetry),
    );
    log::info!(
        "sync host: output {} Hz x {} ({}), device at {device_rate} Hz, quantum {quantum}",
        format.rate,
        format.channels,
        map_label,
    );
    let output = negotiated.start(core)?;
    // What the source keeps ahead of the device: the latency target, as a
    // buffer level (there is no end-to-end latency without a source clock).
    let pace_limit = paced.then(|| (ctx.target_ms / 1e3 * format.rate as f64).round() as usize);
    Ok((
        Device {
            producer,
            output,
            host,
            format,
            mapping,
            device_rate,
            lookahead,
            invalidation_deferred: false,
        },
        pace_limit,
    ))
}

/// Why the output device asked for cannot be played on, when it is the very
/// sink this renderer publishes as its input: the rendered audio would come
/// back in to be rendered again. Refused while it is still a setting to
/// change; the message reaches the clients as the output's error.
/// The PipeWire position a speaker is routed to by name: through the
/// channel label its name resolves to (`C` and `Centre` are `FC`, `TBL` is
/// `TRL`, `FWL` is `FLW`), else the name itself in upper case, for one
/// PipeWire knows without a label (`AUX3`, `TSL`) — or does not, which
/// leaves the channel untagged, as the Studio's warning says.
fn pipewire_position_name(name: &str) -> String {
    use bridge_api::RChannelLabel as L;
    let known = match bridge_api::labels::label_for_name(name) {
        L::L => "FL",
        L::R => "FR",
        L::C => "FC",
        L::LFE => "LFE",
        L::LFE2 => "LFE2",
        L::Ls => "SL",
        L::Rs => "SR",
        L::Lb => "RL",
        L::Rb => "RR",
        L::Cb => "RC",
        L::Lw => "FLW",
        L::Rw => "FRW",
        L::Tfl => "TFL",
        L::Tfr => "TFR",
        L::Tfc => "TFC",
        L::Tsl => "TSL",
        L::Tsr => "TSR",
        L::Tbl => "TRL",
        L::Tbr => "TRR",
        L::Tc => "TC",
        L::Lh => "FLH",
        L::Rh => "FRH",
        L::Ch => "FCH",
        // Labels PipeWire has no position for, objects, and names outside
        // the table: the name itself, in case it is PipeWire's own.
        _ => return name.trim().to_ascii_uppercase(),
    };
    known.to_string()
}

fn own_sink_loop(source: &Source, output_target: Option<&str>) -> Option<String> {
    match (source, output_target) {
        (Source::OwnSink { node_name, .. }, Some(target)) if target == node_name => Some(format!(
            "Output device '{target}' is this renderer's own input sink: playing into it \
             would loop the audio back into the render. Select a real playback device."
        )),
        _ => None,
    }
}

/// The meter and diag cadences (Hz) this host falls back on when the config
/// names none, as the standalone renderer always has.
const CADENCE_DEFAULTS_HZ: (f32, f32) = (50.0, 50.0);

/// The no-bridge runtime of [`run_without_bridge`], serving OSC when the run
/// has it on, with the controls its handler reads.
pub fn no_bridge_runtime(
    config: &HostConfig,
    bridge_error: &str,
) -> Result<(orender_engine::NoBridgeRuntime, Controls)> {
    // The config the run resolved, whole, with whether it came from a live
    // handoff: the settings, the unsaved mark, the load status and the
    // profiles view are all published from it.
    // `None` lets the host read `config_path` itself, as `run` has the engine
    // do it.
    let (resolved, live_restored) = match (&config.resolved_config, &config.config_path) {
        (Some((resolved, live_restored)), _) => (Some(resolved.clone()), *live_restored),
        (None, Some(path)) => {
            let (loaded, live_restored) = renderer::config::Config::load_or_default_with_live(path);
            (Some(loaded), live_restored)
        }
        (None, None) => (None, false),
    };
    let mut renderer_params =
        orender_engine::renderer_build::SpatialRendererParams::from_render_config(
            resolved
                .as_ref()
                .and_then(|resolved| resolved.render.as_ref()),
        );
    renderer_params.vbap_table = config.vbap_table.clone();
    renderer_params.log_object_positions = config.log_object_positions;
    let mut runtime = orender_engine::NoBridgeRuntime::build(orender_engine::NoBridgeSetup {
        config_path: config.config_path.clone(),
        config: resolved,
        live_restored,
        renderer_params,
        speaker_layout_path: config.speaker_layout.clone(),
        requested_bridge_paths: config.bridge_paths.clone(),
        sample_rate: ENGINE_RATE,
        cadence_defaults_hz: CADENCE_DEFAULTS_HZ,
        bridge_error: bridge_error.to_string(),
        host_abi: None,
    })?;
    let control = runtime.control();
    if let Some(path) = &config.input_path {
        control.set_input_path(Some(path.display().to_string()));
    }
    if let Some(mode) = config.channel_render_mode {
        control.live.write().channel_render_mode = mode;
    }
    let controls = Controls::new(config, Arc::clone(&control));
    // The input panel says what to do about it.
    if let Some(summary) = control.bridge_error() {
        controls.input_failed(format!(
            "Bridge unavailable ({summary}). Set a working bridge binary path and Apply."
        ));
    }
    if let Some(options) = config.osc.options() {
        runtime.start_osc(&options, Some(controls.handler()), true)?;
    }
    Ok((runtime, controls))
}

/// A run with no decoder bridge: nothing can be decoded or played, and the
/// renderer stays up to say why and to be fixed. The engine's no-bridge
/// runtime (the one the embedded host keeps up too) serves the live state and
/// the bridge error over OSC, with this host's controls attached, so a client
/// can still set a bridge path and pick an output; it ends on a shutdown or a
/// restart from the config, like any run.
pub fn run_without_bridge(config: &HostConfig, bridge_error: &anyhow::Error) -> Result<HostRun> {
    let (runtime, _controls) = no_bridge_runtime(config, &format!("{bridge_error:#}"))?;
    log::warn!(
        "Bridge unavailable, idle with no decode and no audio: {bridge_error:#}. \
         Waiting for /omniphony/control/reload_config with a working render.bridge_path."
    );
    let (renderer, mut osc) = runtime.into_parts();
    sys::notify_ready();
    let exit = loop {
        if sys::ShutdownHandle::is_requested() {
            break HostExit::Shutdown;
        }
        if sys::ShutdownHandle::is_restart_from_config_requested() {
            break HostExit::RestartFromConfig;
        }
        // An idle holder of the OSC port still yields it to a player's
        // embedded engine, and takes it back.
        if sys::shutdown::is_standby_requested() {
            sys::shutdown::take_standby_request();
            if let Some(osc) = osc.as_mut() {
                idle_stand_by(osc);
            }
            continue;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if exit == HostExit::Shutdown {
        sys::notify_stopping();
    }
    Ok(HostRun {
        exit,
        bridge_paths: renderer.renderer_control().bridge_paths(),
    })
}

/// [`stand_by`] for the run with no bridge: the port is released until the
/// player hands it back (or the process is asked to stop or restart), and
/// released again when it is still held at the resume.
fn idle_stand_by(osc: &mut orender_engine::osc::OscSender) {
    loop {
        log::info!("sync host: standby, OSC port released");
        osc.enter_standby();
        loop {
            if sys::ShutdownHandle::is_requested()
                || sys::ShutdownHandle::is_restart_from_config_requested()
            {
                return;
            }
            if sys::shutdown::take_resume_request() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if let Err(e) = osc.resume() {
            log::error!("sync host: the OSC port could not be bound again: {e}");
        }
        if osc.is_listening() {
            log::info!("sync host: resumed from standby");
            return;
        }
        log::warn!("sync host: the OSC port is still held, standing by again");
    }
}

/// Push the blocks in `pending`, oldest first, until the ring holds `limit`
/// frames: a block that does not fit whole goes in by parts, in order, and
/// stays at the front with what is left of it. Returns the frames pushed and
/// the blocks that went in whole, for their buffers to be reused.
fn pump_into(
    pending: &mut VecDeque<(RenderedAudio, usize)>,
    producer: &mut Producer,
    channels: usize,
    limit: usize,
) -> (u64, Vec<RenderedAudio>) {
    let mut pushed_total = 0u64;
    let mut done = Vec::new();
    while let Some((block, offset)) = pending.front_mut() {
        let level = producer.capacity() - producer.free();
        let room = limit.saturating_sub(level);
        if room == 0 {
            break;
        }
        let frames = (block.n_frames - *offset).min(room);
        let (from, to) = (*offset * channels, (*offset + frames) * channels);
        let pushed = producer.push(&block.samples[from..to]);
        *offset += pushed;
        pushed_total += pushed as u64;
        if *offset < block.n_frames {
            break;
        }
        if let Some((block, _)) = pending.pop_front() {
            done.push(block);
        }
    }
    (pushed_total, done)
}

/// The stream is over: render what the decoder still holds, then, for a
/// device, a cycle of silence, so that the last frames are not left in the
/// ring for want of a whole cycle to play them with. The epoch closes once
/// that has played ([`Epoch::finish_when_played`]).
fn finish_stream(engine: &mut Engine, ep: &mut Epoch, ctx: &PlayCtx<'_>) {
    loop {
        match engine.drain() {
            Ok(blocks) if blocks.is_empty() => break,
            Ok(blocks) => push_blocks(engine, ep, ctx, blocks),
            Err(e) => {
                log::debug!("sync host: drain error: {e:#}");
                break;
            }
        }
    }
    if let Some(format) = ep.device.as_ref().map(|d| d.format) {
        let cycle =
            u64::from(ctx.env.config.quantum) * u64::from(format.rate) / u64::from(QUANTUM_RATE);
        push_fill(engine, ep, ctx, cycle as usize + 64);
    }
    ep.finishing = true;
}

/// A chunk's transport position counted from an epoch's first chunk, as the
/// parser counts the bytes it is fed: the capture counts from the start of
/// its stream, which an epoch that picked the stream up on the way never saw.
/// `origin` is the epoch's: the capture's count where its first chunk began.
fn transport_in_epoch(
    origin: &mut Option<u64>,
    transport: Option<Transport>,
    len: usize,
) -> Option<Transport> {
    let transport = transport?;
    let origin = *origin.get_or_insert(transport.bytes_end.saturating_sub(len as u64));
    Some(Transport {
        bytes_end: transport.bytes_end.saturating_sub(origin),
        ..transport
    })
}

/// What the engine reads to decide the idle feed: the arm a client's test
/// pane keeps alive, and whether a test is running.
fn idle_feed_inputs(engine: &Engine) -> IdleFeedInputs {
    let control = engine.renderer_control();
    let live = control.live.read();
    IdleFeedInputs {
        arm_gen: live.speaker_test_idle_feed_gen,
        test_active: live.speaker_test.is_some()
            || live.object_test.is_some()
            || control.measurement.active(Instant::now()),
        sample_rate: engine.render_rate(),
    }
}

/// Render `frames` of silence into the idle epoch and publish the host's own
/// clock as its source: `t` is when the feeder counted them.
fn feed_silence(engine: &mut Engine, ep: &mut Epoch, ctx: &PlayCtx<'_>, t: f64, frames: u32) {
    match engine.render_silence(frames) {
        Ok(Some(block)) => push_blocks(engine, ep, ctx, vec![block]),
        Ok(None) => {}
        Err(e) => log::debug!("sync host: idle render error: {e:#}"),
    }
    if ep.pushed_frames > 0 {
        ep.tap.publish(t, ep.pushed_frames);
    }
}

/// Render one chunk of the sink's linear PCM and push the audio. The clock
/// is published by the caller, from the transport, as for a bitstream.
fn feed_pcm(engine: &mut Engine, ep: &mut Epoch, ctx: &PlayCtx<'_>, tr: Transport, bytes: &[u8]) {
    if tr.channels as usize != pcm::INPUT_MAP.len() {
        if !ep.pcm_shape_logged {
            ep.pcm_shape_logged = true;
            log::warn!(
                "sync host: linear PCM on {} channels dropped: the input map has {}",
                tr.channels,
                pcm::INPUT_MAP.len()
            );
        }
        return;
    }
    // The count starts with the stream: there is no burst to find first.
    ep.transport_base.get_or_insert((0, 0.0));
    match engine.render_host_pcm(&pcm::frame(bytes, tr.rate)) {
        Ok(Some(block)) => push_blocks(engine, ep, ctx, vec![block]),
        Ok(None) => {}
        Err(e) => log::debug!("sync host: PCM render error: {e:#}"),
    }
}

/// Deframe, decode and render one chunk, push the audio, publish the clock.
/// `skipped`: carrier bytes that came before these and are not in them. On a
/// pipe, bytes its reader read and could not hand over: they are lost. On
/// the sink's carrier, cycles its player gave nothing for: nothing is lost,
/// the time passed, and it plays as the silence it was.
fn feed_chunk(
    engine: &mut Engine,
    ep: &mut Epoch,
    ctx: &PlayCtx<'_>,
    t: f64,
    bytes: &[u8],
    skipped: u64,
) {
    let pcm_transport = ep
        .last_transport
        .filter(|tr| tr.format == CarrierFormat::PcmF32);
    if let Some(tr) = pcm_transport {
        if skipped > 0 {
            // Linear PCM that was not sent is silence of that length.
            feed_pcm(engine, ep, ctx, tr, &vec![0u8; skipped as usize]);
        }
        feed_pcm(engine, ep, ctx, tr, bytes);
        publish_clock(ep, t, bytes.len());
        // Linear PCM has no hold: what is in flight is what was lost.
        audit_in_flight(ep, t, tr.bytes_end);
        return;
    }
    let has_sync = spdif::contains_sync(bytes);
    if ep.is_spdif.is_none() && bytes.len() >= 4 {
        ep.is_spdif = Some(has_sync);
    } else if ep.is_spdif == Some(false) && has_sync {
        ep.is_spdif = Some(true);
        ep.restart_transport();
    }
    if ep.is_spdif == Some(true) {
        // Where these bytes start on the transport: the capture's count
        // when it has one, else what was fed plus what the reader skipped.
        // Bytes that never reached the parser cut a burst: it starts again
        // from here, on the same count. The time they spanned is a gap like
        // any other, filled when the next burst shows where it ends.
        let starts_at = match ep.last_transport {
            Some(tr) => tr.bytes_end.saturating_sub(bytes.len() as u64),
            None => ep.parser_bytes + skipped,
        };
        let idled = ep.last_transport.is_some() && skipped > 0;
        if idled && starts_at == ep.parser_bytes + skipped {
            // The carrier idled: every byte is here, and what follows sits
            // that much later on it. A burst in the making is not cut; the
            // gap is filled when the next one shows where it ends.
            ep.parser_origin += skipped;
        } else if starts_at != ep.parser_bytes {
            if starts_at > ep.parser_bytes && ep.parser_bytes > ep.parser_origin {
                log::warn!(
                    "sync host: {} bytes of the input never reached the deframer",
                    starts_at - ep.parser_bytes
                );
            }
            ep.parser.reset();
            ep.parser_origin = starts_at;
        }
        ep.parser.push_bytes(bytes);
        ep.parser_bytes = starts_at + bytes.len() as u64;
        while let Some(packet) = ep.parser.get_next_packet() {
            let at = ep.parser_origin + packet.start_byte;
            if spdif::is_pause(packet.data_type) {
                // No audio, and the time passes: silence up to here, and
                // from here at the next burst.
                fill_gap(engine, ep, ctx, at);
                ep.coverage.pause_burst();
                continue;
            }
            ep.hold = decoder_hold_frames(packet.data_type);
            if ep.data_type.is_some_and(|d| d != packet.data_type) {
                // A track change: the content and its timing start over. The
                // count restarts from where the ring is, as at the start of an
                // epoch: what the old stream's decoder never delivered must
                // not stay counted (it would raise the floor at every change).
                log::info!(
                    "sync host: IEC 61937 data type {} -> {}, new phase",
                    ep.data_type.unwrap_or_default(),
                    packet.data_type
                );
                ep.restart_transport();
                ep.tap.mark_break();
            }
            ep.data_type = Some(packet.data_type);
            if ep.last_transport.is_none() {
                follow_pipe_carrier(ep, packet.data_type);
            }
            if log::log_enabled!(log::Level::Debug)
                && let (Some(last), Some(spacing)) =
                    (ep.coverage.last_burst_at, ep.coverage.spacing)
                && at.saturating_sub(last) != spacing
            {
                log::debug!(
                    "sync host: burst at byte {at}, {} after the last one ({spacing} expected), \
                     covered to {:?}, in flight {:?}",
                    at.saturating_sub(last),
                    ep.coverage.covered_to,
                    ep.audit.baseline(),
                );
            }
            fill_gap(engine, ep, ctx, at);
            trim_overlap(ep, at);
            ep.coverage.audio_burst(at, packet.payload.len());
            // The first burst is the count's origin, whether or not the
            // carrier it is counted on is known yet.
            if counts_from(ep.transport_base, packet.data_type, ep.burst_decoded) {
                ep.transport_base = Some((at, ep.pushed_frames as f64));
                ep.audit.reset();
            }
            // Everything before this burst has been through the decoder.
            audit_in_flight(ep, t, at);
            match engine.process(&packet.payload, RInputTransport::Iec61937, packet.data_type) {
                Ok(blocks) => {
                    ep.burst_decoded |= blocks.iter().any(|block| block.n_frames > 0);
                    push_blocks(engine, ep, ctx, blocks)
                }
                Err(e) => log::debug!("sync host: decode error: {e:#}"),
            }
        }
    } else {
        match engine.process(bytes, RInputTransport::Raw, 0) {
            Ok(blocks) => push_blocks(engine, ep, ctx, blocks),
            Err(e) => log::debug!("sync host: decode error: {e:#}"),
        }
    }
    publish_clock(ep, t, bytes.len());
}

/// Whether the count of the source's frames starts at the burst at hand:
/// at the first one, and for an IAMF stream at each one until a burst has
/// given audio.
///
/// An IAMF unit comes out of its decoder as it goes in, but only once the
/// decoder has the sequence's descriptors, which the sender repeats every
/// second or so. A receiver that missed the burst they opened the stream
/// with decodes nothing until the next copy. Those units were not held by
/// the decoder, they were dropped: counted, they read as a second of
/// latency this stream needs, and the target was raised to it for good.
/// The codecs whose decoders do hold their first frames (AC-3, DTS) keep
/// the first burst as their origin: that hold is latency.
fn counts_from(base: Option<(u64, f64)>, data_type: u8, burst_decoded: bool) -> bool {
    base.is_none() || (data_type == spdif::DATA_TYPE_IAMF_PRIVATE && !burst_decoded)
}

/// The burst preamble (Pa, Pb, Pc, Pd), before the payload.
const IEC61937_PREAMBLE_BYTES: u64 = 8;
/// How many equal steps from one audio burst to the next make the spacing.
const SPACING_STEPS: u32 = 3;

/// How far a stream is covered on its transport (bytes), by its audio
/// bursts and by the silence that filled its gaps.
///
/// The audio bursts of a stream are evenly spaced, and each covers the
/// transport from its start to the next one's nominal start. Where the next
/// burst starts later than that, the stream has a gap: pause bursts,
/// stuffing, bursts that were lost.
///
/// The spacing is the step that [`SPACING_STEPS`] bursts in a row agree on.
/// One odd step never changes it: a burst cut short by a seek is followed
/// by one that starts early, and taking that step for the spacing would
/// find a gap after every burst from then on.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Coverage {
    covered_to: Option<u64>,
    /// The start of the last audio burst, while no pause burst followed it.
    last_burst_at: Option<u64>,
    spacing: Option<u64>,
    /// A step other than the spacing, and how many bursts in a row took it.
    candidate: Option<(u64, u32)>,
    /// Where the last audio burst's payload ended.
    payload_end: Option<u64>,
}

impl Coverage {
    /// The gap before a burst that starts at `at`: 0 when the stream is
    /// covered up to there, or to within half a burst of it (a step that
    /// small is not a gap, and filling it would be a click). Nothing is a
    /// gap until the spacing is known.
    fn gap_before(&self, at: u64) -> u64 {
        let (Some(covered_to), Some(spacing)) = (self.covered_to, self.spacing) else {
            return 0;
        };
        let gap = at.saturating_sub(covered_to);
        if gap < spacing / 2 { 0 } else { gap }
    }

    /// The gap before `at` was filled.
    fn filled_to(&mut self, at: u64) {
        self.covered_to = Some(at);
    }

    /// The overlap before a burst that starts at `at`: how much of the time
    /// the last burst covers the new one takes over, when it starts before
    /// that burst was through (a player that resumes or seeks does not wait
    /// for the end of the burst it was in). 0 when the last burst's payload
    /// itself was cut: what a decoder makes of that is not known here.
    fn overlap_before(&self, at: u64) -> u64 {
        match (self.covered_to, self.payload_end, self.spacing) {
            (Some(covered_to), Some(payload_end), Some(_)) if at >= payload_end => {
                covered_to.saturating_sub(at)
            }
            _ => 0,
        }
    }

    /// An audio burst starts at `at`, with a payload of `payload` bytes.
    fn audio_burst(&mut self, at: u64, payload: usize) {
        self.payload_end = Some(at + IEC61937_PREAMBLE_BYTES + payload as u64);
        let step = self
            .last_burst_at
            .map(|last| at.saturating_sub(last))
            .filter(|step| *step > 0);
        match (step, self.candidate) {
            (Some(step), _) if Some(step) == self.spacing => self.candidate = None,
            (Some(step), Some((candidate, steps))) if candidate == step => {
                if steps + 1 >= SPACING_STEPS {
                    self.spacing = Some(step);
                    self.candidate = None;
                } else {
                    self.candidate = Some((step, steps + 1));
                }
            }
            (Some(step), _) => self.candidate = Some((step, 1)),
            (None, _) => {}
        }
        self.last_burst_at = Some(at);
        self.covered_to = Some(at + self.spacing.unwrap_or(0));
    }

    /// A pause burst: what follows it is not one spacing after the last
    /// audio burst.
    fn pause_burst(&mut self) {
        self.last_burst_at = None;
    }
}

/// A burst starts at `at` on the transport: if the stream is not covered up
/// to there, the gap is played as silence of the same length, so the frames
/// that follow keep their place. A gap too long to be one, or one with
/// nothing rendered yet to fill it in, is a new phase: the count starts at
/// the burst that follows.
fn fill_gap(engine: &mut Engine, ep: &mut Epoch, ctx: &PlayCtx<'_>, at: u64) {
    let gap = ep.coverage.gap_before(at);
    if gap == 0 {
        return;
    }
    let frames = transport(ep)
        .and_then(|tr| transport_frames(gap, tr, ep.data_type, ep.stream_rate))
        .filter(|_| ep.transport_base.is_some());
    let format = ep.device.as_ref().map(|d| d.format);
    match (frames, format) {
        (Some(frames), Some(format)) if frames <= MAX_GAP_FILL_S * f64::from(format.rate) => {
            let whole = (frames + ep.fill_carry).floor();
            ep.fill_carry = frames + ep.fill_carry - whole;
            push_fill(engine, ep, ctx, whole as usize);
            ep.note(
                Stage::Deframer,
                whole as i64,
                DiscontinuityReason::GapFill,
                false,
            );
            ep.coverage.filled_to(at);
        }
        _ => {
            ep.restart_transport();
            if ep.device.is_some() {
                ep.tap.mark_break();
            }
        }
    }
}

/// A burst starts at `at` on the transport, before the last one was through:
/// the decoder delivers all of that burst all the same, more than the time
/// it was given. That many frames are dropped from what it delivers next, so
/// the frames that follow keep their place.
fn trim_overlap(ep: &mut Epoch, at: u64) {
    let overlap = ep.coverage.overlap_before(at);
    // A paced source holds no latency: nothing to keep in place.
    if overlap == 0 || ep.paced || ep.transport_base.is_none() {
        return;
    }
    let frames =
        transport(ep).and_then(|tr| transport_frames(overlap, tr, ep.data_type, ep.stream_rate));
    if let Some(frames) = frames {
        ep.trim_frames += frames.round() as u64;
    }
}

/// Silence the host makes itself, in the format the device is open for.
fn push_fill(engine: &mut Engine, ep: &mut Epoch, ctx: &PlayCtx<'_>, frames: usize) {
    let Some(format) = ep.device.as_ref().map(|d| d.format) else {
        return;
    };
    if frames == 0 {
        return;
    }
    push_blocks(
        engine,
        ep,
        ctx,
        vec![RenderedAudio {
            samples: vec![0.0; frames * format.channels],
            n_channels: format.channels as u32,
            n_frames: frames,
            sample_rate: format.rate,
            sample_pos: FILL_POS,
            input_pts_us: None,
        }],
    );
}

/// One reading of what is in flight between the capture point and the ring:
/// the source frames received up to `at` on the transport, less what was
/// delivered. A step that stays is frames a stage lost or made up.
fn audit_in_flight(ep: &mut Epoch, t: f64, at: u64) {
    // A paced source holds no latency: nothing depends on its count.
    if ep.paced || ep.device.is_none() {
        return;
    }
    let (Some(tr), Some((base_bytes, base_frames))) = (transport(ep), ep.transport_base) else {
        return;
    };
    let received = transport_frames(
        at.saturating_sub(base_bytes),
        tr,
        ep.data_type,
        ep.stream_rate,
    );
    let Some(received) = received else {
        return;
    };
    let delivered = (ep.pushed_frames + ep.refused_frames) as f64;
    if let Some(step) = ep.audit.observe(t, base_frames + received - delivered) {
        let reason = if step < 0 {
            DiscontinuityReason::DecoderShortfall
        } else {
            DiscontinuityReason::DecoderExcess
        };
        ep.note(Stage::Decoder, step, reason, true);
    }
}

/// Where the listener is on the engine's timeline: `anchor` is a ring frame
/// and the engine's sample that sits there, `heard` the ring frame heard
/// now; the content is `render_delay` frames behind its place in the blocks.
/// Never past the anchor: what follows it in the ring (silence that fills a
/// gap) is not on the timeline, and the listener stays on the last sample
/// rendered until more is.
fn heard_sample(anchor: (u64, u64), heard: f64, render_delay: u64) -> u64 {
    let (ring_frame, sample) = anchor;
    let behind = (ring_frame as f64 - heard).max(0.0);
    (sample as f64 - behind - render_delay as f64).max(0.0) as u64
}

/// Publish where the source stood when the chunk that ends at `t` arrived.
fn publish_clock(ep: &mut Epoch, t: f64, chunk_bytes: usize) {
    match (transport(ep), ep.transport_base) {
        // The exact transport position, counted from the first burst: from
        // the `own` sink, or from the bytes of a pipe whose carrier is known
        // (rebased where a track change moved it to another carrier).
        // The decoder's hold and batching are inside the measurement, as
        // they are inside the latency. On a pipe this keeps the readings
        // free of the decoder's burst granularity, which would otherwise
        // show as up to a chunk of arrival lateness.
        (Some(tr), Some((base_bytes, base_frames))) => {
            // (Nothing to say while the count's scale waits for the stream's
            // rate: nothing has been rendered yet.)
            let bytes = tr.bytes_end.saturating_sub(base_bytes);
            if let Some(frames) = transport_frames(bytes, tr, ep.data_type, ep.stream_rate) {
                let received = base_frames + frames;
                if received > 0.0 {
                    ep.tap.publish(t, received.round() as u64);
                }
            }
        }
        (Some(_), None) => {}
        // A pipe of unknown carrier: what was decoded, plus the codec's hold.
        (None, _) => {
            if ep.pushed_frames > 0 {
                ep.tap.publish(t, ep.pushed_frames + ep.hold);
            }
        }
    }
    ep.bytes_in += chunk_bytes as u64;
    if ep.trace {
        eprintln!("SYNC_TRACE {t:.6} {} {}", ep.bytes_in, ep.pushed_frames);
    }
}

/// Keep a pipe's carrier in step with the data type of its bursts: a track
/// change can move the player to another carrier (E-AC-3 on 192 kHz to AC-3
/// on 48 kHz). The count restarts with it (a data type change is a break).
fn follow_pipe_carrier(ep: &mut Epoch, data_type: u8) {
    let carrier = pipe_carrier(data_type);
    if carrier == ep.pipe_carrier && (carrier.is_some() || ep.pipe_carrier_known) {
        return;
    }
    if ep.pipe_carrier_known {
        log::info!("sync host: IEC 61937 data type {data_type}, carrier now {carrier:?}");
    } else if carrier.is_none() {
        log::info!(
            "sync host: carrier of IEC 61937 data type {data_type} unknown, \
             counting decoded frames"
        );
    }
    ep.pipe_carrier = carrier;
    ep.pipe_carrier_known = true;
}

/// Where the bytes fed so far end on the carrier's timeline, if known.
fn transport(ep: &Epoch) -> Option<Transport> {
    ep.last_transport.or_else(|| {
        ep.pipe_carrier.map(|(rate, channels)| Transport {
            rate,
            channels,
            format: CarrierFormat::Iec958,
            bytes_end: ep.parser_bytes,
        })
    })
}

/// Source frames a byte count on a carrier stands for
/// ([`content_per_carrier_frame`]).
fn transport_frames(
    bytes: u64,
    tr: Transport,
    data_type: Option<u8>,
    stream_rate: Option<u32>,
) -> Option<f64> {
    let frame_bytes = tr.format.sample_bytes() * tr.channels.max(1);
    let carrier_frames = bytes as f64 / frame_bytes as f64;
    Some(carrier_frames * content_per_carrier_frame(tr, data_type, stream_rate)?)
}

/// Play rendered blocks: into the file the run writes, or into the device's
/// ring, opened for the first block's format and again when a block comes in
/// another one.
fn push_blocks(engine: &mut Engine, ep: &mut Epoch, ctx: &PlayCtx<'_>, blocks: Vec<RenderedAudio>) {
    let mut done = Vec::with_capacity(blocks.len());
    for block in blocks {
        let frames = block.n_frames as u64;
        if frames == 0 {
            done.push(block);
            continue;
        }
        let format = BlockFormat {
            rate: block.sample_rate,
            channels: block.n_channels as usize,
        };
        if let Some(file) = &ep.file {
            let written = file
                .borrow_mut()
                .write(format, &block.samples, || engine.output_speaker_positions());
            match written {
                Ok(()) => {
                    if ep.pushed_frames == 0 {
                        ctx.env.controls.writing(format.rate);
                    }
                    ep.pushed_frames += frames;
                }
                // An offline render has nothing else to do: it ends on it.
                Err(e) if ctx.env.config.offline => {
                    ep.dropped_frames += frames;
                    ep.fatal.get_or_insert(e);
                }
                // A live run goes on, and says why nothing is written.
                Err(e) => {
                    ep.dropped_frames += frames;
                    if !ep.write_error_logged {
                        ep.write_error_logged = true;
                        log::error!("sync host: {e:#}");
                        ctx.env.controls.failed(format!("{e:#}"));
                    }
                }
            }
            ep.stream_rate = Some(format.rate);
            done.push(block);
            continue;
        }
        if ep.device.as_ref().is_none_or(|d| d.format != format) && !ep.device_failed {
            ep.open_device(engine, ctx, format);
        }
        let playable = ep.device.as_ref().is_some_and(|d| d.format == format);
        // (A paced source waits instead: nothing of it is dropped.)
        if playable && !ep.paced && ep.output_report == OutputReport::Missing {
            ep.drop_unplayed(frames);
            done.push(block);
            continue;
        }
        let Some(device) = ep.device.as_mut().filter(|d| d.format == format) else {
            // No output to play it on (it could not be opened).
            if let Some(block) = ep.unplayable(block) {
                done.push(block);
            }
            continue;
        };
        if ep.paced {
            // A paced source: the block waits its turn, nothing is dropped.
            ep.pending.push_back((block, 0));
            continue;
        }
        // What a burst cut short holds beyond its time is dropped here.
        let trim = if block.sample_pos == FILL_POS {
            0
        } else {
            ep.trim_frames.min(frames)
        };
        let frames = frames - trim;
        let from = trim as usize * format.channels;
        let pushed = device.producer.push(&block.samples[from..]) as u64;
        ep.pushed_frames += pushed;
        if block.sample_pos != FILL_POS {
            ep.anchor = Some((ep.pushed_frames, block.sample_pos + trim + pushed));
        }
        if trim > 0 {
            ep.trim_frames -= trim;
            ep.dropped_frames += trim;
            ep.note(
                Stage::Deframer,
                -(trim as i64),
                DiscontinuityReason::Overlap,
                false,
            );
        }
        // A full ring: the output stopped draining. Said, so that the
        // frames that follow keep their latency.
        let refused = frames - pushed;
        if refused > 0 {
            ep.dropped_frames += refused;
            ep.refused_frames += refused;
            let counted = ep.counts_transport();
            ep.note(
                Stage::Ring,
                -(refused as i64),
                DiscontinuityReason::Overflow,
                counted,
            );
        }
        done.push(block);
    }
    engine.recycle(done);
    ep.pump_pending(engine);
}

fn describe(ep: &Epoch, stats: &reader::ReaderStats) -> String {
    use std::sync::atomic::Ordering;
    let s = ep.telemetry.snapshot();
    format!(
        "streaming={} phase={} latency={} err={:+.3}ms floor={:.1}ms src={:+.2}ppm dev={:+.2}ppm corr={:+.2}ppm realigns={} underruns={} rephases={} short={} pushed={} ring_drops={} chunk_drops={} bytes={}",
        ep.device.as_ref().is_some_and(|d| d.output.is_streaming()),
        s.phase,
        s.latency_ms
            .map(|l| format!("{l:.3}ms"))
            .unwrap_or_else(|| "-".into()),
        s.error_ms,
        s.floor_ms,
        s.source_ppm,
        s.device_ppm,
        s.correction_ppm,
        s.realigns,
        s.underruns,
        s.source_rephases,
        s.short_reads,
        ep.pushed_frames,
        ep.dropped_frames,
        stats.chunks_dropped.load(Ordering::Relaxed),
        stats.bytes_read.load(Ordering::Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A layout's speaker names, in PipeWire's spelling: through the label
    /// table where it knows the name, as is where PipeWire might.
    #[test]
    fn speaker_names_become_pipewire_positions() {
        let layout = [
            "FL", "FR", "C", "LFE", "FWL", "FWR", "SL", "SR", "BL", "BR", "TFL", "TFR", "TSL",
            "TSR", "TBL", "TBR",
        ];
        let positions: Vec<String> = layout.iter().map(|n| pipewire_position_name(n)).collect();
        assert_eq!(
            positions,
            [
                "FL", "FR", "FC", "LFE", "FLW", "FRW", "SL", "SR", "RL", "RR", "TFL", "TFR", "TSL",
                "TSR", "TRL", "TRR"
            ]
        );
        assert_eq!(pipewire_position_name("Centre"), "FC");
        assert_eq!(pipewire_position_name("aux3"), "AUX3");
        assert_eq!(pipewire_position_name("Lsd"), "LSD");
    }

    /// The four speaker names the PipeWire output used to rename (`C`, `BL`,
    /// `BR`, and `BC`, which PipeWire reads as bottom centre) come out as
    /// `FC`, `RL`, `RR` and `RC`, in any case and with any padding: a name
    /// falls through, trimmed and in upper case, only when its label has no
    /// PipeWire position, and these four have one. The output states the
    /// positions it is given, so this is the only place they are spelled.
    #[test]
    fn non_pipewire_spellings_never_pass_through() {
        for (spellings, position) in [
            (["C", "c", " C "], "FC"),
            (["BL", "bl", " Bl "], "RL"),
            (["BR", "br", " bR "], "RR"),
            (["BC", "bc", " Bc "], "RC"),
        ] {
            for name in spellings {
                assert_eq!(pipewire_position_name(name), position, "{name:?}");
            }
        }
    }

    /// A second of each known pipe carrier is a second of source frames at
    /// the render rate.
    fn block(frames: usize, first: f32) -> RenderedAudio {
        RenderedAudio {
            // Two channels, each sample its own frame index from `first`.
            samples: (0..frames)
                .flat_map(|i| [first + i as f32, first + i as f32])
                .collect(),
            n_channels: 2,
            n_frames: frames,
            sample_rate: 48_000,
            sample_pos: 0,
            input_pts_us: None,
        }
    }

    /// A device that keeps asking for its stream to be built again is
    /// followed up to the limit, then waits, and is followed again as soon as
    /// the oldest rebuild leaves the window: never kept on the old stream for
    /// good (a stream whose callback stopped stays invalidated, so this
    /// reaches it too).
    #[test]
    fn a_device_asking_too_often_is_followed_again_once_the_window_has_room() {
        let start = Instant::now();
        let secs = Duration::from_secs;
        let mut reopens = Vec::new();
        for i in 0..INVALIDATION_REOPENS as u64 {
            assert!(invalidation_reopen_allowed(&mut reopens, start + secs(i)));
        }
        for later in [3, 10, 29] {
            assert!(
                !invalidation_reopen_allowed(&mut reopens, start + secs(later)),
                "{later} s"
            );
        }
        // The first rebuild leaves the window: the waiting request is
        // followed, and counted in.
        assert!(invalidation_reopen_allowed(
            &mut reopens,
            start + INVALIDATION_WINDOW
        ));
        assert!(!invalidation_reopen_allowed(
            &mut reopens,
            start + INVALIDATION_WINDOW
        ));
        assert!(invalidation_reopen_allowed(
            &mut reopens,
            start + INVALIDATION_WINDOW + secs(1)
        ));
    }

    /// While a device that could not be opened again after asking for its
    /// stream to be rebuilt waits for its retry, a paced source's blocks
    /// wait with it (and the source, since nothing more is read while blocks
    /// wait); a source on its own clock drops them, as before. Blocks held
    /// for a retry that does not come are dropped as unplayed.
    #[test]
    fn a_paced_source_waits_for_the_retry_and_a_live_one_does_not() {
        let mut paced = Epoch::new(EpochKind::Stream, None);
        paced.paced = true;
        paced.device_failed = true;
        paced.reopen_failed = true;
        assert!(paced.holds_for_retry());
        assert!(paced.unplayable(block(256, 0.0)).is_none());
        assert!(paced.unplayable(block(256, 256.0)).is_none());
        assert_eq!(paced.pending.len(), 2);
        assert_eq!(paced.dropped_frames, 0);
        // Not in the held blocks' format: the device is opened for theirs.
        let mono = RenderedAudio {
            n_channels: 1,
            samples: vec![0.0; 64],
            n_frames: 64,
            ..block(64, 0.0)
        };
        assert!(paced.unplayable(mono).is_some());
        assert_eq!(paced.pending.len(), 2);
        assert_eq!(paced.dropped_frames, 64);
        // What the retry opens the device for.
        assert_eq!(
            paced.held_format(),
            Some(BlockFormat {
                rate: 48_000,
                channels: 2
            })
        );
        // The device is not listed at the retry: let go.
        let released = paced.release_held();
        assert_eq!(released.len(), 2);
        assert!(paced.pending.is_empty());
        assert_eq!(paced.dropped_frames, 64 + 512);
        assert!(!paced.holds_for_retry());
        assert!(paced.unplayable(block(256, 512.0)).is_some());

        let mut live = Epoch::new(EpochKind::Stream, None);
        live.device_failed = true;
        live.reopen_failed = true;
        assert!(!live.holds_for_retry());
        assert!(live.unplayable(block(256, 0.0)).is_some());
        assert_eq!(live.dropped_frames, 256);
        assert!(live.pending.is_empty());
    }

    /// A paced source's blocks go into the ring up to the level it keeps
    /// ahead and no further, in order, by parts when one does not fit, and
    /// the rest follows as the device takes what is there. Nothing is lost.
    #[test]
    fn paced_blocks_fill_the_ring_to_the_limit_and_follow_the_device() {
        let (mut producer, mut consumer) = frame_ring(2, 4096);
        let mut pending: VecDeque<(RenderedAudio, usize)> = VecDeque::new();
        for i in 0..3 {
            pending.push_back((block(300, (i * 300) as f32), 0));
        }
        let (pushed, done) = pump_into(&mut pending, &mut producer, 2, 500);
        assert_eq!(pushed, 500);
        assert_eq!(done.len(), 1, "the first block went in whole");
        assert_eq!(pending.front().map(|(_, offset)| *offset), Some(200));
        // Full to the limit: nothing more goes in.
        assert_eq!(pump_into(&mut pending, &mut producer, 2, 500).0, 0);

        // The device takes 300 frames: 300 more go in.
        let mut played = vec![0.0f32; 300 * 2];
        assert!(consumer.read_exact(&mut played));
        let (pushed, done) = pump_into(&mut pending, &mut producer, 2, 500);
        assert_eq!(pushed, 300);
        assert_eq!(done.len(), 1);
        // And the rest, once there is room for it.
        let mut more = vec![0.0f32; 500 * 2];
        assert!(consumer.read_exact(&mut more));
        played.extend_from_slice(&more);
        let (pushed, done) = pump_into(&mut pending, &mut producer, 2, 500);
        assert_eq!((pushed, done.len()), (100, 1));
        assert!(pending.is_empty());
        let mut last = vec![0.0f32; 100 * 2];
        assert!(consumer.read_exact(&mut last));
        played.extend_from_slice(&last);

        // Every frame, once, in order.
        let frames: Vec<f32> = played.chunks(2).map(|f| f[0]).collect();
        let expected: Vec<f32> = (0..900).map(|i| i as f32).collect();
        assert_eq!(frames, expected);
    }

    /// The device paces a file whatever is asked, a pipe when its writer is
    /// said to have no clock, and never the sink.
    #[test]
    fn the_input_decides_what_a_source_clock_can_be() {
        let file = Source::File { path: "a".into() };
        let pipe = Source::Pipe {
            path: "p".into(),
            drain: true,
        };
        let sink = Source::OwnSink {
            node_name: "omniphony".into(),
            description: "Omniphony".into(),
            session_priority: None,
            carrier_channels: None,
        };
        for clock in [
            SourceClock::Auto,
            SourceClock::Own,
            SourceClock::Follow,
            SourceClock::None,
        ] {
            assert!(file.device_paced(clock));
            assert!(!sink.device_paced(clock));
            assert!(!file.follows_the_writer(clock) && !sink.follows_the_writer(clock));
            let none = clock == SourceClock::None;
            assert_eq!(pipe.device_paced(clock), none);
            assert_eq!(pipe.follows_the_writer(clock), !none);
        }
    }

    /// The flag wins over the config's `latency_target`, which wins over the
    /// built-in default.
    #[test]
    fn the_latency_target_is_the_flag_then_the_config_then_the_default() {
        assert_eq!(resolve_target_latency_ms(Some(80.0), Some(500)), 80.0);
        assert_eq!(resolve_target_latency_ms(None, Some(500)), 500.0);
        assert_eq!(
            resolve_target_latency_ms(None, None),
            DEFAULT_TARGET_LATENCY_MS
        );
    }

    fn config(source: Source, target_latency_ms: f64) -> HostConfig {
        HostConfig {
            config_path: None,
            resolved_config: None,
            speaker_layout: None,
            channel_render_mode: None,
            bridge_paths: Vec::new(),
            input_request: InputRequest {
                mode: InputMode::Bridge,
                node: None,
                description: None,
                carrier_channels: None,
            },
            input_path: None,
            drain_pipe: true,
            output_file: None,
            vbap_table: None,
            log_object_positions: false,
            source,
            target_latency_ms,
            loop_bandwidth_hz: None,
            realign_threshold_ms: 20.0,
            output_target: None,
            output_rate_hz: None,
            output: OutputKind::Device,
            source_clock: SourceClock::Auto,
            continuous: true,
            offline: false,
            quantum: 1024,
            osc: OscSettings::resolve(None, &orender_engine::OscOverrides::default(), false),
            seconds: None,
            report_every: 0.0,
        }
    }

    /// A restart from the config keeps the capture unless the config asks
    /// for another one. Another latency is not another capture: the pipe
    /// advertises none, and the `own` sink advertises the new one in place.
    #[test]
    fn a_capture_is_reopened_only_when_what_it_was_opened_with_changes() {
        let pipe = |path: &str| Source::Pipe {
            path: path.into(),
            drain: true,
        };
        let sink = || Source::OwnSink {
            node_name: "omniphony".into(),
            description: "Omniphony".into(),
            session_priority: None,
            carrier_channels: None,
        };
        let key = |source: Source, ms| CaptureKey::of(&source, &config(source.clone(), ms));
        assert_eq!(key(pipe("/a"), 150.0), key(pipe("/a"), 200.0));
        assert_ne!(key(pipe("/a"), 150.0), key(pipe("/b"), 150.0));
        assert_eq!(key(sink(), 150.0), key(sink(), 200.0));
        assert_ne!(key(sink(), 150.0), key(pipe("/a"), 150.0));
    }

    /// The input asked for names its source: the sink under the name given
    /// or the default one, or what the input path is (a pipe, or a file that
    /// is there to read). A pipe with no path is an error, not a guess.
    #[test]
    fn an_input_request_names_its_source() {
        let request = |mode, node: Option<&str>| InputRequest {
            mode,
            node: node.map(str::to_string),
            description: None,
            carrier_channels: None,
        };
        assert_eq!(
            request(InputMode::Pipewire, None)
                .source(None, true, Some(7))
                .unwrap(),
            Source::OwnSink {
                node_name: DEFAULT_SINK_NODE.into(),
                description: DEFAULT_SINK_DESCRIPTION.into(),
                session_priority: Some(7),
                carrier_channels: None,
            }
        );
        assert!(matches!(
            request(InputMode::Pipewire, Some("living-room")).source(None, true, None),
            Ok(Source::OwnSink { node_name, carrier_channels: None, .. }) if node_name == "living-room"
        ));
        let pipe: PathBuf = "/nonexistent/orender.pipe".into();
        assert_eq!(
            request(InputMode::Bridge, Some("ignored"))
                .source(Some(pipe.clone()), false, None)
                .unwrap(),
            Source::Pipe {
                path: pipe,
                drain: false
            }
        );
        let file = std::env::current_exe().unwrap();
        assert_eq!(
            request(InputMode::Bridge, None)
                .source(Some(file.clone()), true, None)
                .unwrap(),
            Source::File { path: file }
        );
        assert!(
            request(InputMode::Bridge, None)
                .source(None, true, None)
                .is_err()
        );
    }

    /// Playing into the sink the renderer publishes as its input is refused;
    /// any other device, the default one, or another input, is not.
    #[test]
    fn playing_into_its_own_input_sink_is_refused() {
        let sink = Source::OwnSink {
            node_name: "omniphony".into(),
            description: "Omniphony".into(),
            session_priority: None,
            carrier_channels: None,
        };
        let pipe = Source::Pipe {
            path: "/p".into(),
            drain: true,
        };
        assert!(own_sink_loop(&sink, Some("omniphony")).is_some_and(|m| m.contains("omniphony")));
        assert_eq!(own_sink_loop(&sink, Some("alsa_output.usb-dac")), None);
        assert_eq!(own_sink_loop(&sink, None), None);
        assert_eq!(own_sink_loop(&pipe, Some("omniphony")), None);
    }

    /// An epoch that picks a stream up on the way counts the transport from
    /// its own first chunk, as its parser counts the bytes it is fed; one
    /// that saw the stream open counts as the capture does.
    #[test]
    fn an_epoch_counts_the_transport_from_its_first_chunk() {
        let transport = |bytes_end| {
            Some(Transport {
                rate: 192_000,
                channels: 2,
                format: CarrierFormat::Iec958,
                bytes_end,
            })
        };
        let mut origin = None;
        let mut in_epoch = |t: Option<Transport>, len: usize| {
            transport_in_epoch(&mut origin, t, len).map(|t| t.bytes_end)
        };
        // Picked up 1 MiB into the stream, with a 4096-byte chunk.
        assert_eq!(in_epoch(transport((1 << 20) + 4096), 4096), Some(4096));
        assert_eq!(in_epoch(transport((1 << 20) + 12288), 8192), Some(12288));
        // A pipe has no transport: nothing to rebase.
        assert_eq!(in_epoch(None, 4096), None);

        let mut origin = None;
        let from_start = transport_in_epoch(&mut origin, transport(4096), 4096);
        assert_eq!(from_start.map(|t| t.bytes_end), Some(4096));
        assert_eq!(origin, Some(0));
    }

    /// What a second of content takes on its carrier counts as a second of
    /// the stream, at the stream's rate, whatever rate the carrier is said
    /// to run at.
    #[test]
    fn a_carrier_is_counted_in_the_streams_frames() {
        let iec = |rate, channels| Transport {
            rate,
            channels,
            format: CarrierFormat::Iec958,
            bytes_end: 0,
        };
        // Bytes of `frames` carrier frames on `channels` 16-bit channels.
        let bytes = |frames: u64, channels: u64| frames * channels * 2;
        let count = |b, tr, data_type, rate| transport_frames(b, tr, Some(data_type), rate);

        // The known pipe carriers at 48 kHz, as before.
        for data_type in [1u8, 11, 12, 13, 21, 22] {
            let (rate, channels) = pipe_carrier(data_type).unwrap();
            let second = bytes(u64::from(rate), u64::from(channels));
            assert_eq!(
                count(second, iec(rate, channels), data_type, Some(48_000)),
                Some(48_000.0),
                "data type {data_type}"
            );
        }
        // DTS-HD rides 2 or 8 channels: not guessed.
        assert_eq!(pipe_carrier(17), None);

        // AC-3 and DTS at 44.1 kHz: a frame of carrier per sample. E-AC-3:
        // four. Neither needs the stream's rate, nor believes the carrier's.
        assert_eq!(
            count(bytes(44_100, 2), iec(48_000, 2), 1, None),
            Some(44_100.0)
        );
        assert_eq!(
            count(bytes(44_100, 2), iec(44_100, 2), 11, None),
            Some(44_100.0)
        );
        assert_eq!(
            count(bytes(176_400, 2), iec(192_000, 2), 21, None),
            Some(44_100.0)
        );

        // TrueHD: a MAT frame (3840 carrier frames) is 1/200 s of the top
        // rate of the family, so 960 samples at 48 kHz, 1920 at 96 kHz, 3840
        // at 192 kHz, and 960 at 44.1 kHz. Unknown until a block was rendered.
        let mat = bytes(3840, 8);
        assert_eq!(count(mat, iec(192_000, 8), 22, None), None);
        assert_eq!(count(mat, iec(192_000, 8), 22, Some(48_000)), Some(960.0));
        assert_eq!(count(mat, iec(192_000, 8), 22, Some(96_000)), Some(1920.0));
        assert_eq!(count(mat, iec(192_000, 8), 22, Some(192_000)), Some(3840.0));
        assert_eq!(count(mat, iec(192_000, 8), 22, Some(44_100)), Some(960.0));

        // DTS-HD lasts on its carrier what it lasts played.
        let second = bytes(192_000, 8);
        assert_eq!(
            count(second, iec(192_000, 8), 17, Some(96_000)),
            Some(96_000.0)
        );

        // The sink's linear PCM: 8 channels of 4-byte floats at 48 kHz.
        let pcm = Transport {
            rate: pcm::PCM_RATE_HZ,
            channels: pcm::PCM_CHANNELS,
            format: CarrierFormat::PcmF32,
            bytes_end: 0,
        };
        assert_eq!(
            transport_frames(48_000 * 8 * 4, pcm, None, Some(48_000)),
            Some(48_000.0)
        );
    }

    /// Evenly spaced bursts leave no gap. Pause bursts, a burst that went
    /// missing and stuffing are gaps of exactly the time they span; a step
    /// smaller than half a burst is not one.
    /// The count starts at the first burst. For IAMF it starts again at each
    /// burst that follows until one has given audio: a receiver that missed
    /// the descriptors drops the units before their next copy, which is not
    /// the decoder holding them.
    #[test]
    fn the_count_starts_at_the_first_burst_that_can_give_audio() {
        let iamf = spdif::DATA_TYPE_IAMF_PRIVATE;
        let base = Some((4096, 0.0));
        for data_type in [1u8, 11, 21, 22, iamf] {
            assert!(counts_from(None, data_type, false), "{data_type}");
            assert!(!counts_from(base, data_type, true), "{data_type}");
        }
        // AC-3 holds its first frames: the first burst stays the origin.
        assert!(!counts_from(base, 1, false));
        // IAMF without its descriptors yet: this burst is the origin now.
        assert!(counts_from(base, iamf, false));
    }

    #[test]
    fn a_stream_is_covered_by_its_bursts_and_its_gaps_are_found() {
        const S: u64 = 6144;
        let mut coverage = Coverage::default();
        // Nothing is a gap until the spacing is known: three steps alike.
        assert_eq!(coverage.gap_before(0), 0);
        coverage.audio_burst(0, 1792);
        coverage.audio_burst(S, 1792);
        coverage.audio_burst(2 * S, 1792);
        assert_eq!(coverage.gap_before(9 * S), 0);
        coverage.audio_burst(3 * S, 1792);
        assert_eq!(coverage.spacing, Some(S));
        for i in 4..10 {
            assert_eq!(coverage.gap_before(i * S), 0);
            coverage.audio_burst(i * S, 1792);
        }
        // Pause bursts every 256 bytes for three spacings, then audio: the
        // gaps found add up to the pause, whatever the pause bursts' own
        // spacing.
        let pause_from = 10 * S;
        let resume = 13 * S;
        let mut filled = 0;
        let mut at = pause_from;
        while at < resume {
            let gap = coverage.gap_before(at);
            if gap > 0 {
                filled += gap;
                coverage.filled_to(at);
            }
            coverage.pause_burst();
            at += 256;
        }
        let gap = coverage.gap_before(resume);
        filled += gap;
        coverage.filled_to(resume);
        coverage.audio_burst(resume, 1792);
        assert_eq!(filled, resume - pause_from);
        // The spacing was not learned from the step across the pause.
        assert_eq!(coverage.gap_before(resume + S), 0);
        coverage.audio_burst(resume + S, 1792);
        // A burst went missing: one spacing of gap.
        assert_eq!(coverage.gap_before(resume + 3 * S), S);
        coverage.filled_to(resume + 3 * S);
        coverage.audio_burst(resume + 3 * S, 1792);
        // A few bytes late is not a gap.
        assert_eq!(coverage.gap_before(resume + 4 * S + 16), 0);
    }

    /// A burst that starts before the last one was through takes over the
    /// rest of its time: that much is to drop, when the last burst's payload
    /// was whole. Bursts in step overlap nothing.
    #[test]
    fn a_burst_that_starts_early_overlaps_the_one_before() {
        const S: u64 = 6144;
        let mut coverage = Coverage::default();
        for i in 0..8 {
            assert_eq!(coverage.overlap_before(i * S), 0);
            coverage.audio_burst(i * S, 1792);
        }
        // 2048 bytes into the burst's time, past its payload (8 + 1792).
        assert_eq!(coverage.overlap_before(7 * S + 2048), S - 2048);
        // Inside its payload: not known what the decoder makes of it.
        assert_eq!(coverage.overlap_before(7 * S + 1000), 0);
        coverage.audio_burst(7 * S + 2048, 1792);
        assert_eq!(coverage.overlap_before(8 * S + 2048), 0);
    }

    /// A seek cuts a burst short: the next one starts early, then the stream
    /// goes on at its spacing from there. The odd step is not the spacing,
    /// and nothing is a gap.
    #[test]
    fn a_burst_cut_short_does_not_change_the_spacing() {
        const S: u64 = 6144;
        let mut coverage = Coverage::default();
        for i in 0..8 {
            coverage.audio_burst(i * S, 1792);
        }
        let cut = 7 * S + 1000;
        assert_eq!(coverage.gap_before(cut), 0);
        coverage.audio_burst(cut, 1792);
        for i in 1..20 {
            assert_eq!(
                coverage.gap_before(cut + i * S),
                0,
                "burst {i} after the cut"
            );
            coverage.audio_burst(cut + i * S, 1792);
        }
        assert_eq!(coverage.spacing, Some(S));
        // Another stream's spacing takes over once it has shown itself.
        let other = cut + 20 * S;
        for i in 0..4 {
            coverage.audio_burst(other + i * 2048, 1792);
        }
        assert_eq!(coverage.spacing, Some(2048));
    }

    /// The listener is behind the ring's last frame by what the ring and
    /// the device hold, and the content behind its place in the blocks by
    /// the render's own delay. Never before the stream's first sample.
    #[test]
    fn the_listener_is_placed_on_the_engines_timeline() {
        // Ring frame 48000 holds the engine's sample 96000 (the ring was
        // reopened a second into the stream); the listener hears ring frame
        // 40800 (150 ms behind).
        assert_eq!(heard_sample((48_000, 96_000), 40_800.0, 0), 88_800);
        assert_eq!(heard_sample((48_000, 96_000), 40_800.0, 1_024), 87_776);
        // Before anything is out.
        assert_eq!(heard_sample((1_024, 1_024), -7_200.0, 0), 0);
        // Silence filled a gap after the anchor and is being heard: the
        // listener is on the last sample rendered, not past it.
        assert_eq!(heard_sample((48_000, 96_000), 60_000.0, 0), 96_000);
    }

    #[test]
    fn short_paced_reads_survive_a_stalled_producer_without_changing_samples() {
        use audio_output::sync_output::{DeviceTiming, OutputCore};
        let run = |force_gap: bool, stall: bool| {
            let (mut producer, consumer) = frame_ring(2, 1024);
            let telemetry = Arc::new(SyncTelemetry::new());
            let mut cfg = OutputCoreConfig::new(2, 48_000, 48_000, 40);
            cfg.servo.pacing = audio_sync::Pacing::Device;
            let mut core =
                OutputCore::new(cfg, consumer, Arc::new(SourceTap::new()), telemetry.clone());
            let mut pending = VecDeque::from([(block(1024, 1.0), 0)]);
            let mut output = vec![0.0; 16 * 80];
            for (cycle, out) in output.as_chunks_mut::<80>().0.iter_mut().enumerate() {
                // Six reads exhaust the initial reserve. Compare with a
                // control that has the same gap and the same restart fade.
                let starve = force_gap && (3..=7).contains(&cycle);
                // After refilling on cycle 8, cover five consecutive reads
                // normally or seven if the producer has seen an underrun.
                let last = if force_gap { 14 } else { 12 };
                if !(starve || stall && (9..=last).contains(&cycle)) {
                    let limit = paced_level(
                        96,
                        telemetry.paced_demand_frames(),
                        48_000,
                        telemetry.underruns() != 0,
                    );
                    pump_into(&mut pending, &mut producer, 2, limit);
                }
                let pos = (cycle * 40) as f64;
                let timing = DeviceTiming {
                    t_s: pos / 48_000.0,
                    position_frames: pos,
                    heard_delay_s: 0.02,
                };
                assert_eq!(core.process(timing, out, 2), 40);
            }
            assert_eq!(telemetry.underruns(), u64::from(force_gap));
            assert_eq!(telemetry.snapshot().short_reads, 0);
            assert!(output.iter().any(|&v| v != 0.0));
            output.into_iter().map(f32::to_bits).collect::<Vec<_>>()
        };
        for force_gap in [false, true] {
            assert_eq!(run(force_gap, true), run(force_gap, false));
        }
    }

    /// A paced source whose latency target is shorter than one device
    /// callback still plays: the level it keeps ahead is raised to what the
    /// output says a callback asks for. At 10 ms (480 frames) under a
    /// 1024-frame callback, the device used to find too little to play
    /// anything, stayed silent without draining the ring, and the blocks
    /// waiting for room in it kept the host from reading its input, for ever.
    #[test]
    fn a_paced_target_shorter_than_a_callback_still_plays() {
        use audio_output::sync_output::{DeviceTiming, OutputCore};
        let (mut producer, consumer) = frame_ring(2, 48_000 * 4);
        let tap = Arc::new(SourceTap::new());
        let telemetry = Arc::new(SyncTelemetry::new());
        let mut core_config = OutputCoreConfig::new(2, 48_000, 48_000, 8192);
        core_config.servo.pacing = audio_sync::Pacing::Device;
        core_config.servo.target_latency_s = 0.010;
        let mut core = OutputCore::new(core_config, consumer, tap, Arc::clone(&telemetry));
        let target_frames = 480;
        let mut pending: VecDeque<(RenderedAudio, usize)> =
            (0..40).map(|i| (block(1024, i as f32), 0)).collect();
        let mut out = vec![0.0f32; 1024 * 2];
        let mut heard = 0usize;
        for cycle in 0..100 {
            let limit = paced_level(
                target_frames,
                telemetry.snapshot().paced_demand_frames,
                48_000,
                telemetry.underruns() != 0,
            );
            pump_into(&mut pending, &mut producer, 2, limit);
            let timing = DeviceTiming {
                t_s: cycle as f64 * 1024.0 / 48_000.0,
                position_frames: cycle as f64 * 1024.0,
                heard_delay_s: 0.02,
            };
            core.process(timing, &mut out, 2);
            heard += usize::from(out.iter().any(|sample| *sample != 0.0));
        }
        assert!(pending.is_empty(), "{} blocks still wait", pending.len());
        assert!(heard >= 38, "only {heard} cycles of 100 played anything");
        // With the target alone as the level, nothing ever plays.
        assert_eq!(paced_level(480, 0.0, 48_000, false), 480);
        assert_eq!(paced_level(480, 1024.0 + 64.0, 48_000, false), 2177);
        assert_eq!(paced_level(7200, 1088.0, 48_000, false), 7200);
    }

    /// A capture opened for a run is read from its first byte: what its
    /// reader has queued by the time the session returns is the start of
    /// the input, not something left over. (It was discarded like a kept
    /// capture's backlog: a file opened in place of a pipe, whose reader the
    /// session waits out, lost its head, or all of it when it was short.)
    #[cfg(unix)]
    #[test]
    fn a_file_opened_in_place_of_a_pipe_is_read_from_its_first_byte() {
        let dir = std::env::temp_dir();
        let fifo = dir.join(format!("orender-sync-session-{}.fifo", std::process::id()));
        let file = dir.join(format!("orender-sync-session-{}.bin", std::process::id()));
        let content: Vec<u8> = (0..100u8).collect();
        std::fs::write(&file, &content).unwrap();
        let pipe = Source::Pipe {
            path: fifo.clone(),
            drain: false,
        };
        let mut session = HostSession::default();
        session.open(&pipe, &config(pipe.clone(), 150.0)).unwrap();
        let from_file = Source::File { path: file.clone() };
        session
            .open(&from_file, &config(from_file.clone(), 150.0))
            .unwrap();
        let capture = session.current().unwrap();
        let mut read = Vec::new();
        while let Ok(msg) = capture.recv_timeout(Duration::from_secs(5)) {
            match msg {
                ReaderMsg::Chunk { bytes, .. } => read.extend_from_slice(&bytes),
                ReaderMsg::End => break,
                ReaderMsg::Start => {}
            }
        }
        drop(session);
        let _ = std::fs::remove_file(&fifo);
        let _ = std::fs::remove_file(&file);
        assert_eq!(read, content);
    }

    /// An output that is not playing takes nothing and says nothing: the
    /// frames rendered for it are neither events nor a loss, and the count
    /// moves so that what plays when it is back has the latency it has.
    #[test]
    fn an_output_that_is_not_playing_takes_nothing() {
        let mut ep = Epoch::new(EpochKind::Stream, None);
        assert!(!ep.output_lost());
        ep.output_report = OutputReport::Missing;
        assert!(ep.output_lost());
        // Counted on the transport: the frames were counted in.
        ep.transport_base = Some((0, 0.0));
        ep.last_transport = Some(Transport {
            rate: 48_000,
            channels: 8,
            format: CarrierFormat::PcmF32,
            bytes_end: 0,
        });
        for _ in 0..47 {
            ep.drop_unplayed(1024);
        }
        assert!(ep.events.is_empty(), "not a discontinuity");
        assert_eq!(ep.dropped_frames, 47 * 1024);
        assert_eq!(ep.pushed_frames, 0);
        assert_eq!(ep.tap.offset(), -(47.0 * 1024.0));
        // Counted as what the decoder delivered: they never were in.
        let mut decoded = Epoch::new(EpochKind::Stream, None);
        decoded.drop_unplayed(1024);
        assert_eq!(decoded.tap.offset(), 0.0);
    }

    fn watch() -> OutputWatch {
        OutputWatch {
            next_poll: Instant::now(),
            seen_absent: false,
            retry_armed: false,
            last_device: None,
        }
    }

    /// A named device that stays listed does not reopen the output; gone
    /// and back, it does.
    #[test]
    fn a_named_device_reopens_the_output_once_seen_gone_and_back() {
        let mut watch = watch();
        let dac = || Some("dac".to_owned());
        assert!(watch.observe(dac()));
        assert!(watch.observe(dac()));
        assert!(!watch.seen_absent, "there all along: it failed otherwise");
        assert!(!watch.observe(None));
        assert!(watch.observe(dac()));
        assert!(watch.seen_absent);
    }

    /// With no device named, the default switched from an endpoint the
    /// output can open to one it cannot (stereo for six channels), then
    /// back, while both stay listed: the switch back reopens the output
    /// (#1080, the remaining variant of the WASAPI recovery finding).
    #[test]
    fn a_default_endpoint_switched_back_reopens_the_output() {
        let mut watch = watch();
        // Lost on the stereo default: the reopen and its retry failed there.
        assert!(watch.observe(Some("Speakers (stereo)".to_owned())));
        assert!(watch.observe(Some("Speakers (stereo)".to_owned())));
        assert!(!watch.seen_absent, "the same default: nothing to retry");
        // The default goes back to the eight-channel endpoint.
        assert!(watch.observe(Some("Speakers (7.1)".to_owned())));
        assert!(watch.seen_absent, "another default reopens the output");
    }

    /// The retry armed after a failed reopen is made once: made on a
    /// paced source's held audio and failed, the same device a poll later
    /// opens nothing (closing the epoch would reset the decoder for the
    /// same failure); the default switched back still does.
    #[test]
    fn a_failed_paced_retry_is_used_up() {
        let mut watch = watch();
        let now = Instant::now();
        watch.arm_retry(now);
        assert_eq!(watch.next_poll, now + OUTPUT_POLL);
        // The poll the retry waited for: the stereo default is there, and
        // the retry is due.
        assert!(watch.observe(Some("Speakers (stereo)".to_owned())));
        assert!(watch.seen_absent, "the armed retry is due");
        // Paced source: the held audio's reopen fails on it.
        watch.retry_failed();
        assert!(watch.observe(Some("Speakers (stereo)".to_owned())));
        assert!(!watch.seen_absent, "the same device: the retry is used up");
        // Armed once per watch.
        watch.arm_retry(now);
        assert!(!watch.seen_absent, "not armed twice");
        // The default goes back to the endpoint the output opens.
        assert!(watch.observe(Some("Speakers (7.1)".to_owned())));
        assert!(watch.seen_absent, "another default reopens the output");
    }

    /// A source clock asked for where the input has only one changes
    /// nothing to reopen: the sink's is the renderer's, a file's the
    /// device's. On a pipe, `none` hands the pace to the device, and that is
    /// another playback; so is any other setting.
    #[test]
    fn a_clock_the_input_cannot_have_reopens_nothing() {
        let settings = |clock| OutputSettings {
            target_ms: 150.0,
            output_target: None,
            loop_bandwidth_hz: None,
            realign_threshold_ms: 20.0,
            source_clock: clock,
            output_rate_hz: None,
            output: OutputKind::Device,
        };
        let sink = Source::OwnSink {
            node_name: "omniphony".into(),
            description: "x".into(),
            session_priority: None,
            carrier_channels: None,
        };
        let pipe = Source::Pipe {
            path: "/run/x.pipe".into(),
            drain: false,
        };
        let auto = settings(SourceClock::Auto);
        for clock in [SourceClock::Own, SourceClock::Follow, SourceClock::None] {
            assert!(sink.same_playback(&auto, &settings(clock)), "{clock:?}");
        }
        assert!(pipe.same_playback(&auto, &settings(SourceClock::Follow)));
        assert!(pipe.same_playback(&auto, &settings(SourceClock::Own)));
        assert!(!pipe.same_playback(&auto, &settings(SourceClock::None)));
        let other_target = OutputSettings {
            target_ms: 200.0,
            ..settings(SourceClock::Own)
        };
        assert!(!sink.same_playback(&auto, &other_target));
    }

    /// An output reopened under a running stream starts its ring at 0, and
    /// the source's count moves with it: the frame the new ring starts on is
    /// the one that follows what the old ring was given.
    #[test]
    fn a_reopened_output_keeps_the_streams_count() {
        let mut ep = Epoch::new(EpochKind::Stream, None);
        // 2048 frames of hold before the first block, then 48000 pushed and
        // a block of 300 with 100 already in the ring.
        ep.transport_base = Some((4096, 0.0));
        ep.pushed_frames = 48_000;
        ep.pending.push_back((block(300, 0.0), 100));
        ep.note(
            Stage::Decoder,
            -1_536,
            DiscontinuityReason::DecoderShortfall,
            true,
        );
        let tap = Arc::clone(&ep.tap);

        ep.restart_count();

        assert_eq!(ep.pushed_frames, 0);
        assert!(ep.pending.is_empty());
        assert_eq!(ep.dropped_frames, 200);
        // 50248 received when 48200 had gone to the old ring: 2048 ahead of
        // the new ring's frame 0, the same hold as before.
        assert_eq!(ep.transport_base, Some((4096, -48_200.0)));
        assert!(!Arc::ptr_eq(&tap, &ep.tap), "the new servo reads a new tap");
        assert_eq!(ep.tap.offset(), -1_536.0, "what was lost is still lost");
    }

    /// Frames lost on the way to the ring move the source's count when it
    /// is the transport's (they were counted in), and silence that fills a
    /// gap does not (it is as long as the gap). A new phase forgets the
    /// losses and keeps the render's own delay.
    #[test]
    fn what_is_lost_moves_the_count_and_what_fills_a_gap_does_not() {
        let mut ep = Epoch::new(EpochKind::Stream, None);
        ep.follow_render_delay(1_024);
        assert_eq!(ep.tap.offset(), 1_024.0);
        assert!(
            ep.events.is_empty(),
            "the delay the epoch starts with is no event"
        );

        ep.note(
            Stage::Decoder,
            -1_536,
            DiscontinuityReason::DecoderShortfall,
            true,
        );
        ep.note(Stage::Deframer, 4_800, DiscontinuityReason::GapFill, false);
        assert_eq!(ep.tap.offset(), 1_024.0 - 1_536.0);
        assert_eq!(ep.events.len(), 2);

        ep.follow_render_delay(0);
        assert_eq!(ep.tap.offset(), -1_536.0);
        assert_eq!(ep.events.len(), 3);

        ep.follow_render_delay(2_048);
        ep.restart_transport();
        assert_eq!(ep.tap.offset(), 2_048.0);
        assert_eq!(ep.transport_base, None);
    }

    /// A file holds one format: a block in another starts it over, so the
    /// header always describes the samples under it.
    #[test]
    fn a_file_starts_over_on_another_format() {
        let dir = std::env::temp_dir().join(format!("sync-host-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.raw");
        let mut file = FileState {
            destination: path.to_string_lossy().into_owned(),
            container: FileSinkFormat::RawF32,
            open: None,
        };
        let stereo_48 = BlockFormat {
            rate: 48_000,
            channels: 2,
        };
        let stereo_44 = BlockFormat {
            rate: 44_100,
            channels: 2,
        };
        file.write(stereo_48, &[1.0; 8], || None).unwrap();
        file.write(stereo_48, &[1.0; 8], || None).unwrap();
        file.flush();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 16 * 4);
        file.write(stereo_44, &[2.0; 6], || None).unwrap();
        file.flush();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 6 * 4);
        drop(file);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
