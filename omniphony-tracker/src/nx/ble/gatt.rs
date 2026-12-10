//! Read-only GATT map (`gatt`) and the `a011` write experiment (`probe`).
//!
//! `dump` connects WITHOUT issuing the start command and prints every service
//! and characteristic, reading the readable ones, so the device can be mapped.
//! `probe` writes a command to the known write characteristic (`a011`) and
//! measures the resulting `a015` notification rate — used to test the
//! `[rate u32 LE, enable u8]` hypothesis for the start command (the start
//! command's first byte, `0x32` = 50, matches the observed ~50 Hz stream).
//!
//! Both only ever *write* to `a011`; no other characteristic is written, so a
//! firmware/DFU service (if present) is never touched.

use std::pin::Pin;
use std::time::{Duration, Instant};

use btleplug::api::{CharPropFlags, Characteristic, Peripheral as _};
use futures::{FutureExt, Stream, StreamExt};
use uuid::Uuid;

use super::device::{
    ConnectOptions, Connection, connect_raw, connect_subscribed, find_char, interruptible,
    write_type_for,
};
use super::stream::Frame;
use super::{stream, uuids};
use crate::nx::error::NxError;
use crate::shutdown::Shutdown;

/// Print a line. A reader that left is an error, not a panic, and one that
/// does not read blocks no task of the runtime: either way the command still
/// releases its link.
async fn print(line: impl Into<String>) -> Result<(), NxError> {
    use std::io::Write as _;
    let line = line.into();
    let written = tokio::task::spawn_blocking(move || writeln!(std::io::stdout(), "{line}"));
    Ok(written.await.map_err(std::io::Error::other)??)
}

/// Connect (no start command) and print the full GATT table.
pub async fn dump(opts: &ConnectOptions, stop: &Shutdown) -> Result<(), NxError> {
    let connection = connect_raw(opts, stop).await?;
    let result = interruptible(stop, dump_on(&connection)).await;
    connection.close().await;
    result
}

async fn dump_on(c: &Connection) -> Result<(), NxError> {
    let p = &c.peripheral;
    let name = p.properties().await?.and_then(|pr| pr.local_name);
    print(format!(
        "Connected: {} ({})\n",
        name.as_deref().unwrap_or("(unknown)"),
        super::device::device_address(p)
    ))
    .await?;

    let mut services: Vec<_> = p.services().into_iter().collect();
    services.sort_by_key(|s| s.uuid);
    for service in services {
        print(format!(
            "Service {} {}",
            short_uuid(&service.uuid),
            label(&service.uuid)
        ))
        .await?;
        let mut chars: Vec<Characteristic> = service.characteristics.into_iter().collect();
        chars.sort_by_key(|c| c.uuid);
        for c in chars {
            let value = if c.properties.contains(CharPropFlags::READ) {
                p.read(&c).await.ok()
            } else {
                None
            };
            let rendered = value
                .as_deref()
                .map(|v| format!("  = {}", render_value(v)))
                .unwrap_or_default();
            print(format!(
                "  {}  {:<26} {}{}",
                short_uuid(&c.uuid),
                props_str(c.properties),
                label(&c.uuid),
                rendered
            ))
            .await?;
        }
        print("").await?;
    }
    // A read that failed is shown as no value: not the tracker's doing if
    // the link went meanwhile.
    c.link_up().await
}

/// What [`probe`] writes to `a011`.
#[derive(Clone, Debug)]
pub enum ProbeAction {
    /// `[rate u32 LE, 0x01]` — request streaming at `hz`.
    Rate(u32),
    /// `[0x32, 0, 0, 0, 0x00]` — enable byte cleared; expect notifications to stop
    /// (see [`probe_stop`]).
    Stop,
    /// Arbitrary raw bytes.
    Raw(Vec<u8>),
    /// Several rates in order on ONE connection (no reconnect between them).
    Sweep(Vec<u32>),
}

