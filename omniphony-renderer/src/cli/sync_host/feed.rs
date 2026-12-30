//! What goes into an epoch: the capture's chunks deframed (IEC 61937),
//! decoded and rendered, the source's frames counted on the transport, the
//! gaps in a stream found ([`Coverage`]) and filled with silence, and the
//! clock published from that count ([`Feed`] holds that state). Linear PCM
//! and the idle feed's silence come in here too, and so does the end of a
//! stream: what the decoder still holds, drained ([`finish_stream`]).

use std::time::Instant;

use audio_sync::{DiscontinuityReason, Stage};
use bridge_api::RInputTransport;
use orender_engine::engine::{Engine, RenderedAudio};
use spdif::SpdifParser;

use super::device::QUANTUM_RATE;
use super::epoch::{Epoch, FILL_POS, PlayCtx, push_blocks};
use super::pcm;
use super::reader::{CarrierFormat, Transport};
use crate::cli::decode::idle_feed::IdleFeedInputs;

/// The longest gap in the source that is filled with silence (s). A longer
/// one is a stream that stopped: its count starts over when it resumes.
const MAX_GAP_FILL_S: f64 = 1.0;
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

/// Render what the engine still holds.
fn drain(engine: &mut Engine, ep: &mut Epoch, ctx: &PlayCtx<'_>) {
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
}

/// The stream is over: tell the decoder and render what it still holds, then,
/// for a device, a cycle of silence, so that the last frames are not left in
/// the ring for want of a whole cycle to play them with. The epoch closes once
/// that has played ([`Epoch::finish_when_played`]).
pub(super) fn finish_stream(engine: &mut Engine, ep: &mut Epoch, ctx: &PlayCtx<'_>) {
    loop {
        match engine.finish() {
            Ok(blocks) if blocks.is_empty() => break,
            Ok(blocks) => push_blocks(engine, ep, ctx, blocks),
            Err(e) => {
                log::debug!("sync host: drain error: {e:#}");
                break;
            }
        }
    }
    push_last_cycle(engine, ep, ctx, 0);
    ep.finishing = true;
}

/// The cycle of silence that the last frames of an output are played with, and
/// `more` frames of it. Returns those of the cycle.
pub(super) fn push_last_cycle(
    engine: &mut Engine,
    ep: &mut Epoch,
    ctx: &PlayCtx<'_>,
    more: usize,
) -> usize {
    let Some(format) = ep.device.as_ref().map(|d| d.format) else {
        return 0;
    };
    let cycle =
        u64::from(ctx.env.config.quantum) * u64::from(format.rate) / u64::from(QUANTUM_RATE);
    let cycle = cycle as usize + 64;
    push_fill(engine, ep, ctx, cycle + more);
    cycle
}

