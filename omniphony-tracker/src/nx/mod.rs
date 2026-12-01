//! `nx` source: the Waves Nx Head Tracker over Bluetooth LE (BlueZ on Linux).
//!
//! Ported from mgth/nx-tracker-osc (`nxosc`): scan, connect (waiting for a
//! sleeping tracker), start the `a015` notification stream, decode the Q1.14
//! quaternion, and hold the link through dozes, reconnecting only when it
//! really drops.

pub mod ble;
pub mod decode;
pub mod error;

use std::time::{Duration, Instant};

use anyhow::Result;
use futures::{StreamExt, pin_mut};
use tracing::{debug, info, warn};

use crate::output::{Output, STALE_AFTER, State};
use crate::shutdown::Shutdown;
use ble::{BatteryStatus, ConnectOptions, Tracker};
use error::NxError;

/// No-data window on a fresh connection before the "never started" hint.
/// Subscribe + start both succeed against a device that never streams (dozing,
/// or — the common case — flat batteries), so silence here says nothing about
/// *why*: see [`never_started_hint`].
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
/// Mid-stream silence after which the link is checked and the doze hint
/// logged. A stream that ran and stopped means the device was alive a moment
/// ago, so this really is a doze and moving it wakes it.
const FRAME_GAP_TIMEOUT: Duration = Duration::from_secs(3);
/// Pause between reconnection attempts while the tracker is asleep or absent.
const RETRY_DELAY: Duration = Duration::from_secs(2);
/// While idle but still connected, how often to repeat the "wake it" hint.
const IDLE_REMINDER: Duration = Duration::from_secs(120);
/// Frame-wait granularity: bounds how late shutdown and staleness are noticed.
const TICK: Duration = Duration::from_millis(250);
/// How often a silent link is asked whether it is still connected.
const LINK_CHECK_EVERY: Duration = Duration::from_secs(1);
/// Upper bound on the disconnect issued at shutdown.
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(2);

const NOT_FOUND_HINT: &str =
    "tracker not found — it is asleep or out of range; short-press its button to wake it";
const DOZE_HINT: &str =
    "stream stopped — tracker dozing; move it or short-press its button to wake it";

/// Run the source until shutdown. `Err` only for fatal errors (no adapter, no
/// Bluetooth service).
pub fn run(opts: &ConnectOptions, out: &mut Output, shutdown: &Shutdown) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let result = rt.block_on(stream_loop(opts, out, shutdown));
    rt.shutdown_timeout(Duration::from_secs(1));
    result
}