/// Write command(s) to `a011`, measuring the resulting `a015` rate after each
/// for `secs`. A [`ProbeAction::Sweep`] reuses a single connection + stream so
/// it does not reconnect between rates (reconnect churn wedges the BLE link).
pub async fn probe(
    opts: &ConnectOptions,
    action: ProbeAction,
    secs: u64,
    stop: &Shutdown,
) -> Result<(), NxError> {
    let connection = connect_subscribed(opts, stop).await?;
    let result = interruptible(stop, probe_on(&connection, action, secs)).await;
    connection.close().await;
    result
}

async fn probe_on(c: &Connection, action: ProbeAction, secs: u64) -> Result<(), NxError> {
    let p = &c.peripheral;
    let write_char = find_char(p, uuids::CHAR_WRITE)
        .ok_or(NxError::MissingCharacteristic("a011 (write/start)"))?;
    let notify_char =
        find_char(p, uuids::CHAR_NOTIFY).ok_or(NxError::MissingCharacteristic("a015 (notify)"))?;
    let write_type = write_type_for(&write_char);
    let secs = secs.max(1);

    // One subscription and one notification stream across every step.
    let s = stream::frames_on(p, notify_char.uuid).await?;
    futures::pin_mut!(s);

    if matches!(action, ProbeAction::Stop) {
        return probe_stop(c, &write_char, s, secs).await;
    }

    // (label, command bytes) to run in order.
    let steps: Vec<(String, Vec<u8>)> = match &action {
        ProbeAction::Rate(hz) => vec![(format!("rate {hz}"), uuids::start_cmd(*hz).to_vec())],
        ProbeAction::Stop => Vec::new(), // `probe_stop`, above
        ProbeAction::Raw(bytes) => {
            let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            vec![(format!("cmd {hex}"), bytes.clone())]
        }
        ProbeAction::Sweep(rates) => rates
            .iter()
            .map(|r| (format!("rate {r:>4}"), uuids::start_cmd(*r).to_vec()))
            .collect(),
    };

    for (label, cmd) in &steps {
        // The window opens when the write is issued, and the count with it:
        // drop what was queued before, and count what arrives while the write
        // awaits its acknowledgement (the tracker may stream before it).
        while let Some(Some(_)) = s.next().now_or_never() {}
        let start = Instant::now();
        let write = p.write(&write_char, cmd, write_type);
        tokio::pin!(write);
        let mut acknowledged = None;
        // The window is the time asked for, whatever the acknowledgement
        // takes: frames and time are counted to its end and no further.
        let window = async {
            let sleep = tokio::time::sleep(Duration::from_secs(secs));
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    _ = &mut sleep => break,
                    r = &mut write, if acknowledged.is_none() => {
                        let refused = r.is_err();
                        acknowledged = Some(r);
                        if refused {
                            break;
                        }
                    }
                }
            }
        };
        // A lost link ends the measurement, and the steps left of a sweep.
        let (counted, _) = count(c, s.as_mut(), window, None).await?;
        let window = counted.ended.saturating_duration_since(start);
        let hz = counted.frames as f64 / window.as_secs_f64().max(1e-9);
        match acknowledged {
            Some(written) => refused(c, written).await?,
            None => {
                // Said of the tracker: not over a link that was lost.
                c.link_up().await?;
                print(format!(
                    "{label}: the write was still unacknowledged after {secs}s"
                ))
                .await?;
                // Awaited before the next step, over a link still watched.
                let (_, written) = count(c, s.as_mut(), &mut write, None).await?;
                refused(c, written.expect("no quiet limit")).await?;
            }
        }
        c.link_up().await?;
        print(format!(
            "{label:>12} -> {hz:>6.1} Hz  ({} frames, {} B)",
            counted.frames, counted.last_len
        ))
        .await?;
    }
    Ok(())
}

/// The outcome of a write. A write that failed over a link that was lost
/// says nothing about the command: the loss is the error
/// ([`NxError::LinkLost`]), even if the stack answered the write first.
async fn refused(c: &Connection, written: btleplug::Result<()>) -> Result<(), NxError> {
    if let Err(e) = written {
        c.link_up().await?;
        return Err(e.into());
    }
    Ok(())
}

/// How long without a notification says the stream has stopped (25 periods
/// at 50 Hz).
const QUIET: Duration = Duration::from_millis(500);

