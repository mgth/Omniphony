//! The device side of an epoch: opening the output for a block's format
//! ([`start_device`]: ring, output core and its servo, the device's stream),
//! opening it again when the format, the channel mapping or the device asks
//! for it, and watching for a device that is not there to come back.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use audio_output::sync_output::{
    ChannelMap, OutputCore, OutputCoreConfig, SourceTap, SyncOutput, SyncOutputConfig,
    SyncTelemetry, negotiate,
};
use audio_rt::{Producer, frame_ring};
use orender_engine::engine::{Engine, RenderedAudio};
use renderer::live_params::OutputChannelMapping;

use super::epoch::{BlockFormat, Epoch, EpochKind, PlayCtx};
use super::{Controls, OutputSettings, Source};

/// Ring capacity: comfortably above any latency target.
const RING_SECONDS: f64 = 4.0;
/// The device's quantum is asked for as a duration: this many frames at
/// this rate, whatever the device's own rate.
pub(super) const QUANTUM_RATE: u32 = 48_000;

/// What the clients have been told of an epoch's output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OutputReport {
    /// Opened, not seen playing yet.
    Pending,
    Playing,
    /// Not playing: said so.
    Missing,
}

/// How long an output may take to start playing before the clients are told
/// it is not (a device that is not there leaves the stream waiting for it).
pub(super) const OUTPUT_WAIT: Duration = Duration::from_secs(2);

/// How often the devices are listed while the output is not playing, to see
/// the one asked for come back.
pub(super) const OUTPUT_POLL: Duration = Duration::from_secs(3);

/// An output that is not playing, watched until its device is there again:
/// a DAC switched on after the renderer, a headset that reconnects. The
/// stream PipeWire refused for a missing target is not linked later, and a
/// cpal device that could not be opened is not opened again by itself.
pub(super) struct OutputWatch {
    pub(super) next_poll: Instant,
    /// The device was seen missing since the output stopped: its return is
    /// what reopens the output. One that was there all along failed for
    /// another reason, which opening it again would only repeat; except one
    /// that failed to open again after asking for its stream to be rebuilt
    /// (`Epoch::reopen_failed`), which is taken as if it had been missing.
    pub(super) seen_absent: bool,
    /// That retry was set up.
    pub(super) retry_armed: bool,
    /// Where an open would play at the last poll
    /// (`controls::output_device_for`), once polled.
    pub(super) last_device: Option<Option<String>>,
}