async fn wait_shutdown(shutdown: &Shutdown) {
    while !shutdown.requested() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Sleep `d`, or less if shutdown is requested.
async fn pause(d: Duration, shutdown: &Shutdown) {
    tokio::select! {
        _ = tokio::time::sleep(d) => {}
        _ = wait_shutdown(shutdown) => {}
    }
}

async fn stream_loop(opts: &ConnectOptions, out: &mut Output, shutdown: &Shutdown) -> Result<()> {
    // One adapter (one D-Bus session) reused for every reconnect: creating a new
    // Manager per attempt leaks a socket each time until the process hits EMFILE.
    let mut adapter = ble::first_adapter().await?;

    while !shutdown.requested() {
        out.set_state(State::Scanning, None);
        let found = tokio::select! {
            r = ble::scan_for_match(&adapter, opts) => r,
            _ = wait_shutdown(shutdown) => {
                // The dropped scan never reached its own stop: release the
                // discovery session so BlueZ does not keep it for this client.
                ble::stop_scan(&adapter).await;
                return Ok(());
            }
        };
        let target = match found {
            Ok(t) => t,
            Err(NxError::NotFound(_) | NxError::NotFoundAddress(_)) => {
                info!("{NOT_FOUND_HINT}");
                out.set_state(State::Scanning, Some(NOT_FOUND_HINT.into()));
                pause(RETRY_DELAY, shutdown).await;
                continue;
            }
            Err(e) => {
                warn!("scan failed: {e} — retrying");
                out.set_state(State::Scanning, Some(e.to_string()));
                replace_if_gone(&mut adapter).await?;
                pause(RETRY_DELAY, shutdown).await;
                continue;
            }
        };

        use btleplug::api::Peripheral as _;
        let name = match target.properties().await {
            Ok(p) => p.and_then(|p| p.local_name),
            Err(e) => {
                debug!("reading properties failed: {e}");
                None
            }
        };
        let address = ble::device_address(&target);
        out.update(|s| {
            s.state = State::Connecting;
            s.device = Some(name.clone().unwrap_or_else(|| address.clone()));
            s.battery = None;
            s.message = None;
        });

        if target.is_connected().await.unwrap_or(false) {
            info!(?name, %address, "tracker already connected — reusing link");
        } else {
            info!(?name, %address, "connecting to tracker (will wait if it is asleep)");
            let connected = tokio::select! {
                r = ble::wait_for_connection(&target) => r,
                _ = wait_shutdown(shutdown) => {
                    // Drop the pending connect so BlueZ does not complete it
                    // for nobody.
                    let _ = tokio::time::timeout(DISCONNECT_TIMEOUT, target.disconnect()).await;
                    return Ok(());
                }
            };
            if let Err(e) = connected {
                warn!("connection failed: {e} — scanning again");
                out.set_state(State::Connecting, Some(e.to_string()));
                // A device that vanished with its adapter is found again,
                // on the replacement, by the next scan.
                replace_if_gone(&mut adapter).await?;
                pause(RETRY_DELAY, shutdown).await;
                continue;
            }
        }

        let tracker = match ble::subscribe_on(target.clone(), name).await {
            Ok(t) => t,
            Err(e) => {
                warn!("subscribing to the tracker failed: {e} — retrying");
                out.set_state(State::Connecting, Some(e.to_string()));
                let _ = tokio::time::timeout(DISCONNECT_TIMEOUT, target.disconnect()).await;
                pause(RETRY_DELAY, shutdown).await;
                continue;
            }
        };
        info!(
            name = ?tracker.name,
            address = %tracker.address,
            "connected — streaming"
        );
        out.update(|s| {
            s.state = State::Waiting;
            s.battery = None;
            s.message = None;
        });

        match ble::frames(&tracker).await {
            Ok(stream) => {
                pin_mut!(stream);
                // The start command and the battery read both run beside the
                // open stream: the tracker may stream before acknowledging
                // the start, and a slow gauge must not hold back the poses.
                let mut start = Some(tokio::spawn(ble::send_start(&tracker, opts.rate_hz)));
                let peripheral = tracker.peripheral.clone();
                let mut battery =
                    Battery::Reading(tokio::spawn(
                        async move { ble::read_battery(&peripheral).await },
                    ));
                follow_stream(
                    &mut stream,
                    &tracker,
                    &mut start,
                    &mut battery,
                    out,
                    shutdown,
                )
                .await;
                if let Some(task) = start {
                    task.abort();
                }
                if let Battery::Reading(task) = battery {
                    task.abort();
                }
            }
            Err(e) => warn!("could not subscribe to notifications: {e} — reconnecting"),
        }
        // Stream ended, link dropped, or shutdown: release the link so the
        // next connect starts clean (and nothing is left held on exit).
        match tokio::time::timeout(DISCONNECT_TIMEOUT, ble::disconnect(&tracker)).await {
            Ok(Ok(())) => debug!("disconnected"),
            Ok(Err(e)) => debug!("disconnect failed: {e}"),
            Err(_) => debug!("disconnect timed out"),
        }
        if shutdown.requested() {
            break;
        }
        pause(RETRY_DELAY, shutdown).await;
    }
    Ok(())
}

/// If the adapter is gone (unplugged, hci0 replaced by hci1), take the first
/// one there is now. None at all is fatal; the engine restarts the helper with
/// a backoff (a new Manager per retry would leak a D-Bus socket each).
async fn replace_if_gone(adapter: &mut btleplug::platform::Adapter) -> Result<()> {
    if let Err(gone) = btleplug::api::Central::adapter_info(adapter).await {
        warn!("the Bluetooth adapter is gone ({gone}): looking for another");
        *adapter = ble::first_adapter().await?;
    }
    Ok(())
}

/// Forward frames until shutdown, the stream ends, or the link drops. When the
/// tracker dozes the link usually stays up while `a015` falls silent; holding
/// that connection (rather than reconnecting, which is the churn that wedges
/// this device) lets it resume on the same link when the user moves it or
/// short-presses its button.
async fn follow_stream<S>(
    stream: &mut S,
    tracker: &Tracker,
    start: &mut Option<tokio::task::JoinHandle<Result<(), NxError>>>,
    battery: &mut Battery,
    out: &mut Output,
    shutdown: &Shutdown,
) where
    S: futures::Stream<Item = ble::Frame> + Unpin,
{
    let connected_at = Instant::now();
    let mut last_frame: Option<Instant> = None;
    let mut idle_logged: Option<Instant> = None;
    let mut last_link_check = connected_at;

    while !shutdown.requested() {
        match tokio::time::timeout(TICK, stream.next()).await {
            Ok(Some(frame)) => match decode::decode(&frame.bytes) {
                Ok(o) => {
                    if idle_logged.take().is_some() {
                        info!("tracker woke — streaming resumed");
                    }
                    last_frame = Some(Instant::now());
                    receiving(out, battery.warning());
                    out.pose(o.xyzw());
                }
                Err(e) => debug!("undecodable frame: {e}"),
            },
            Ok(None) => {
                warn!("notification stream ended — reconnecting");
                return;
            }
            Err(_) => {}
        }
        if start.as_ref().is_some_and(|t| t.is_finished()) {
            let result = match start.take().expect("checked above").await {
                Ok(r) => r.map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            if let Err(e) = result {
                warn!("the start command failed: {e} — reconnecting");
                out.set_state(
                    State::Connecting,
                    Some(format!("start command failed: {e}")),
                );
                return;
            }
        }
        battery.collect(out).await;

        let now = Instant::now();
        let silent_for = now.duration_since(last_frame.unwrap_or(connected_at));
        if last_frame.is_some() && silent_for >= STALE_AFTER && out.status().state != State::Stale {
            out.set_state(State::Stale, Some(DOZE_HINT.into()));
        }
        let budget = if last_frame.is_some() {
            FRAME_GAP_TIMEOUT
        } else {
            FIRST_FRAME_TIMEOUT
        };
        if silent_for < budget || now.duration_since(last_link_check) < LINK_CHECK_EVERY {
            continue;
        }
        last_link_check = now;
        // No data in the window. A dropped link means reconnect; otherwise it
        // is just dozing — keep the connection and wait for it to wake.
        if !ble::is_connected(tracker).await {
            info!("link dropped while idle — reconnecting");
            return;
        }
        if idle_logged.is_none_or(|t| now.duration_since(t) >= IDLE_REMINDER) {
            // Two very different states with opposite remedies: a stream that
            // ran and stopped is a doze (move it), while one that never started
            // points at the batteries.
            if last_frame.is_some() {
                info!("{DOZE_HINT} (holding the connection)");
            } else {
                let hint = never_started_hint(battery.known());
                warn!(
                    battery = ?battery.known(),
                    "no orientation frame since connect — the tracker is connected but not \
                     streaming. {hint}"
                );
                out.update(|s| {
                    s.message = Some(format!("connected but not streaming. {hint}"));
                });
            }
            idle_logged = Some(now);
        }
    }
}

/// The battery reading of one connection: in flight beside the stream, then
/// known.
enum Battery {
    Reading(tokio::task::JoinHandle<BatteryStatus>),
    Known(BatteryStatus),
}

impl Battery {
    /// Once the read has finished: log it and publish the level (and a
    /// warning about it, if any). Costs a flag check until then.
    async fn collect(&mut self, out: &mut Output) {
        let Battery::Reading(task) = self else {
            return;
        };
        if !task.is_finished() {
            return;
        }
        let status = task.await.unwrap_or(BatteryStatus::Unreadable);
        *self = Battery::Known(status);
        ble::log_battery(status);
        let warning = self.warning();
        out.update(|s| {
            s.battery = match status {
                BatteryStatus::Ok(pct) => Some(pct),
                _ => None,
            };
            if let Some(warning) = warning {
                s.message = Some(warning.to_string());
            }
        });
    }

    /// The status message the battery calls for, once read.
    fn warning(&self) -> Option<&'static str> {
        battery_warning(self.known()?)
    }

    fn known(&self) -> Option<BatteryStatus> {
        match self {
            Battery::Known(status) => Some(*status),
            Battery::Reading(_) => None,
        }
    }
}

/// A pose arrived. Entering `receiving` drops a doze or connect message but
/// keeps the battery warning; staying in it changes nothing, so a warning
/// published mid-stream survives every following pose.
fn receiving(out: &mut Output, battery_warning: Option<&str>) {
    if out.status().state != State::Receiving {
        out.set_state(State::Receiving, battery_warning.map(Into::into));
    }
}

/// The status message a battery reading calls for, if any.
fn battery_warning(status: BatteryStatus) -> Option<&'static str> {
    match status {
        BatteryStatus::Invalid(_) | BatteryStatus::Unreadable => {
            Some("battery gauge not answering — flat batteries are the usual cause")
        }
        BatteryStatus::Ok(pct) if pct <= ble::LOW_BATTERY_PCT => {
            Some("battery low — replace the batteries soon")
        }
        _ => None,
    }
}

