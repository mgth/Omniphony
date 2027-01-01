//! An epoch: one stream's playback (or the idle feed's), with its ring,
//! clock tap and output, and the frames it pushed and dropped. Rendered
//! blocks are played here: into the file the run writes, or into the
//! device's ring ([`push_blocks`]); [`super::feed`] says what goes in,
//! [`super::device`] opens what they play on.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use audio_output::sync_output::{SourceTap, SyncSnapshot, SyncTelemetry, reference_now_s};
use audio_output::{CafChannelDesc, FileAudioWriter, FileSinkFormat};
use audio_rt::Producer;
use audio_sync::{Accounting, DiscontinuityEvent, DiscontinuityReason, InFlightAudit, Stage};
use orender_engine::engine::{Engine, RenderedAudio};

use super::cycle_wait::{self, paced_level};
use super::device::{Device, OUTPUT_WAIT, OpenOutput, OutputReport};
use super::feed::{Coverage, Feed, push_fill, transport};
use super::reader;
use super::telemetry::HostTelemetry;
use super::{Controls, HostConfig, OutputKind, OutputSettings, Source};

/// The low point of what is in flight is taken over this long (s): longer
/// than any decoder's batch (TrueHD delivers every 20 ms).
const AUDIT_WINDOW_S: f64 = 0.2;
/// A change of what is in flight below this is nothing (frames).
const AUDIT_TOLERANCE_FRAMES: f64 = 8.0;
/// `RenderedAudio::sample_pos` of a block the host made itself (silence for
/// a gap, the cycle that ends a stream): it has no place on the engine's
/// timeline.
pub(super) const FILL_POS: u64 = u64::MAX;

/// What a device may still have to play once it says that all is heard (s): not
/// every backend knows the whole of its delay.
const DEVICE_HOLDS_S: f64 = 0.1;

/// What an epoch plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EpochKind {
    /// A stream of the capture.
    Stream,
    /// Nothing: silence the host feeds on its own clock while a speaker or
    /// object test is armed, for the render to inject the test into.
    Idle,
}

/// What a rendered block is made of, and so what an output is opened for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BlockFormat {
    /// The stream's rate, which the render follows (Hz).
    pub(super) rate: u32,
    /// The output's width: the layout's speakers, or the binaural pair.
    pub(super) channels: usize,
}

/// The file the run writes. One for the run, shared by its epochs: a capture
/// holds every stream of the run, and a regular file opened again would
/// start over.
pub(super) type FileOut = Rc<RefCell<FileState>>;

/// See [`FileOut`]. The writer is opened for the first block's format. A
/// block in another format (a stream at another rate, another output width)
/// cannot continue what is there: the samples are written as they come, so
/// they would sit under a header that describes the ones before them. That
/// block starts the file over.
pub(super) struct FileState {
    destination: String,
    container: FileSinkFormat,
    open: Option<(FileAudioWriter, BlockFormat)>,
    /// No file is named, and [`Self::write`] has said so.
    unnamed_said: bool,
}

impl FileState {
    /// The file `output` asks for, if it is one.
    pub(super) fn for_output(output: &OutputKind) -> Option<FileOut> {
        match output {
            OutputKind::Device => None,
            OutputKind::File {
                destination,
                format,
            } => Some(Rc::new(RefCell::new(FileState {
                destination: destination.clone(),
                container: *format,
                open: None,
                unnamed_said: false,
            }))),
        }
    }

