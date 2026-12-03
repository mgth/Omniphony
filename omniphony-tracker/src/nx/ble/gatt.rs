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
use btleplug::platform::Peripheral;
use futures::{FutureExt, Stream, StreamExt};
use uuid::Uuid;

use super::device::{
    ConnectOptions, connect_raw, connect_subscribed, find_char, interruptible, write_type_for,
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
    let result = interruptible(stop, dump_on(&connection.peripheral)).await;
    connection.close().await;
    result
}

async fn dump_on(p: &Peripheral) -> Result<(), NxError> {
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
    Ok(())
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
    let result = interruptible(stop, probe_on(&connection.peripheral, action, secs)).await;
    connection.close().await;
    result
}

async fn probe_on(p: &Peripheral, action: ProbeAction, secs: u64) -> Result<(), NxError> {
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
        return probe_stop(p, &write_char, s, secs).await;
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
        let write = p.write(&write_char, cmd, write_type);
        tokio::pin!(write);
        let mut written = false;
        let sleep = tokio::time::sleep(Duration::from_secs(secs));
        tokio::pin!(sleep);
        let start = Instant::now();
        let mut count: u64 = 0;
        let mut last_len = 0usize;
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                r = &mut write, if !written => {
                    r?;
                    written = true;
                }
                frame = s.next() => match frame {
                    Some(f) => {
                        count += 1;
                        last_len = f.bytes.len();
                    }
                    None => break,
                },
            }
        }
        let hz = count as f64 / start.elapsed().as_secs_f64().max(1e-9);
        if !written {
            print(format!(
                "{label}: the write was still unacknowledged after {secs}s"
            ))
            .await?;
            write.await?;
        }
        print(format!(
            "{label:>12} -> {hz:>6.1} Hz  ({count} frames, {last_len} B)"
        ))
        .await?;
    }
    Ok(())
}

/// How long after a stop's acknowledgement a notification may still be one
/// sent before it.
const STOP_SETTLE: Duration = Duration::from_millis(200);

/// Count the frames of `s` until `until` completes, and say what it gave.
async fn count_until<T>(
    mut s: Pin<&mut impl Stream<Item = Frame>>,
    until: impl Future<Output = T>,
) -> (u64, T) {
    tokio::pin!(until);
    let mut count = 0;
    let mut ended = false;
    loop {
        tokio::select! {
            out = &mut until => return (count, out),
            frame = s.next(), if !ended => match frame {
                Some(_) => count += 1,
                None => ended = true,
            },
        }
    }
}

/// Whether a stop command ends the stream: the frames of a window before it
/// and of one after its acknowledgement, those in between apart (the tracker
/// streams until the command takes effect).
async fn probe_stop(
    p: &Peripheral,
    write_char: &Characteristic,
    mut s: Pin<&mut impl Stream<Item = Frame>>,
    secs: u64,
) -> Result<(), NxError> {
    let window = Duration::from_secs(secs);
    while let Some(Some(_)) = s.next().now_or_never() {}
    let (before, ()) = count_until(s.as_mut(), tokio::time::sleep(window)).await;
    let stop = async {
        p.write(
            write_char,
            &[0x32, 0, 0, 0, 0x00],
            write_type_for(write_char),
        )
        .await?;
        tokio::time::sleep(STOP_SETTLE).await;
        Ok::<_, NxError>(())
    };
    let (during, written) = count_until(s.as_mut(), stop).await;
    written?;
    let (after, ()) = count_until(s.as_mut(), tokio::time::sleep(window)).await;
    let verdict = if !p.is_connected().await? {
        "the link was lost, no verdict"
    } else if after > 0 {
        "enable=0 not honoured"
    } else if before + during == 0 {
        "nothing was streaming, no verdict"
    } else {
        "stream stopped"
    };
    print(format!(
        "stop (enable=0): {before} notifications in the {secs}s before, {during} until it took \
         effect, {after} in the {secs}s after — {verdict}"
    ))
    .await
}

/// Count `a015` frames over `secs` on an already-subscribed connection.
async fn count_frames(p: &Peripheral, notify_uuid: Uuid, secs: u64) -> Result<u64, NxError> {
    let s = stream::frames_on(p, notify_uuid).await?;
    futures::pin_mut!(s);
    let sleep = tokio::time::sleep(Duration::from_secs(secs.max(1)));
    tokio::pin!(sleep);
    let mut n: u64 = 0;
    loop {
        tokio::select! {
            _ = &mut sleep => break,
            f = s.next() => match f { Some(_) => n += 1, None => break },
        }
    }
    Ok(n)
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
    let result = interruptible(stop, kick_on(&connection.peripheral, secs, rearm)).await;
    connection.close().await;
    result
}

async fn kick_on(p: &Peripheral, secs: u64, rearm: bool) -> Result<(), NxError> {
    let write_char = find_char(p, uuids::CHAR_WRITE)
        .ok_or(NxError::MissingCharacteristic("a011 (write/start)"))?;
    let notify_char =
        find_char(p, uuids::CHAR_NOTIFY).ok_or(NxError::MissingCharacteristic("a015 (notify)"))?;
    let secs = secs.max(1);

    let before = count_frames(p, notify_char.uuid, secs).await?;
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
    let after = count_frames(p, notify_char.uuid, secs).await?;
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
    let rose = after >= before + before / 3 + 5;
    if rose && rearm {
        print(format!(
            "=> rate rose after re-arm: {r_before:.1} -> {r_after:.1} Hz — but N=1: run \
             `kick --no-rearm` on a degraded stream to rule out spontaneous self-recovery \
             before crediting the re-arm."
        ))
        .await?;
    } else if rose {
        print(format!(
            "=> control: rate rose to {r_after:.1} Hz WITHOUT any re-arm — self-recovery; \
             the re-arm is not what fixes it."
        ))
        .await?;
    } else if after == 0 && !rearm {
        print(
            "=> control: no frames in the second window; this run neither requested a stream \
             nor re-armed one (`probe --rate 50` requests one).",
        )
        .await?;
    } else if after == 0 {
        print("=> full stall (0 Hz) — no GATT path revived it; short-press the device button.")
            .await?;
    } else {
        print(format!("=> no change ({r_after:.1} Hz).")).await?;
    }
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