/// How often a measurement asks whether the link is still up.
const LINK_CHECK: Duration = Duration::from_millis(250);

/// The frames of one measurement.
struct Counted {
    frames: u64,
    /// Size of the last one.
    last_len: usize,
    last_at: Option<Instant>,
    /// When the measurement ended.
    ended: Instant,
}

/// Count the frames of `s` until `until` completes, and say what it gave; or,
/// with `quiet`, until none came for that long (`None`).
///
/// A measurement over a link that was lost, or a stream that ended, measures
/// the loss and not the tracker: it is an error ([`NxError::LinkLost`]), and
/// the link is asked about while the measurement runs, so that a long window
/// ends with it.
///
/// Invariant: the window is `until` and nothing else. The link is asked
/// about beside the count, never in its way: a slow answer neither holds the
/// frames back nor pushes the end of the window. A loss the link's watch saw
/// ends the count at the next tick, even while a check is pending.
///
/// No validation follows the count either, so that nothing sits between two
/// windows of one measurement (frames that arrive meanwhile would be counted
/// in the next, at the wrong time). The caller validates the link once, with
/// [`Connection::link_up`], after the last window it reports and before it
/// prints: the watch remembers any loss, so that covers every window before.
async fn count<T>(
    c: &Connection,
    mut s: Pin<&mut impl Stream<Item = Frame>>,
    until: impl Future<Output = T>,
    quiet: Option<Duration>,
) -> Result<(Counted, Option<T>), NxError> {
    use futures::future::FusedFuture as _;
    tokio::pin!(until);
    let silence = tokio::time::sleep(quiet.unwrap_or_default());
    tokio::pin!(silence);
    let mut check = tokio::time::interval(LINK_CHECK);
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // One check at a time, polled beside the count. The first one starts at
    // once, as the interval's first tick would have.
    let checking = c.link_up().fuse();
    tokio::pin!(checking);
    let mut counted = Counted {
        frames: 0,
        last_len: 0,
        last_at: None,
        ended: Instant::now(),
    };
    let out = loop {
        // Frames first: what is already queued when a timer is also due was
        // sent before it, and counts.
        tokio::select! {
            biased;
            frame = s.next() => match frame {
                Some(frame) => {
                    counted.frames += 1;
                    counted.last_len = frame.bytes.len();
                    counted.last_at = Some(Instant::now());
                    if let Some(quiet) = quiet {
                        silence.as_mut().reset(tokio::time::Instant::now() + quiet);
                    }
                }
                None => return Err(NxError::LinkLost),
            },
            out = &mut until => break Some(out),
            _ = &mut silence, if quiet.is_some() => break None,
            up = &mut checking, if !checking.is_terminated() => up?,
            _ = check.tick() => {
                if c.seen_lost() {
                    return Err(NxError::LinkLost);
                }
                if checking.is_terminated() {
                    checking.set(c.link_up().fuse());
                }
            }
        }
    };
    counted.ended = Instant::now();
    Ok((counted, out))
}

/// What a stop command did to the stream, from the frames counted in the
/// window before it (`before`), from its write to the stream falling quiet
/// (`during`; `quiet` false when it never did) and in the silence observed
/// after (`after`).
fn stop_verdict(before: u64, during: u64, quiet: bool, after: u64) -> &'static str {
    if !quiet || after > 0 {
        "enable=0 not honoured"
    } else if before + during == 0 {
        "nothing was streaming, no verdict"
    } else {
        "stream stopped"
    }
}