    /// Write a block. `speakers` gives the speakers' positions (azimuth,
    /// elevation, distance) when the render is one of a speaker array.
    /// Whether it was written: with no file named, the first block is an
    /// error and the next ones are let go without making another.
    pub(super) fn write(
        &mut self,
        format: BlockFormat,
        samples: &[f32],
        speakers: impl FnOnce() -> Option<Vec<[f32; 3]>>,
    ) -> Result<bool> {
        if self.destination.is_empty() {
            if std::mem::replace(&mut self.unnamed_said, true) {
                return Ok(false);
            }
            anyhow::bail!(
                "the output is a file and none is named (`output_file`; `-` is standard output)"
            );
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
            .with_context(|| format!("writing '{}'", self.destination))?;
        Ok(true)
    }

    pub(super) fn flush(&mut self) {
        if let Some((writer, _)) = self.open.as_mut()
            && let Err(e) = writer.flush()
        {
            log::error!("sync host: flushing the output file: {e}");
        }
    }
}

/// One stream's playback: ring, clock tap and output stream.
pub(super) struct Epoch {
    pub(super) kind: EpochKind,
    /// The device's ring and stream, once a block has said what to open it
    /// for; always `None` when the output is a file.
    pub(super) device: Option<Device>,
    /// The device could not be opened, or its stream failed and was released
    /// ([`Self::release_failed_output`]): not tried again for this epoch (the
    /// host opens another epoch when the device is there again).
    pub(super) device_failed: bool,
    /// The device asked for its stream to be built again and could not be
    /// opened then (a driver still reconfiguring): the host tries again
    /// once it lists the device, without waiting to see it gone first.
    pub(super) reopen_failed: bool,
    /// The next open follows [`Self::follow_invalidation`].
    pub(super) reopening_after_invalidation: bool,
    /// The file the run writes, when the output is one.
    pub(super) file: Option<FileOut>,
    /// The stream's rate, once a block has been rendered: what its frames
    /// are counted at on the transport.
    pub(super) stream_rate: Option<u32>,
    pub(super) tap: Arc<SourceTap>,
    pub(super) telemetry: Arc<SyncTelemetry>,
    /// The device paces the source: rendered blocks wait in `pending` until
    /// the ring is below `pace_limit_frames` (or what the device needs, when
    /// that is more: [`paced_level`]), and nothing is dropped.
    pub(super) paced: bool,
    pub(super) pace_limit_frames: usize,
    /// Highest paced buffer override reported for this device.
    reported_pace_limit: usize,
    /// Rendered blocks not in the ring yet, each with the frames of it
    /// already pushed.
    pub(super) pending: VecDeque<(RenderedAudio, usize)>,
    /// What is rendered now was held back by the engine, whose look-ahead may
    /// have been turned off since: what comes in is ahead of it.
    pub(super) held_back: bool,
    /// The stream is over: the epoch closes once `pending` is empty and what
    /// is in the ring has played.
    pub(super) finishing: bool,
    /// What the feed keeps of the stream: its deframer and the count of
    /// its frames on the transport ([`Feed`]).
    pub(super) feed: Feed,
    pub(super) pushed_frames: u64,
    pub(super) dropped_frames: u64,
    /// Frames the full ring refused since the device was opened: delivered
    /// by the decoder all the same.
    pub(super) refused_frames: u64,
    /// Finds the frames a stage lost or made up without saying so.
    pub(super) audit: InFlightAudit,
    accounting: Accounting,
    /// What was lost or made up, for the host to log and count.
    pub(super) events: Vec<DiscontinuityEvent>,
    /// The render's own delay (frames) the source's count allows for;
    /// `None` until it was first read.
    render_delay: Option<u64>,
    /// A ring frame and the engine's sample that sits there: where the
    /// listener is on the engine's timeline, from where it is in the ring.
    anchor: Option<(u64, u64)>,
    pub(super) started: Instant,
    /// When the device was last opened: how long it has had to start.
    pub(super) device_opened: Instant,
    /// The servo's last state on each device this epoch closed on the way
    /// (the output reopened for another format): the host adds their counts
    /// to its totals.
    pub(super) closed: Vec<SyncSnapshot>,
    /// The output file could not be written: the run ends on it.
    pub(super) fatal: Option<anyhow::Error>,
    /// What the clients were last told of this epoch's output.
    pub(super) output_report: OutputReport,
    /// Set at end of stream: the epoch is dropped once what it queued has
    /// played. The engine thread never waits for it.
    pub(super) ending_at: Option<Instant>,
    write_error_logged: bool,
}

/// An epoch is over: its counts, and those of the devices it closed on the
/// way, stay in the totals.
pub(super) fn close_epoch(telemetry: &mut HostTelemetry, ep: &mut Epoch) {
    for event in ep.events.drain(..) {
        telemetry.note_discontinuity(&event);
    }
    for closed in ep.closed.drain(..) {
        telemetry.close_epoch(&closed);
    }
    telemetry.close_epoch(&ep.telemetry.snapshot());
}

impl Epoch {
    pub(super) fn new(kind: EpochKind, file: Option<FileOut>) -> Self {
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
            held_back: false,
            finishing: false,
            feed: Feed::new(),
            pushed_frames: 0,
            dropped_frames: 0,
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
        }
    }