/// What to try when the tracker connects but never emits a frame, ordered by
/// what the battery reading says (`None`: not read yet).
///
/// Flat batteries are the documented first cause: the tracker accepts the
/// link and the start command and simply never streams, which reads exactly
/// like a doze. The tell is the battery — a dozing tracker still answers a
/// 0x2A19 read, a flat one does not.
fn never_started_hint(battery: Option<BatteryStatus>) -> &'static str {
    match battery {
        Some(BatteryStatus::Invalid(_) | BatteryStatus::Unreadable) => {
            "The battery gauge is not answering: replace the batteries first — that alone \
             explains a connected-but-silent tracker."
        }
        Some(BatteryStatus::Ok(pct)) if pct <= ble::LOW_BATTERY_PCT => {
            "Battery is low: replace the batteries before chasing anything else."
        }
        _ => {
            "Short-press the device button to wake it. If that does not start the stream, \
             replace the batteries — a flat tracker still connects and stays silent."
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_tracker_hint_follows_the_battery() {
        let hint = |b| never_started_hint(Some(b));
        assert!(hint(BatteryStatus::Unreadable).contains("replace the batteries"));
        assert!(hint(BatteryStatus::Invalid(255)).contains("not answering"));
        assert!(hint(BatteryStatus::Ok(10)).contains("low"));
        assert!(hint(BatteryStatus::Ok(90)).contains("Short-press"));
        assert!(never_started_hint(None).contains("Short-press"));
    }

    #[test]
    fn a_battery_warning_outlives_the_poses_that_follow_it() {
        let sink = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let settings = crate::output::OscSettings {
            target: sink.local_addr().unwrap().to_string(),
            address: "/test".into(),
            max_hz: 60.0,
            smoothing: 0.0,
            recenter_on_start: false,
        };
        let mut out = Output::osc(
            &settings,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Shutdown::new(),
        )
        .unwrap();
        let low = battery_warning(BatteryStatus::Ok(8));
        assert!(low.is_some());
        assert_eq!(battery_warning(BatteryStatus::Ok(90)), None);

        // Streaming, then the battery read lands with a warning.
        receiving(&mut out, None);
        out.update(|s| s.message = low.map(Into::into));
        for _ in 0..3 {
            receiving(&mut out, low);
            assert_eq!(out.status().message.as_deref(), low);
        }
        // A doze message is dropped on wake; the battery warning comes back.
        out.set_state(State::Stale, Some(DOZE_HINT.into()));
        receiving(&mut out, low);
        assert_eq!(out.status().state, State::Receiving);
        assert_eq!(out.status().message.as_deref(), low);
        // With a healthy battery, waking clears the doze message.
        out.set_state(State::Stale, Some(DOZE_HINT.into()));
        receiving(&mut out, None);
        assert_eq!(out.status().message, None);
    }
}