/// A chunk's transport position counted from an epoch's first chunk, as the
/// parser counts the bytes it is fed: the capture counts from the start of
/// its stream, which an epoch that picked the stream up on the way never saw.
/// `origin` is the epoch's: the capture's count where its first chunk began.
pub(super) fn transport_in_epoch(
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
pub(super) fn idle_feed_inputs(engine: &Engine) -> IdleFeedInputs {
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
pub(super) fn feed_silence(
    engine: &mut Engine,
    ep: &mut Epoch,
    ctx: &PlayCtx<'_>,
    t: f64,
    frames: u32,
) {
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
        if !ep.feed.pcm_shape_logged {
            ep.feed.pcm_shape_logged = true;
            log::warn!(
                "sync host: linear PCM on {} channels dropped: the input map has {}",
                tr.channels,
                pcm::INPUT_MAP.len()
            );
        }
        return;
    }
    // The count starts with the stream: there is no burst to find first.
    ep.feed.transport_base.get_or_insert((0, 0.0));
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
pub(super) fn feed_chunk(
    engine: &mut Engine,
    ep: &mut Epoch,
    ctx: &PlayCtx<'_>,
    t: f64,
    bytes: &[u8],
    skipped: u64,
) {
    ep.held_back = engine.holds_back();
    let pcm_transport = ep
        .feed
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
    if ep.feed.is_spdif.is_none() && bytes.len() >= 4 {
        ep.feed.is_spdif = Some(has_sync);
    } else if ep.feed.is_spdif == Some(false) && has_sync {
        ep.feed.is_spdif = Some(true);
        ep.restart_transport();
    }
    if ep.feed.is_spdif == Some(true) {
        // Where these bytes start on the transport: the capture's count
        // when it has one, else what was fed plus what the reader skipped.
        // Bytes that never reached the parser cut a burst: it starts again
        // from here, on the same count. The time they spanned is a gap like
        // any other, filled when the next burst shows where it ends.
        let starts_at = match ep.feed.last_transport {
            Some(tr) => tr.bytes_end.saturating_sub(bytes.len() as u64),
            None => ep.feed.parser_bytes + skipped,
        };
        let idled = ep.feed.last_transport.is_some() && skipped > 0;
        if idled && starts_at == ep.feed.parser_bytes + skipped {
            // The carrier idled: every byte is here, and what follows sits
            // that much later on it. A burst in the making is not cut; the
            // gap is filled when the next one shows where it ends.
            ep.feed.parser_origin += skipped;
        } else if starts_at != ep.feed.parser_bytes {
            if starts_at > ep.feed.parser_bytes && ep.feed.parser_bytes > ep.feed.parser_origin {
                log::warn!(
                    "sync host: {} bytes of the input never reached the deframer",
                    starts_at - ep.feed.parser_bytes
                );
            }
            ep.feed.parser.reset();
            ep.feed.parser_origin = starts_at;
        }
        ep.feed.parser.push_bytes(bytes);
        ep.feed.parser_bytes = starts_at + bytes.len() as u64;
        while let Some(packet) = ep.feed.parser.get_next_packet() {
            let at = ep.feed.parser_origin + packet.start_byte;
            if spdif::is_pause(packet.data_type) {
                // No audio, and the time passes: silence up to here, and
                // from here at the next burst.
                fill_gap(engine, ep, ctx, at);
                ep.feed.coverage.pause_burst();
                continue;
            }
            ep.feed.hold = decoder_hold_frames(packet.data_type);
            if ep.feed.data_type.is_some_and(|d| d != packet.data_type) {
                // A track change: the content and its timing start over. The
                // count restarts from where the ring is, as at the start of an
                // epoch: what the old stream's decoder never delivered must
                // not stay counted (it would raise the floor at every change).
                log::info!(
                    "sync host: IEC 61937 data type {} -> {}, new phase",
                    ep.feed.data_type.unwrap_or_default(),
                    packet.data_type
                );
                ep.restart_transport();
                ep.tap.mark_break();
            }
            ep.feed.data_type = Some(packet.data_type);
            if ep.feed.last_transport.is_none() {
                follow_pipe_carrier(ep, packet.data_type);
            }
            if log::log_enabled!(log::Level::Debug)
                && let (Some(last), Some(spacing)) =
                    (ep.feed.coverage.last_burst_at, ep.feed.coverage.spacing)
                && at.saturating_sub(last) != spacing
            {
                log::debug!(
                    "sync host: burst at byte {at}, {} after the last one ({spacing} expected), \
                     covered to {:?}, in flight {:?}",
                    at.saturating_sub(last),
                    ep.feed.coverage.covered_to,
                    ep.audit.baseline(),
                );
            }
            fill_gap(engine, ep, ctx, at);
            trim_overlap(ep, at);
            ep.feed.coverage.audio_burst(at, packet.payload.len());
            // The first burst is the count's origin, whether or not the
            // carrier it is counted on is known yet.
            if counts_from(
                ep.feed.transport_base,
                packet.data_type,
                ep.feed.burst_decoded,
            ) {
                ep.feed.transport_base = Some((at, ep.pushed_frames as f64));
                ep.audit.reset();
            }
            // Everything before this burst has been through the decoder.
            audit_in_flight(ep, t, at);
            match engine.process(&packet.payload, RInputTransport::Iec61937, packet.data_type) {
                Ok(blocks) => {
                    ep.feed.burst_decoded |= blocks.iter().any(|block| block.n_frames > 0);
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

/// What the feed keeps of an epoch's stream: the deframer, where the
/// bytes fed so far sit on the transport, the carrier they are counted on,
/// and how far the stream is covered.
pub(super) struct Feed {
    hold: u64,
    parser: SpdifParser,
    is_spdif: Option<bool>,
    /// Where the transport count starts: a byte offset and the source frames
    /// counted up to it. The first burst the parser found is frame 0 of the
    /// epoch; a pipe's carrier change rebases it.
    pub(super) transport_base: Option<(u64, f64)>,
    pub(super) last_transport: Option<Transport>,
    /// The capture's byte count where this epoch's first chunk started: 0
    /// for a stream the epoch saw open, more for one picked up on the way.
    pub(super) transport_origin: Option<u64>,
    /// `follow` source on a pipe: the carrier (frame rate, channels) its
    /// bytes are counted on, set from the data type of its bursts. `None`
    /// counts decoded frames instead.
    pipe_carrier: Option<(u32, u32)>,
    pipe_carrier_known: bool,
    /// IEC 61937 data type of the last burst: a change is a new stream.
    data_type: Option<u8>,
    /// A burst has given audio since the count last started: what
    /// [`counts_from`] asks.
    pub(super) burst_decoded: bool,
    parser_bytes: u64,
    /// Where on the transport the bytes the parser was last reset on start:
    /// a burst's place is this plus the parser's own count.
    parser_origin: u64,
    /// How far the stream is covered on its transport, to find its gaps.
    pub(super) coverage: Coverage,
    /// The fraction of a frame the last gap fill left over.
    pub(super) fill_carry: f64,
    /// Frames to drop from what the decoder delivers next: what a burst cut
    /// short holds beyond the time it was given on the transport.
    pub(super) trim_frames: u64,
    /// A PCM chunk on another channel count than the fixed input map's was
    /// refused, and said so.
    pcm_shape_logged: bool,
    /// `ORENDER_SYNC_TRACE`: one stderr line per chunk (arrival time, bytes
    /// so far, frames pushed so far), for studying a source's delivery.
    trace: bool,
    bytes_in: u64,
}

impl Feed {
    pub(super) fn new() -> Self {
        Self {
            hold: 0,
            parser: SpdifParser::new(),
            is_spdif: None,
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
            pcm_shape_logged: false,
            trace: std::env::var_os("ORENDER_SYNC_TRACE").is_some(),
            bytes_in: 0,
        }
    }
}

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
pub(super) struct Coverage {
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
    let gap = ep.feed.coverage.gap_before(at);
    if gap == 0 {
        return;
    }
    // What the look-ahead holds comes before the gap. (A file is written
    // without one.)
    if ctx.source.reads_ahead() && ep.file.is_none() {
        drain(engine, ep, ctx);
    }
    let frames = transport(ep)
        .and_then(|tr| transport_frames(gap, tr, ep.feed.data_type, ep.stream_rate))
        .filter(|_| ep.feed.transport_base.is_some());
    let format = ep.device.as_ref().map(|d| d.format);
    match (frames, format) {
        (Some(frames), Some(format)) if frames <= MAX_GAP_FILL_S * f64::from(format.rate) => {
            let whole = (frames + ep.feed.fill_carry).floor();
            ep.feed.fill_carry = frames + ep.feed.fill_carry - whole;
            push_fill(engine, ep, ctx, whole as usize);
            ep.note(
                Stage::Deframer,
                whole as i64,
                DiscontinuityReason::GapFill,
                false,
            );
            ep.feed.coverage.filled_to(at);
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
    let overlap = ep.feed.coverage.overlap_before(at);
    // A paced source holds no latency: nothing to keep in place.
    if overlap == 0 || ep.paced || ep.feed.transport_base.is_none() {
        return;
    }
    let frames = transport(ep)
        .and_then(|tr| transport_frames(overlap, tr, ep.feed.data_type, ep.stream_rate));
    if let Some(frames) = frames {
        ep.feed.trim_frames += frames.round() as u64;
    }
}

/// Silence the host makes itself, in the format the device is open for.
pub(super) fn push_fill(engine: &mut Engine, ep: &mut Epoch, ctx: &PlayCtx<'_>, frames: usize) {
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
    let (Some(tr), Some((base_bytes, base_frames))) = (transport(ep), ep.feed.transport_base)
    else {
        return;
    };
    let received = transport_frames(
        at.saturating_sub(base_bytes),
        tr,
        ep.feed.data_type,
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

/// Publish where the source stood when the chunk that ends at `t` arrived.
fn publish_clock(ep: &mut Epoch, t: f64, chunk_bytes: usize) {
    match (transport(ep), ep.feed.transport_base) {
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
            if let Some(frames) = transport_frames(bytes, tr, ep.feed.data_type, ep.stream_rate) {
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
                ep.tap.publish(t, ep.pushed_frames + ep.feed.hold);
            }
        }
    }
    ep.feed.bytes_in += chunk_bytes as u64;
    if ep.feed.trace {
        eprintln!(
            "SYNC_TRACE {t:.6} {} {}",
            ep.feed.bytes_in, ep.pushed_frames
        );
    }
}

/// Keep a pipe's carrier in step with the data type of its bursts: a track
/// change can move the player to another carrier (E-AC-3 on 192 kHz to AC-3
/// on 48 kHz). The count restarts with it (a data type change is a break).
fn follow_pipe_carrier(ep: &mut Epoch, data_type: u8) {
    let carrier = pipe_carrier(data_type);
    if carrier == ep.feed.pipe_carrier && (carrier.is_some() || ep.feed.pipe_carrier_known) {
        return;
    }
    if ep.feed.pipe_carrier_known {
        log::info!("sync host: IEC 61937 data type {data_type}, carrier now {carrier:?}");
    } else if carrier.is_none() {
        log::info!(
            "sync host: carrier of IEC 61937 data type {data_type} unknown, \
             counting decoded frames"
        );
    }
    ep.feed.pipe_carrier = carrier;
    ep.feed.pipe_carrier_known = true;
}

/// Where the bytes fed so far end on the carrier's timeline, if known.
pub(super) fn transport(ep: &Epoch) -> Option<Transport> {
    ep.feed.last_transport.or_else(|| {
        ep.feed.pipe_carrier.map(|(rate, channels)| Transport {
            rate,
            channels,
            format: CarrierFormat::Iec958,
            bytes_end: ep.feed.parser_bytes,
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