    /// A device was closed under a stream that goes on: the next one starts
    /// with an empty ring, a new servo and a new clock tap, and counts its
    /// frames from 0. The source's count is moved by what went to the old
    /// ring, so the next ring's first frame is still the stream's frame that
    /// follows them, and the decoder's hold stays inside the measurement.
    pub(super) fn restart_count(&mut self) {
        // What waited for the old ring was made for it.
        let waiting: u64 = self
            .pending
            .drain(..)
            .map(|(block, offset)| (block.n_frames - offset) as u64)
            .sum();
        self.dropped_frames += waiting;
        let gone = (self.pushed_frames + waiting) as f64;
        self.feed.transport_base = self
            .feed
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
    pub(super) fn counts_transport(&self) -> bool {
        self.feed.transport_base.is_some() && transport(self).is_some()
    }

    /// The count of the source's frames starts over at the next burst (a
    /// new phase: another content, another rate, a stream that stopped).
    /// What was lost before is behind the new origin; the render's own
    /// delay is not.
    pub(super) fn restart_transport(&mut self) {
        self.feed.transport_base = None;
        self.feed.burst_decoded = false;
        self.feed.coverage = Coverage::default();
        self.feed.fill_carry = 0.0;
        self.feed.trim_frames = 0;
        self.audit.reset();
        self.tap
            .account(self.render_delay.unwrap_or(0) as i64 - self.tap.offset() as i64);
    }

    /// `delta` frames were made up (positive) or lost (negative) between the
    /// capture point and the ring. With `counted`, the source's count is
    /// moved by as much, so the latency stays the one a frame really has;
    /// without, the frames are in step already (silence that fills a gap of
    /// the same length).
    pub(super) fn note(
        &mut self,
        stage: Stage,
        delta: i64,
        reason: DiscontinuityReason,
        counted: bool,
    ) {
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
    pub(super) fn follow_render_delay(&mut self, frames: u64) {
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
    pub(super) fn heard_position(&self, now_s: f64) -> Option<(u64, u32)> {
        let device = self.device.as_ref()?;
        if !device.output.is_streaming() {
            return None;
        }
        let heard = self.telemetry.heard_frame(now_s)?;
        let sample = heard_sample(self.anchor?, heard, self.render_delay.unwrap_or(0));
        Some((sample, device.format.rate))
    }

    pub(super) fn wait_for_room(&self) {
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
    pub(super) fn pump_pending(&mut self, engine: &mut Engine) {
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

    /// What was rendered for a paced output is heard on it before it is closed
    /// for one at another rate. No longer than it lasts, and what an output may
    /// take to start.
    fn play_out(&mut self, engine: &mut Engine, ctx: &PlayCtx<'_>) {
        let Some(device) = self.device.as_ref().filter(|_| self.paced) else {
            return;
        };
        let taken = |ep: &Self, d: &Device| {
            let ring = d.producer.capacity() - d.producer.free();
            ep.pushed_frames.saturating_sub(ring as u64)
        };
        let waiting = self.pending.iter().map(|(b, from)| b.n_frames - from);
        let end = self.pushed_frames + waiting.sum::<usize>() as u64;
        let rate = f64::from(device.format.rate.max(1));
        let lasts = (end - taken(self, device)) as f64 / rate;
        let until = Instant::now() + Duration::from_secs_f64(lasts) + OUTPUT_WAIT;
        // What comes before `end` is yet to be taken, or heard. (An output that
        // has played and stopped is not waited for.)
        let playing = |ep: &Self| {
            ep.device.as_ref().is_some_and(|d| {
                let gone = d.output.invalidated();
                // (Read first: an output that starts in between has not stopped.)
                let heard = ep.telemetry.heard_frame(reference_now_s());
                let streams = d.output.is_streaming();
                // (Or a cycle more, for one of long cycles.)
                let holds = ep
                    .telemetry
                    .paced_demand_frames()
                    .max(DEVICE_HOLDS_S * rate);
                let late = |heard| taken(ep, d) < end || heard < end as f64 + holds;
                !gone && heard.is_none_or(|heard| streams && late(heard))
            })
        };
        let mut fed = 0;
        while playing(self)
            && !self.output_lost()
            && !sys::ShutdownHandle::is_requested()
            && Instant::now() < until
        {
            // Silence behind it, always some to spare: the device goes on
            // taking whole cycles, however short, and is never left without.
            if self.pending.len() < 2 {
                fed += 1;
                push_fill(engine, self, ctx, (DEVICE_HOLDS_S * rate) as usize);
            }
            std::thread::sleep(Duration::from_millis(2));
            self.pump_pending(engine);
        }
        // What is left of that silence, behind all the rest, is not a loss.
        let left = self.pending.len().saturating_sub(fed);
        self.pending.truncate(left);
    }

    /// Once the stream is over and everything rendered is in the ring (or
    /// the file): set when the epoch closes, after what is queued has played.
    pub(super) fn finish_when_played(&mut self, held_target_ms: f64) {
        if !self.finishing || self.ending_at.is_some() || !self.pending.is_empty() {
            return;
        }
        let play_out_s = match &self.device {
            None => 0.0,
            // What the ring holds, at the device's pace.
            Some(device) if self.paced => {
                let level = device.producer.capacity() - device.producer.free();
                level as f64 / device.format.rate as f64 + DEVICE_HOLDS_S
            }
            // What the latency holds.
            Some(_) => held_target_ms / 1e3 + 0.05,
        };
        self.ending_at = Some(Instant::now() + Duration::from_secs_f64(play_out_s));
    }
}

/// What every epoch of a run is opened with.
pub(super) struct EpochEnv<'a> {
    pub(super) config: &'a HostConfig,
    pub(super) controls: &'a Controls,
    pub(super) open_output: &'a OpenOutput,
}

/// What playing a block may need: the run's environment, and the settings
/// and latency in force now (an output is opened when a block says for what).
pub(super) struct PlayCtx<'a> {
    pub(super) env: &'a EpochEnv<'a>,
    /// The file the run writes, while its output is one.
    pub(super) file: Option<&'a FileOut>,
    /// The source playing: its clock decides how the device is run.
    pub(super) source: &'a Source,
    pub(super) settings: &'a OutputSettings,
    /// The latency a device starts at: the configured target, or what an
    /// earlier stream showed the pipeline needs.
    pub(super) target_ms: f64,
}

/// A new epoch. Its output is opened by its first block: the device, or
/// `file` for a stream when the run writes one.
pub(super) fn open_epoch(kind: EpochKind, file: Option<&FileOut>) -> Epoch {
    // The idle feed plays on the device, whatever the run writes.
    let file = file.filter(|_| kind == EpochKind::Stream);
    Epoch::new(kind, file.map(Rc::clone))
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

/// Play rendered blocks: into the file the run writes, or into the device's
/// ring, opened for the first block's format and again when a block comes in
/// another one.
pub(super) fn push_blocks(
    engine: &mut Engine,
    ep: &mut Epoch,
    ctx: &PlayCtx<'_>,
    blocks: Vec<RenderedAudio>,
) {
    // (Turned on since the chunk came in.)
    ep.held_back |= engine.holds_back();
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
                Ok(false) => ep.dropped_frames += frames,
                Ok(true) => {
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
            let rate = ep.device.as_ref().map(|d| d.format.rate);
            if ep.held_back || rate.is_some_and(|rate| rate != format.rate) {
                ep.play_out(engine, ctx);
            }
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
            ep.feed.trim_frames.min(frames)
        };
        let frames = frames - trim;
        let from = trim as usize * format.channels;
        let pushed = device.producer.push(&block.samples[from..]) as u64;
        ep.pushed_frames += pushed;
        if block.sample_pos != FILL_POS {
            ep.anchor = Some((ep.pushed_frames, block.sample_pos + trim + pushed));
        }
        if trim > 0 {
            ep.feed.trim_frames -= trim;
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

pub(super) fn describe(ep: &Epoch, stats: &reader::ReaderStats) -> String {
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
    use audio_input::reader::{CarrierFormat, Transport};
    use audio_output::sync_output::OutputCoreConfig;
    use audio_rt::frame_ring;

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
        ep.feed.transport_base = Some((0, 0.0));
        ep.feed.last_transport = Some(Transport {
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

    /// An output reopened under a running stream starts its ring at 0, and
    /// the source's count moves with it: the frame the new ring starts on is
    /// the one that follows what the old ring was given.
    #[test]
    fn a_reopened_output_keeps_the_streams_count() {
        let mut ep = Epoch::new(EpochKind::Stream, None);
        // 2048 frames of hold before the first block, then 48000 pushed and
        // a block of 300 with 100 already in the ring.
        ep.feed.transport_base = Some((4096, 0.0));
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
        assert_eq!(ep.feed.transport_base, Some((4096, -48_200.0)));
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
        assert_eq!(ep.feed.transport_base, None);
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
            unnamed_said: false,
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

    /// A live run with no file named goes on for as long as it likes: it
    /// says so once, and makes no error for each block after.
    #[test]
    fn a_file_nobody_named_is_an_error_once() {
        let file = FileState::for_output(&OutputKind::File {
            destination: String::new(),
            format: FileSinkFormat::RawF32,
        })
        .expect("a file output");
        let format = BlockFormat {
            rate: 48_000,
            channels: 2,
        };
        let write = || file.borrow_mut().write(format, &[1.0; 8], || None);
        assert!(write().unwrap_err().to_string().contains("none is named"));
        assert!(!write().expect("said already"));
        assert!(!write().expect("said already"));
    }
}