impl OutputWatch {
    /// Take in where an open would play now (`device`: the device's name,
    /// `None` when there is none), and say whether there is a device. A
    /// device other than at the last poll (the default endpoint changed
    /// while none is named) counts as the old one gone and this one come:
    /// it reopens the output even though the list never emptied, as a
    /// default switched to an endpoint the output cannot open and back
    /// would otherwise leave it silent.
    pub(super) fn observe(&mut self, device: Option<String>) -> bool {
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
    pub(super) fn arm_retry(&mut self, now: Instant) {
        if !self.retry_armed {
            self.retry_armed = true;
            self.seen_absent = true;
            self.next_poll = now + OUTPUT_POLL;
        }
    }

    /// That retry was made on the device last observed and did not open it:
    /// it is used up. Only that device gone and back, or another one in its
    /// place, opens the output again; the same device a poll later does not.
    pub(super) fn retry_failed(&mut self) {
        self.seen_absent = false;
    }
}

/// What an epoch asks of the stream it plays on.
pub(super) trait OutputStream {
    /// See [`SyncOutput::is_streaming`].
    fn is_streaming(&self) -> bool;
    /// See [`SyncOutput::refusal`].
    fn refusal(&self) -> Option<String>;
    /// See [`SyncOutput::holds_device`].
    fn holds_device(&self) -> bool;
    /// See [`SyncOutput::invalidated`].
    fn invalidated(&self) -> bool;
}

impl OutputStream for SyncOutput {
    fn is_streaming(&self) -> bool {
        self.is_streaming()
    }
    fn refusal(&self) -> Option<String> {
        self.refusal()
    }
    fn holds_device(&self) -> bool {
        self.holds_device()
    }
    fn invalidated(&self) -> bool {
        self.invalidated()
    }
}

/// How the run opens an output for blocks of a format: [`start_device`], but
/// for the tests, which have no device. Returns it with the level a paced
/// source keeps ahead, when the device paces this one.
pub(super) type OpenOutput = dyn Fn(
    EpochKind,
    &Engine,
    &PlayCtx<'_>,
    BlockFormat,
    &Arc<SourceTap>,
    &Arc<SyncTelemetry>,
) -> Result<(Device, Option<usize>)>;

/// The device side of an epoch: opened for the format of the first block
/// rendered, and again when that format changes (another stream rate, the
/// output switched between speakers and headphones) or when the channel
/// mapping does.
pub(super) struct Device {
    pub(super) producer: Producer,
    pub(super) output: Box<dyn OutputStream>,
    /// The host the device belongs to, where a platform has several.
    pub(super) host: Option<&'static str>,
    pub(super) format: BlockFormat,
    mapping: OutputChannelMapping,
    /// The rate the device runs at: the stream's, or the one asked for.
    device_rate: u32,
    /// Included in the device's reported demand, in source frames.
    pub(super) lookahead: f64,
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

#[cfg(test)]
impl Device {
    /// A device that is `output`, playing what comes in the ring `producer`
    /// fills.
    pub(super) fn playing(
        output: Box<dyn OutputStream>,
        producer: Producer,
        format: BlockFormat,
        mapping: OutputChannelMapping,
    ) -> Self {
        Self {
            producer,
            output,
            host: None,
            format,
            mapping,
            device_rate: format.rate,
            lookahead: 0.0,
            invalidation_deferred: false,
        }
    }
}

impl Epoch {
    /// Tell the clients what became of the output: playing on the device
    /// asked for, or not playing (the stream waits for a device that is not
    /// there, or lost it). A device that comes back is reported again.
    pub(super) fn report_output(&mut self, controls: &Controls, settings: &OutputSettings) {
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

    /// Open the device for `format`, in place of the one open for another
    /// format if there is one.
    pub(super) fn open_device(&mut self, engine: &Engine, ctx: &PlayCtx<'_>, format: BlockFormat) {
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
        if self.stream_rate.is_some_and(|rate| rate != format.rate) && !self.held_back {
            // Another rate with no new stream announced: what was counted
            // was in the old rate's frames. The count starts over at the
            // next burst. (With a look-ahead the bursts at that rate are
            // counted already. It is only for a file, whose count tells the
            // gaps and nothing else.)
            self.restart_transport();
        }
        self.stream_rate = Some(format.rate);
        self.device_opened = Instant::now();
        match (ctx.env.open_output)(self.kind, engine, ctx, format, &self.tap, &self.telemetry) {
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
    pub(super) fn output_lost(&self) -> bool {
        self.device_failed || self.output_report == OutputReport::Missing
    }

    /// `frames` rendered for an output that is not playing: they go nowhere.
    /// Its ring would only fill and then refuse them block after block, and
    /// nothing was playing for them to be missing from, so this is neither
    /// an event nor a loss. The count moves as for frames a full ring
    /// refuses: what plays when the output is back has the latency it has.
    pub(super) fn drop_unplayed(&mut self, frames: u64) {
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

    /// The channel mapping is a live option: a device opened under another
    /// one is closed, and the next block opens it again.
    pub(super) fn follow_mapping(&mut self, mapping: OutputChannelMapping) {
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
    pub(super) fn follow_invalidation(&mut self, reopens: &mut Vec<Instant>) {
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
    pub(super) fn release_failed_output(&mut self) {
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
    pub(super) fn reopen_failed(&self) -> bool {
        self.reopen_failed
    }

    /// A paced source whose device asked for its stream to be built again
    /// and could not be opened then: what it renders waits for the retry
    /// (`Self::retry_held`), and the source with it, as the host takes
    /// nothing more from it while blocks wait. A source on its own clock
    /// cannot wait: what it renders meanwhile is dropped.
    pub(super) fn holds_for_retry(&self) -> bool {
        self.paced && self.reopen_failed
    }

    /// A block there is no output for: held for the retry
    /// ([`Self::holds_for_retry`]) when it is in the format of those held
    /// already (the retry opens the device for one), else dropped and
    /// handed back.
    pub(super) fn unplayable(&mut self, block: RenderedAudio) -> Option<RenderedAudio> {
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
    pub(super) fn held_format(&self) -> Option<BlockFormat> {
        self.pending.front().map(|(block, _)| BlockFormat {
            rate: block.sample_rate,
            channels: block.n_channels as usize,
        })
    }

    /// The retry, in this epoch, of a device that could not be opened after
    /// asking for its stream to be built again, now that it is listed: the
    /// blocks held for it play on it. If it does not open, they are let go.
    /// Whether the device was tried: not with nothing held to open it for.
    pub(super) fn retry_held(&mut self, engine: &mut Engine, ctx: &PlayCtx<'_>) -> bool {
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
    pub(super) fn release_held(&mut self) -> Vec<RenderedAudio> {
        self.reopen_failed = false;
        let held: Vec<(RenderedAudio, usize)> = self.pending.drain(..).collect();
        held.into_iter()
            .map(|(block, offset)| {
                self.drop_unplayed((block.n_frames - offset) as u64);
                block
            })
            .collect()
    }
}

/// Open the device for blocks of `format`: the ring, the output core with
/// its servo, and the PipeWire stream. See [`OpenOutput`].
pub(super) fn start_device(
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
            output: Box::new(output),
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

/// Why the output device asked for cannot be played on, when it is the very
/// sink this renderer publishes as its input: the rendered audio would come
/// back in to be rendered again. Refused while it is still a setting to
/// change; the message reaches the clients as the output's error.
fn own_sink_loop(source: &Source, output_target: Option<&str>) -> Option<String> {
    match (source, output_target) {
        (Source::OwnSink { node_name, .. }, Some(target)) if target == node_name => Some(format!(
            "Output device '{target}' is this renderer's own input sink: playing into it \
             would loop the audio back into the render. Select a real playback device."
        )),
        _ => None,
    }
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
}