/// Whether a stop command ends the stream. The tracker may obey some time
/// after acknowledging it, so the stream is followed from the write until it
/// falls quiet, then watched: the command failed only if the stream goes on
/// through the whole observation, or comes back.
async fn probe_stop(
    c: &Connection,
    write_char: &Characteristic,
    mut s: Pin<&mut impl Stream<Item = Frame>>,
    secs: u64,
) -> Result<(), NxError> {
    let p = &c.peripheral;
    let window = Duration::from_secs(secs);
    let sleep = tokio::time::sleep;
    while let Some(Some(_)) = s.next().now_or_never() {}
    let (before, _) = count(c, s.as_mut(), sleep(window), None).await?;
    let write = p.write(
        write_char,
        &[0x32, 0, 0, 0, 0x00],
        write_type_for(write_char),
    );
    let (until_ack, written) = count(c, s.as_mut(), write, None).await?;
    refused(c, written.expect("no quiet limit")).await?;
    let acknowledged = until_ack.ended;
    let (trailing, never_quiet) = count(c, s.as_mut(), sleep(window + QUIET), Some(QUIET)).await?;
    let quiet = never_quiet.is_none();
    let (during, after) = if quiet {
        // The silence that ended the count is part of the window after.
        let rest = window.saturating_sub(QUIET);
        let (after, _) = count(c, s.as_mut(), sleep(rest), None).await?;
        (until_ack.frames + trailing.frames, after.frames)
    } else {
        (until_ack.frames, trailing.frames)
    };
    let late = trailing
        .last_at
        .filter(|_| quiet)
        .map(|last| {
            let ms = last.saturating_duration_since(acknowledged).as_millis();
            format!(" ({ms} ms after its acknowledgement)")
        })
        .unwrap_or_default();
    c.link_up().await?;
    let verdict = stop_verdict(before.frames, during, quiet, after);
    let before = before.frames;
    let since = if quiet {
        format!("{during} until it took effect{late}, {after} in the {secs}s after")
    } else {
        let watched = (window + QUIET).as_secs_f32();
        format!("{during} until its acknowledgement, {after} in the {watched}s after")
    };
    print(format!(
        "stop (enable=0): {before} notifications in the {secs}s before, {since} — {verdict}"
    ))
    .await
}

/// Count `a015` frames over `secs` on an already-subscribed connection; the
/// caller validates the link before it reports them (see [`count`]).
async fn count_frames(c: &Connection, notify_uuid: Uuid, secs: u64) -> Result<u64, NxError> {
    let s = stream::frames_on(&c.peripheral, notify_uuid).await?;
    futures::pin_mut!(s);
    let window = tokio::time::sleep(Duration::from_secs(secs.max(1)));
    Ok(count(c, s, window, None).await?.0.frames)
}

/// How the second window of [`kick`] compares with the first.
#[derive(Debug, PartialEq, Eq)]
enum Trend {
    Rose,
    Fell,
    /// Within what two windows of one steady stream differ by.
    Steady,
}

/// Compare two frame counts over equal windows. The same margin both ways (a
/// third of the lower count, and five frames): a degradation is a finding as
/// much as a recovery.
fn trend(before: u64, after: u64) -> Trend {
    let beyond = |low: u64, high: u64| high >= low + low / 3 + 5;
    if beyond(before, after) {
        Trend::Rose
    } else if beyond(after, before) {
        Trend::Fell
    } else {
        Trend::Steady
    }
}

/// Experimental: measure the `a015` rate, optionally re-arm notifications (CCCD
/// unsubscribe -> subscribe + re-start), then measure again. With `rearm =
/// false` it is a **control**: a second window with no intervention, to check
/// whether a degraded stream recovers on its own — so a spontaneous recovery is
/// not mistaken for the re-arm working (N=1 + post-hoc = Skinner's pigeon).
pub async fn kick(
    opts: &ConnectOptions,
    secs: u64,
    rearm: bool,
    stop: &Shutdown,
) -> Result<(), NxError> {
    let connection = connect_subscribed(opts, stop).await?;
    let result = interruptible(stop, kick_on(&connection, secs, rearm)).await;
    connection.close().await;
    result
}

