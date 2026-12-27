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
//!
//! This module holds the run and what it is given; an epoch's playback is
//! [`epoch`], what goes into it (deframing, the transport count, gap fill)
//! [`feed`], and the output device it plays on [`device`].

mod controls;
mod device;
mod epoch;
mod feed;
#[cfg(test)]
mod held_audio_tests;
mod pcm;
mod telemetry;

use audio_input::cycle_wait;
#[cfg(target_os = "linux")]
use audio_input::own_sink;
use audio_input::reader;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use orender_engine::OscSettings;
use orender_engine::engine::{Engine, HostSetup, LookAheadMode};

use crate::cli::decode::idle_feed::IdleFeeder;
use audio_input::InputMode;
use audio_output::FileSinkFormat;
use audio_output::control::SourceClock;
use audio_output::sync_output::reference_now_s;
pub use controls::Controls;
use controls::OutputSettings;
use reader::{ReaderMsg, spawn_file_reader, spawn_reader};
use telemetry::HostTelemetry;

use device::{OUTPUT_POLL, OutputWatch};
use epoch::{
    Epoch, EpochEnv, EpochKind, FileOut, FileState, PlayCtx, close_epoch, describe, open_epoch,
};
use feed::{feed_chunk, feed_silence, finish_stream, idle_feed_inputs, transport_in_epoch};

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

    /// Whether the engine may read ahead of what it plays: only of a file.
    /// Standard input may be anything, a capture among them.
    fn reads_ahead(&self) -> bool {
        matches!(self, Source::File { path } if path.as_os_str() != "-")
    }

    fn look_ahead(&self) -> LookAheadMode {
        if self.reads_ahead() {
            LookAheadMode::Live
        } else {
            LookAheadMode::Off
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
    /// Whether the objects' positions are logged: the renderer setting that
    /// is the command line's alone.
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
    engine.set_look_ahead_mode(source.look_ahead());
    let mut capture = session.current()?;
    // The file the run writes, while its output is one: kept across the
    // epochs (a capture holds every stream), replaced when the output is.
    let mut file_out = FileState::for_output(&settings.output);
    let env = EpochEnv {
        config,
        controls: &controls,
        open_output: &device::start_device,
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
            sit_out(&mut engine, &mut epoch, &mut telemetry, capture);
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
                            engine.set_look_ahead_mode(source.look_ahead());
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
                let ep = epoch_of_stream(&mut engine, &mut epoch, &mut telemetry, ctx.file);
                idle_feeder.note_real_frame(Instant::now());
                ep.feed.last_transport =
                    transport_in_epoch(&mut ep.feed.transport_origin, transport, bytes.len());
                feed_chunk(&mut engine, ep, &ctx, t, &bytes, skipped);
            }
            Some(ReaderMsg::End) => {
                stream_ended = true;
                end_stream(&mut engine, &mut epoch, &ctx);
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

/// The epoch a chunk of the stream plays in: the one open for it, else a new
/// one.
fn epoch_of_stream<'a>(
    engine: &mut Engine,
    epoch: &'a mut Option<Epoch>,
    telemetry: &mut HostTelemetry,
    file: Option<&FileOut>,
) -> &'a mut Epoch {
    // No epoch for it: the stream was already running when this run took the
    // capture over (a restart from the config, the end of a standby). It is
    // picked up where it is.
    // (Or the idle feed was playing: the stream takes over.)
    if epoch.as_ref().is_none_or(|ep| ep.kind == EpochKind::Idle) {
        if let Some(mut idle) = epoch.take() {
            close_epoch(telemetry, &mut idle);
            engine.reset();
        } else {
            // The output opened again in the middle of a file: what the
            // engine has read ahead goes on there.
            engine.pick_up();
        }
        log::info!("sync host: stream already running, new epoch");
    }
    epoch.get_or_insert_with(|| open_epoch(EpochKind::Stream, file))
}

/// The stream is over: what is left of it plays, and its epoch ends.
fn end_stream(engine: &mut Engine, epoch: &mut Option<Epoch>, ctx: &PlayCtx<'_>) {
    // Its output was closed for another since the last chunk: what the
    // engine has read ahead plays there.
    if epoch.is_none() && engine.holds_back() {
        *epoch = Some(open_epoch(EpochKind::Stream, ctx.file));
    }
    // (An idle epoch is not the stream's to end.)
    if let Some(ep) = epoch
        .as_mut()
        .filter(|ep| ep.kind == EpochKind::Stream && !ep.finishing)
    {
        finish_stream(engine, ep, ctx);
    }
}

/// A standby, from the output closed for it to the stream ready to be picked
/// up ([`stand_by`]).
fn sit_out(
    engine: &mut Engine,
    epoch: &mut Option<Epoch>,
    telemetry: &mut HostTelemetry,
    capture: &reader::Capture,
) {
    // The audio output goes with the port: the player that asked for it
    // plays through its own.
    if let Some(mut ep) = epoch.take() {
        close_epoch(telemetry, &mut ep);
    }
    stand_by(engine, capture);
    // What was read ahead before it is as old as what was discarded
    // meanwhile: the stream is picked up where it is.
    engine.reset();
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
    // The renderer is built from `resolved`'s render section, the CLI's
    // flags already folded into it; its debug switches are no setting.
    let host_build = orender_engine::renderer_build::HostBuildOptions {
        log_object_positions: config.log_object_positions,
    };
    let mut runtime = orender_engine::NoBridgeRuntime::build(orender_engine::NoBridgeSetup {
        config_path: config.config_path.clone(),
        config: resolved,
        live_restored,
        host_build,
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

#[cfg(test)]
mod tests {
    use super::*;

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

    /// The engine holds nothing back of what is live, whatever it is asked:
    /// only a file named as one is read ahead of.
    #[test]
    fn only_a_file_is_read_ahead_of() {
        let there = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let file = Source::of_path(there.join("Cargo.toml"), true);
        assert_eq!(file.look_ahead(), LookAheadMode::Live);
        let sink = Source::OwnSink {
            node_name: "omniphony".into(),
            description: "Omniphony".into(),
            session_priority: None,
            carrier_channels: None,
        };
        for live in [
            Source::of_path("-".into(), true),
            Source::of_path(there.join("no-such-pipe"), true),
            sink,
        ] {
            assert!(!live.reads_ahead(), "{live:?}");
            assert_eq!(live.look_ahead(), LookAheadMode::Off, "{live:?}");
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
}