async fn kick_on(c: &Connection, secs: u64, rearm: bool) -> Result<(), NxError> {
    let p = &c.peripheral;
    let write_char = find_char(p, uuids::CHAR_WRITE)
        .ok_or(NxError::MissingCharacteristic("a011 (write/start)"))?;
    let notify_char =
        find_char(p, uuids::CHAR_NOTIFY).ok_or(NxError::MissingCharacteristic("a015 (notify)"))?;
    let secs = secs.max(1);

    let before = count_frames(c, notify_char.uuid, secs).await?;
    c.link_up().await?;
    print(format!(
        "baseline:      {before:>4} frames / {secs}s  ({:.1} Hz)",
        before as f64 / secs as f64
    ))
    .await?;

    if rearm {
        print("re-arming: unsubscribe -> subscribe (CCCD 1->0->1) + start…").await?;
        p.unsubscribe(&notify_char).await?;
        p.subscribe(&notify_char).await?;
        p.write(
            &write_char,
            &uuids::start_cmd(50),
            write_type_for(&write_char),
        )
        .await?;
    } else {
        print("control: NO re-arm — measuring a second window to test self-recovery…").await?;
    }
    let after = count_frames(c, notify_char.uuid, secs).await?;
    c.link_up().await?;
    print(format!(
        "after:         {after:>4} frames / {secs}s  ({:.1} Hz)",
        after as f64 / secs as f64
    ))
    .await?;

    // A rise in the second window only implicates the re-arm if it does NOT
    // happen in the `--no-rearm` control. A full stall (0 Hz) appears firmware-
    // internal — only the device's short button-press has been seen to clear it.
    let r_before = before as f64 / secs as f64;
    let r_after = after as f64 / secs as f64;
    print(match (trend(before, after), rearm) {
        (Trend::Rose, true) => format!(
            "=> rate rose after re-arm: {r_before:.1} -> {r_after:.1} Hz — but N=1: run \
             `kick --no-rearm` on a degraded stream to rule out spontaneous self-recovery \
             before crediting the re-arm."
        ),
        (Trend::Rose, false) => format!(
            "=> control: rate rose to {r_after:.1} Hz WITHOUT any re-arm — self-recovery; \
             the re-arm is not what fixes it."
        ),
        (_, false) if before == 0 && after == 0 => "=> control: no frames in the second \
             window; this run neither requested a stream nor re-armed one (`probe --rate 50` \
             requests one)."
            .into(),
        (_, true) if after == 0 => "=> full stall (0 Hz) — no GATT path revived it; \
             short-press the device button."
            .into(),
        (_, false) if after == 0 => format!(
            "=> control: the stream stalled on its own ({r_before:.1} -> 0 Hz) — \
             short-press the device button."
        ),
        (Trend::Fell, true) => format!(
            "=> rate fell after re-arm: {r_before:.1} -> {r_after:.1} Hz — the re-arm did \
             not help (N=1: `kick --no-rearm` tells whether the stream degrades on its own)."
        ),
        (Trend::Fell, false) => format!(
            "=> control: rate fell on its own: {r_before:.1} -> {r_after:.1} Hz — the \
             stream is degrading."
        ),
        (Trend::Steady, _) => format!("=> no change ({r_before:.1} -> {r_after:.1} Hz)."),
    })
    .await?;
    Ok(())
}

// ── UUID labelling ──────────────────────────────────────────────────────────

/// 16-bit short for a Bluetooth SIG base UUID (`0000xxxx-0000-1000-8000-00805f9b34fb`).
fn sig_short(u: &Uuid) -> Option<u16> {
    const SIG_BASE: u128 = 0x0000_0000_0000_1000_8000_0080_5f9b_34fb;
    let v = u.as_u128();
    ((v & !(0xffff_u128 << 96)) == SIG_BASE).then_some(((v >> 96) & 0xffff) as u16)
}

/// 16-bit short for the Nx vendor base UUID (`0000xxxx-5761-7665-7341-7564696f4c74`).
fn nx_short(u: &Uuid) -> Option<u16> {
    const NX_BASE: u128 = 0x0000_0000_5761_7665_7341_7564_696f_4c74;
    let v = u.as_u128();
    ((v & !(0xffff_u128 << 96)) == NX_BASE).then_some(((v >> 96) & 0xffff) as u16)
}

/// Compact id: the 16-bit short for SIG / Nx UUIDs, else the full UUID.
fn short_uuid(u: &Uuid) -> String {
    match sig_short(u).or_else(|| nx_short(u)) {
        Some(s) => format!("{s:04x}"),
        None => u.to_string(),
    }
}

fn label(u: &Uuid) -> &'static str {
    if let Some(s) = sig_short(u) {
        return match s {
            0x1800 => "(Generic Access)",
            0x1801 => "(Generic Attribute)",
            0x180a => "(Device Information)",
            0x180f => "(Battery)",
            0x2a00 => "(Device Name)",
            0x2a01 => "(Appearance)",
            0x2a19 => "(Battery Level %)",
            0x2a23 => "(System ID)",
            0x2a24 => "(Model Number)",
            0x2a25 => "(Serial Number)",
            0x2a26 => "(Firmware Revision)",
            0x2a27 => "(Hardware Revision)",
            0x2a28 => "(Software Revision)",
            0x2a29 => "(Manufacturer Name)",
            0x2a50 => "(PnP ID)",
            _ => "(SIG)",
        };
    }
    if let Some(s) = nx_short(u) {
        return match s {
            0xa010 => "(Nx orientation service)",
            0xa011 => "(Nx start/command)",
            0xa015 => "(Nx orientation data)",
            _ => "(Nx vendor)",
        };
    }
    ""
}

fn props_str(p: CharPropFlags) -> String {
    let mut v = Vec::new();
    if p.contains(CharPropFlags::READ) {
        v.push("READ");
    }
    if p.contains(CharPropFlags::WRITE) {
        v.push("WRITE");
    }
    if p.contains(CharPropFlags::WRITE_WITHOUT_RESPONSE) {
        v.push("WRITE_NR");
    }
    if p.contains(CharPropFlags::NOTIFY) {
        v.push("NOTIFY");
    }
    if p.contains(CharPropFlags::INDICATE) {
        v.push("INDICATE");
    }
    if p.contains(CharPropFlags::BROADCAST) {
        v.push("BROADCAST");
    }
    if v.is_empty() {
        "-".to_string()
    } else {
        v.join(",")
    }
}

fn render_value(v: &[u8]) -> String {
    let hex = v
        .iter()
        .map(|b| format!("{b:02x} "))
        .collect::<String>()
        .trim_end()
        .to_string();
    let printable = !v.is_empty() && v.iter().all(|&b| (0x20..=0x7e).contains(&b));
    if printable {
        format!("{hex}  \"{}\"", String::from_utf8_lossy(v))
    } else if v.len() == 1 {
        format!("{hex}  ({})", v[0])
    } else {
        hex
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rate_change_is_reported_in_both_directions() {
        // 49 Hz then 9 Hz over 1 s and over 3 s, and back.
        assert_eq!(trend(49, 9), Trend::Fell);
        assert_eq!(trend(147, 27), Trend::Fell);
        assert_eq!(trend(9, 49), Trend::Rose);
        assert_eq!(trend(50, 0), Trend::Fell);
        assert_eq!(trend(0, 50), Trend::Rose);
        // Two windows of one steady stream.
        for (before, after) in [(50, 50), (150, 141), (141, 150), (0, 0), (3, 0), (0, 4)] {
            assert_eq!(trend(before, after), Trend::Steady, "{before} {after}");
        }
        // The margin is the same both ways.
        for (low, high) in [(30, 44), (30, 45), (100, 137), (100, 138)] {
            let rose = trend(low, high) == Trend::Rose;
            assert_eq!(trend(high, low) == Trend::Fell, rose, "{low} {high}");
        }
    }

    #[test]
    fn a_stop_failed_only_if_the_stream_went_on_or_came_back() {
        assert_eq!(stop_verdict(50, 3, true, 0), "stream stopped");
        // Obeyed late: many frames between the write and the silence.
        assert_eq!(stop_verdict(50, 40, true, 0), "stream stopped");
        assert_eq!(stop_verdict(0, 2, true, 0), "stream stopped");
        assert_eq!(stop_verdict(50, 3, false, 75), "enable=0 not honoured");
        assert_eq!(stop_verdict(50, 3, true, 4), "enable=0 not honoured");
        assert_eq!(
            stop_verdict(0, 0, true, 0),
            "nothing was streaming, no verdict"
        );
    }
}
