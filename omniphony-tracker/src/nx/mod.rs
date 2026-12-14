//! `nx` source: the Waves Nx Head Tracker over Bluetooth LE (BlueZ on Linux,
//! WinRT on Windows, CoreBluetooth on macOS).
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

use crate::output::{Output, STALE_AFTER, State, resumes};
use crate::shutdown::Shutdown;
use ble::{BatteryStatus, ConnectOptions, Release, Releases};
use error::NxError;

/// No-data window on a fresh connection before the "never started" hint.
/// Subscribe + start both succeed against a device that never streams (dozing,
/// or — the common case — flat batteries), so silence here says nothing about
/// *why*: see [`never_started_hint`].
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the start command waits for the stream to take notifications
/// (under BlueZ, to list the characteristic). Never sent before: past it, the
/// session ends (registration and link released) and is set up again.
const TAKEN_WAIT: Duration = Duration::from_secs(5);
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
/// Upper bound on a disconnect while running.
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// What the exit gives the releases of the links made here, all at once:
/// under the process's hard shutdown grace (1 s, `main.rs`).
const EXIT_RELEASE: Duration = Duration::from_millis(800);
/// Pause before a refused release is asked again.
const RELEASE_RETRY: Duration = Duration::from_millis(100);

const NOT_FOUND_HINT: &str =
    "tracker not found — it is asleep or out of range; short-press its button to wake it";
const DOZE_HINT: &str =
    "stream stopped — tracker dozing; move it or short-press its button to wake it";
const SESSION_ENDED_HINT: &str = "connection to the tracker lost — reconnecting";

/// How long a connection may stay pending before discovery resumes, for
/// another tracker or on another adapter. No limit for a tracker asked for by
/// address while there is one adapter: it may just be asleep.
const PENDING_CONNECT_LIMIT: Duration = Duration::from_secs(20);

/// Run the source until shutdown. `Err` only for fatal errors (no adapter, no
/// Bluetooth service, Bluetooth not allowed on macOS).
pub fn run(opts: &ConnectOptions, out: &mut Output, shutdown: &Shutdown) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let result = rt.block_on(stream_loop(opts, out, shutdown));
    rt.shutdown_timeout(Duration::from_secs(1));
    result
}

pub(crate) async fn wait_shutdown(shutdown: &Shutdown) {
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
    // One D-Bus session (and its adapters) reused for every reconnect: creating
    // a new Manager per attempt leaks a socket each time until the process hits
    // EMFILE.
    // Not past a shutdown: the first time, macOS waits here for the user to
    // say whether the helper may use Bluetooth.
    let Some(adapters) = until_shutdown(shutdown, ble::Adapters::open()).await else {
        return Ok(());
    };
    let mut adapters = adapters?;
    let discovery = ble::Discovery::open().await?;
    // The devices whose link a request of this process may have brought up
    // and that were not seen released yet, each with the watch that follows
    // it (see `ble::DeviceLink`): it tells whether the link up now is the one
    // made here. A link found up otherwise is borrowed (another helper may
    // stream over it) and is never disconnected here.
    let mut opened: Vec<Opened> = Vec::new();
    // Discoveries whose stop failed, asked again until BlueZ takes them. (A
    // notification registration goes with its own connection.)
    let mut releases = Releases::default();
    let result = sessions(
        opts,
        out,
        shutdown,
        &mut adapters,
        &discovery,
        &mut opened,
        &mut releases,
    )
    .await;
    // Whichever way the loop ended: no link made here outlives the process,
    // not even one whose release failed. All of them at once, each asked
    // again while refused, within what the exit leaves. The discoveries and
    // registrations end with the process's bus connections.
    let budget = if shutdown.requested() {
        EXIT_RELEASE
    } else {
        DISCONNECT_TIMEOUT
    };
    release_leftovers(&mut opened, None, None, budget, true, None).await;
    result
}

async fn sessions(
    opts: &ConnectOptions,
    out: &mut Output,
    shutdown: &Shutdown,
    adapters: &mut ble::Adapters,
    discovery: &ble::Discovery,
    opened: &mut Vec<Opened>,
    releases: &mut Releases,
) -> Result<()> {
    // Devices tried since one last streamed, the oldest first: the next scan
    // prefers another match.
    let mut tried: Vec<btleplug::platform::PeripheralId> = Vec::new();

    while !shutdown.requested() {
        // No tracker is followed while one is looked for: the name and the
        // battery of the one before are not this search's.
        out.update(|s| {
            s.state = State::Scanning;
            s.device = None;
            s.battery = None;
            s.message = None;
        });
        let found = tokio::select! {
            r = ble::scan_for_match(
                adapters.current(),
                adapters.current_name(),
                discovery,
                releases,
                opts,
                &tried,
            ) => r,
            // The dropped scan never reached its own stop: BlueZ ends the
            // discovery with this client's bus connection, on exit. Not
            // stopped here, where BlueZ may take long enough to answer that
            // the exit's release of the links made here would never come.
            _ = wait_shutdown(shutdown) => return Ok(()),
        };
        let mut target = match found {
            Ok(t) => t,
            // Asking again changes nothing until the user allows it.
            Err(e @ NxError::NotAllowed) => return Err(e.into()),
            Err(e @ (NxError::AdapterOff(_) | NxError::AdapterUnavailable(_))) => {
                info!("{e}");
                out.set_state(State::Scanning, Some(e.to_string()));
                adapters.advance().await?;
                pause(RETRY_DELAY, shutdown).await;
                continue;
            }
            Err(NxError::NotFound(_) | NxError::NotFoundAddress(_)) => {
                info!("{NOT_FOUND_HINT}");
                out.set_state(State::Scanning, Some(NOT_FOUND_HINT.into()));
                // The tracker may sit on another adapter: scan that one next.
                adapters.advance().await?;
                pause(RETRY_DELAY, shutdown).await;
                continue;
            }
            Err(e) => {
                warn!("scan failed: {e} — retrying");
                out.set_state(State::Scanning, Some(e.to_string()));
                // A controller that is listed but cannot scan (radio-blocked)
                // is skipped like one that missed the tracker.
                if !adapters.replace_if_gone().await? {
                    adapters.advance().await?;
                }
                pause(RETRY_DELAY, shutdown).await;
                continue;
            }
        };

        use btleplug::api::Peripheral as _;
        let id = target.id();
        tried.retain(|t| *t != id);
        tried.push(id.clone());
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

        // The tracker about to be used again: a retry still queued for its
        // link is not sent behind the session that reuses that link.
        let reused =
            releases.adopt(|r| matches!(r, Release::Link { address: a, .. } if *a == address));
        if until_shutdown(shutdown, reused).await.is_none() {
            break;
        }
        // A link made here and left up by a release that failed is not this
        // tracker's: released before another one is brought up. So is a
        // discovery whose stop failed.
        release_leftovers(
            opened,
            Some(releases),
            Some(&id),
            DISCONNECT_TIMEOUT,
            false,
            Some(shutdown),
        )
        .await;
        if until_shutdown(shutdown, releases.flush()).await.is_none() {
            break;
        }
        // A watch whose BlueZ or device object is gone is over: nothing of
        // this process's is left there, and a replacement gets its own.
        opened.retain(|o| !o.link.state().gone);
        // From before the link is looked at: a link lost later, even for a
        // moment, is no longer the one found or made here.
        // A device whose link was made here is taken up again as it was
        // then: the backend may list a new object for it since (btleplug's
        // WinRT one does once its link dropped), which that link is not on.
        let watched = match opened.iter().find(|o| o.peripheral.id() == id) {
            Some(o) => {
                target = o.peripheral.clone();
                Ok(o.link.clone())
            }
            None => {
                match until_shutdown(shutdown, ble::DeviceLink::open(adapters.current(), &target))
                    .await
                {
                    Some(opened) => opened,
                    None => break,
                }
            }
        };
        let link = match watched {
            Ok(link) => link,
            Err(e) => {
                warn!("cannot follow the tracker's link: {e} — retrying");
                out.set_state(State::Connecting, Some(e.to_string()));
                if !adapters.replace_if_gone().await? {
                    adapters.advance().await?;
                }
                pause(RETRY_DELAY, shutdown).await;
                continue;
            }
        };
        let Some(read) = until_shutdown(shutdown, link.sync()).await else {
            break;
        };
        let up = read.ok().filter(|state| state.connected);
        let held = if let Some(state) = up {
            info!(?name, %address, "tracker already connected — reusing link");
            // Up for a connection asked for here and given up on: made here.
            ble::Held {
                generation: state.generation,
                ours: state.ours_up(),
            }
        } else {
            info!(?name, %address, "connecting to tracker (will wait if it is asleep)");
            let connected = {
                let waiting = ble::wait_for_connection(&target, &link);
                let handoff = adapters.handoff_due(PENDING_CONNECT_LIMIT, opts.address.is_none());
                tokio::pin!(waiting, handoff);
                let mut retries = tokio::time::interval(TICK);
                loop {
                    break tokio::select! {
                        r = &mut waiting => r,
                        // What an earlier session left registered, asked again while
                        // the tracker is waited for.
                        _ = retries.tick() => {
                            releases.poll();
                            continue;
                        }
                        due = &mut handoff => {
                            // Drop the pending connect: completed here later, it
                            // would hide the tracker from the next scan. Not another
                            // client's. One whose cancel fails is kept, to be
                            // released with the links made here.
                            keep_opened(opened, &target, &link);
                            release_now(opened, &id, shutdown).await;
                            Err(due)
                        }
                        _ = wait_shutdown(shutdown) => {
                            // A connection asked for here and still pending is
                            // cancelled with the other links made here, on exit.
                            keep_opened(opened, &target, &link);
                            return Ok(());
                        }
                    };
                }
            };
            match connected {
                Ok(held) => held,
                Err(e) => {
                    if let NxError::ConnectTimeout(_) = e {
                        info!("{e} — scanning again, also for another tracker");
                    } else {
                        warn!("connection failed: {e} — scanning again");
                    }
                    out.set_state(State::Connecting, Some(e.to_string()));
                    // A device that vanished with its adapter is found again,
                    // on the replacement, by the next scan. Otherwise the
                    // error is definitive for this controller (a stale
                    // pairing, permission refused), or the pending connect
                    // outlived its limit: either way the next scan is on the
                    // next adapter (if any), which may reach it, and prefers
                    // another tracker.
                    if !adapters.replace_if_gone().await? {
                        adapters.advance().await?;
                    }
                    pause(RETRY_DELAY, shutdown).await;
                    continue;
                }
            }
        };
        if held.ours {
            keep_opened(opened, &target, &link);
        }

        let subscribed =
            match ble::interruptible(shutdown, ble::prepare(target.clone(), name)).await {
                // A registration BlueZ made for a start that failed or was
                // interrupted goes with its connection: nothing to release.
                Ok(tracker) => ble::interruptible(shutdown, ble::subscribe(&tracker, &link))
                    .await
                    .map(|registration| (tracker, registration)),
                Err(e) => Err(e),
            };
        let (tracker, registration) = match subscribed {
            Ok(t) => t,
            // On exit, released with the other links made here.
            Err(NxError::Interrupted) => return Ok(()),
            Err(e) => {
                warn!("subscribing to the tracker failed: {e} — retrying");
                out.set_state(State::Connecting, Some(e.to_string()));
                // A shutdown meanwhile leaves it to the exit's release.
                if until_shutdown(shutdown, releases.flush()).await.is_none()
                    || release_now(opened, &id, shutdown).await.is_none()
                {
                    break;
                }
                // Another adapter may be allowed what this one is refused.
                if !adapters.replace_if_gone().await? {
                    adapters.advance().await?;
                }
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

        // Asked for before the start command, which is what makes the
        // tracker stream, and taken before it is sent: no pose is lost.
        let (stream, taken) = ble::frames(&tracker, &link);
        pin_mut!(stream);
        // The start command runs beside the open stream (the tracker may
        // stream before acknowledging it); the battery is read once it is
        // out, so that a slow gauge does not hold it back on the link.
        let mut start = None;
        let mut battery = Battery::new(tracker.peripheral.clone());
        // Interruptible as a whole: BlueZ can keep it waiting.
        let streamed = tokio::select! {
            streamed = async {
                // The link lost meanwhile: nothing to start, said at once below.
                let mut changes = link.changes();
                let lost = changes.wait_for(|s| !s.holds(held.generation));
                let taken = tokio::select! {
                    taken = tokio::time::timeout(TAKEN_WAIT, taken) => Some(taken),
                    _ = lost => None,
                };
                match taken {
                    None => {}
                    Some(Ok(Ok(()))) => start = Some(tokio::spawn(ble::send_start(&tracker, opts.rate_hz))),
                    // The stream ended (the watch with it): said at once below.
                    Some(Ok(Err(_))) => {}
                    // A start now would make the tracker stream into a watch
                    // that cannot take its notifications: set up again.
                    Some(Err(_)) => {
                        warn!("the orientation characteristic's notifications cannot be taken yet — setting up again");
                        out.set_state(
                            State::Connecting,
                            Some("the orientation characteristic is not listed yet".into()),
                        );
                        return false;
                    }
                }
                follow_stream(
                    &mut stream,
                    (&link, held.generation),
                    &mut start,
                    &mut battery,
                    releases,
                    out,
                    shutdown,
                )
                .await
            } => streamed,
            _ = wait_shutdown(shutdown) => false,
        };
        if let Some(task) = start {
            task.abort();
        }
        // The session is over, whichever way it ended: say so now, not after
        // the release and the pause below (seconds), during which a reader
        // would still take the last pose for a live one. A reason already
        // given (a refused start command) is kept.
        if !shutdown.requested() && out.status().state != State::Connecting {
            out.set_state(State::Connecting, Some(SESSION_ENDED_HINT.into()));
        }
        if shutdown.requested() {
            // A link made here is released with the others, at once, by the
            // exit. A borrowed one keeps its link; the registration goes with
            // its connection, now.
            break;
        }
        // Stream ended, link dropped: the registration is released whatever
        // became of the link (BlueZ would bring it back with the link), with
        // its connection, and a link made here and still up with it, so that
        // the next connect starts clean. A borrowed link is left up.
        drop(registration);
        if until_shutdown(shutdown, releases.flush()).await.is_none()
            || release_now(opened, &id, shutdown).await.is_none()
        {
            break;
        }
        if streamed {
            tried.clear();
        } else if !adapters.replace_if_gone().await? {
            // Connected, but useless here (start command refused, say).
            adapters.advance().await?;
        }
        pause(RETRY_DELAY, shutdown).await;
    }
    Ok(())
}

/// `f`, unless a shutdown is requested first (`None`).
async fn until_shutdown<F: std::future::Future>(shutdown: &Shutdown, f: F) -> Option<F::Output> {
    tokio::select! {
        r = f => Some(r),
        _ = wait_shutdown(shutdown) => None,
    }
}

/// A device whose link a request of this process may have brought up (or
/// may still bring up), not seen released yet.
struct Opened {
    peripheral: btleplug::platform::Peripheral,
    /// Has followed the link since before it was asked for.
    link: ble::DeviceLink,
}

/// Record `target` as a device whose link may be made here (once).
fn keep_opened(
    opened: &mut Vec<Opened>,
    target: &btleplug::platform::Peripheral,
    link: &ble::DeviceLink,
) {
    use btleplug::api::Peripheral as _;
    if !opened.iter().any(|o| o.peripheral.id() == target.id()) {
        opened.push(Opened {
            peripheral: target.clone(),
            link: link.clone(),
        });
    }
}

/// Release the link of `id` if it is one made here (see [`release_one`]),
/// once. `None` if a shutdown came first: the exit's release has it.
async fn release_now(
    opened: &mut Vec<Opened>,
    id: &btleplug::platform::PeripheralId,
    shutdown: &Shutdown,
) -> Option<()> {
    use btleplug::api::Peripheral as _;
    let Some(i) = opened.iter().position(|o| o.peripheral.id() == *id) else {
        return Some(());
    };
    let deadline = tokio::time::Instant::now() + DISCONNECT_TIMEOUT;
    if until_shutdown(shutdown, release_one(&opened[i], deadline, false)).await? {
        opened.swap_remove(i);
    }
    Some(())
}

/// A link made here whose release failed before another tracker is brought
/// up is asked again beside what runs meanwhile (that tracker's stream):
/// queued with the generation up now if it is still this process's, or as
/// a pending request if BlueZ is still making it. It stays in `opened` for
/// the exit. Not queued when a session ends: the next scan may take the
/// same tracker up again, and a cancel then would only churn its link.
fn retry_beside(releases: &mut Releases, o: &Opened) {
    let state = o.link.state();
    // A connection still pending is cancelled, or released once it is up.
    let generation = match (state.pending, state.ours_up()) {
        (true, _) => None,
        (false, true) => Some(state.generation),
        (false, false) => return,
    };
    let address = ble::device_address(&o.peripheral);
    let queued = releases.holds(|r| {
        matches!(r, Release::Link { generation: g, address: a, .. }
            if *g == generation && *a == address)
    });
    if !queued {
        releases.push(Release::Link {
            link: o.link.clone(),
            generation,
            address,
        });
    }
}

/// Release the links made here, but the one of `keep` (the tracker about to
/// be used again), all at once and each within `budget`: one that stalls
/// does not hold back the others. One lost since is forgotten: what is up
/// now is whoever reconnected's. With `again`, a refused release is asked
/// again while the budget lasts. One still up after that is kept, for the
/// next attempt or the exit. With `shutdown`, a shutdown requested meanwhile
/// ends the attempt and keeps them all, for the exit's release.
async fn release_leftovers(
    opened: &mut Vec<Opened>,
    mut retries: Option<&mut Releases>,
    keep: Option<&btleplug::platform::PeripheralId>,
    budget: Duration,
    again: bool,
    shutdown: Option<&Shutdown>,
) {
    use btleplug::api::Peripheral as _;
    let deadline = tokio::time::Instant::now() + budget;
    let kept = |o: &Opened| keep.is_some_and(|k| *k == o.peripheral.id());
    // Nothing is removed until every answer is in: dropped (a shutdown), the
    // attempt leaves the list as it was.
    let releases = futures::future::join_all(
        opened
            .iter()
            .map(|o| async move { !kept(o) && release_one(o, deadline, again).await }),
    );
    let gone = match shutdown {
        Some(shutdown) => match until_shutdown(shutdown, releases).await {
            Some(gone) => gone,
            None => return,
        },
        None => releases.await,
    };
    let mut gone = gone.into_iter();
    opened.retain(|o| {
        let gone = gone.next().unwrap_or(false);
        if !gone && !kept(o) {
            warn!(
                address = %ble::device_address(&o.peripheral),
                "a link made here could not be released"
            );
            if let Some(retries) = retries.as_deref_mut() {
                retry_beside(retries, o);
            }
        }
        !gone
    });
}

/// Disconnect one device's link if it is one made here, or cancel a
/// connection asked for here and still pending. Whether nothing of this
/// process's is left there (released, or lost to whoever has it now).
///
/// BlueZ's `Disconnect` is device-wide, so it is only sent once the link's
/// watch has caught up with every change BlueZ signalled before
/// ([`ble::DeviceLink::sync`]), and shows the link up now to be the one a
/// request of this process brought up, or that request pending. A state that
/// cannot be read is not shown to be: nothing is sent.
async fn release_one(o: &Opened, deadline: tokio::time::Instant, again: bool) -> bool {
    loop {
        // BlueZ or the device object gone: so is the link.
        if o.link.state().gone {
            return true;
        }
        match tokio::time::timeout_at(deadline, o.link.sync()).await {
            Ok(Ok(state)) if !state.pending && !state.ours_up() => return true,
            Ok(Ok(_)) => match tokio::time::timeout_at(deadline, o.link.disconnect()).await {
                Ok(Ok(())) => {
                    debug!("released a link made here");
                    return true;
                }
                Ok(Err(e)) => debug!("releasing a link made here failed: {e}"),
                Err(_) => return false,
            },
            Ok(Err(e)) => debug!("whose the link is cannot be told: {e}"),
            Err(_) => return false,
        }
        if !again || tokio::time::Instant::now() + RELEASE_RETRY >= deadline {
            return false;
        }
        tokio::time::sleep(RELEASE_RETRY).await;
    }
}

/// A look at whether a silent link is still up, made beside the stream so
/// that the poses keep flowing while BlueZ takes its time to answer.
struct Probe {
    /// The last pose when it was asked: one that came since says more.
    since: Option<Instant>,
    task: tokio::task::JoinHandle<Result<ble::LinkState, NxError>>,
}

impl Drop for Probe {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Forward frames until shutdown, the stream ends, or the link `generation`
/// of `link` drops. When the tracker dozes the link usually stays up while
/// `a015` falls silent; holding that connection (rather than reconnecting,
/// which is the churn that wedges this device) lets it resume on the same
/// link when the user moves it or short-presses its button. Returns whether
/// any pose came.
async fn follow_stream<S>(
    stream: &mut S,
    (link, generation): (&ble::DeviceLink, u64),
    start: &mut Option<tokio::task::JoinHandle<Result<(), NxError>>>,
    battery: &mut Battery,
    releases: &mut Releases,
    out: &mut Output,
    shutdown: &Shutdown,
) -> bool
where
    S: futures::Stream<Item = ble::Frame> + Unpin,
{
    let connected_at = Instant::now();
    let mut last_frame: Option<Instant> = None;
    let mut idle_logged: Option<Instant> = None;
    let mut last_link_check = connected_at;
    let mut probe: Option<Probe> = None;
    // Lost, even if another client has it up again since: the subscription
    // went with the link.
    let lost = || !link.state().holds(generation);

    while !shutdown.requested() {
        // Woken for a pose the OSC rate cap holds back, like the Sony loop:
        // the last one of a burst is sent when its interval is over.
        let wait = out
            .pending_due(Instant::now())
            .map_or(TICK, |due| due.max(Duration::from_millis(1)).min(TICK));
        match tokio::time::timeout(wait, stream.next()).await {
            // A frame still queued when the link is known lost is not sent:
            // the session is over.
            Ok(Some(_)) if lost() => {
                info!("link dropped — reconnecting");
                return last_frame.is_some();
            }
            Ok(Some(frame)) => match decode::decode(&frame.bytes) {
                Ok(o) => {
                    if idle_logged.take().is_some() {
                        info!("tracker woke — streaming resumed");
                    }
                    // A pose that resumes a stream silent for the stale
                    // delay is of another session: say so before it, even
                    // if it came before the silence was noticed below.
                    let now = Instant::now();
                    if resumes(last_frame, now) && out.status().state != State::Stale {
                        out.set_state(State::Stale, Some(doze_message(battery.warning())));
                    }
                    last_frame = Some(now);
                    battery.begin();
                    receiving(out, battery.warning());
                    out.pose_at(o.xyzw(), now);
                }
                Err(e) => debug!("undecodable frame: {e}"),
            },
            Ok(None) => {
                warn!("notification stream ended — reconnecting");
                return last_frame.is_some();
            }
            Err(_) => {}
        }
        // Before the tick: a pose the rate cap still holds is not sent once
        // the link is known lost (the caller's end of session drops it).
        if lost() {
            info!("link dropped — reconnecting");
            return last_frame.is_some();
        }
        // A stream silent for the stale delay is over before the tick: the
        // pose the rate cap still holds is not sent after it (the Sony loop
        // does the same).
        if last_frame.is_some_and(|at| at.elapsed() >= STALE_AFTER)
            && out.status().state != State::Stale
        {
            out.set_state(State::Stale, Some(doze_message(battery.warning())));
        }
        out.tick(Instant::now());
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
                return last_frame.is_some();
            }
            battery.begin();
        }
        // While the session says why its tracker is not streaming (it never
        // did, or it dozed), each reading keeps that diagnosis, brought up
        // to date with it.
        let silence = if last_frame.is_none() {
            idle_logged.map(|_| Silence::NeverStarted)
        } else {
            (out.status().state == State::Stale).then_some(Silence::Dozing)
        };
        battery.collect(out, silence).await;
        // What an earlier session left registered, asked again beside the
        // stream.
        releases.poll();
        // A look at the link that answered. Poses since say more than it
        // does; one that could not be read says nothing: the link is held.
        if probe.as_ref().is_some_and(|p| p.task.is_finished()) {
            let mut done = probe.take().expect("checked above");
            let answer = (&mut done.task).await;
            match answer {
                _ if done.since != last_frame => {}
                Ok(Ok(state)) if !state.holds(generation) => {
                    info!("link dropped while idle — reconnecting");
                    return last_frame.is_some();
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => debug!("the link's state is unreadable — holding it: {e}"),
                Err(e) => debug!("the link check ended: {e}"),
            }
        }

        let now = Instant::now();
        let silent_for = now.duration_since(last_frame.unwrap_or(connected_at));
        let budget = if last_frame.is_some() {
            FRAME_GAP_TIMEOUT
        } else {
            FIRST_FRAME_TIMEOUT
        };
        if silent_for < budget || now.duration_since(last_link_check) < LINK_CHECK_EVERY {
            continue;
        }
        last_link_check = now;
        // No data in the window. A dropped link means reconnect (the watch
        // says so as it happens; this asks BlueZ in case a change was
        // missed); otherwise it is just dozing — keep the connection and wait
        // for it to wake.
        if probe.is_none() {
            let link = link.clone();
            probe = Some(Probe {
                since: last_frame,
                task: tokio::spawn(async move { link.sync().await }),
            });
        }
        // Not streaming: the gauge may say why, start command answered or not.
        battery.begin();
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
    last_frame.is_some()
}

/// The battery gauge of one connection, read beside the stream (never
/// before it: a slow gauge must not hold back the poses) at connect and then
/// every [`BATTERY_REFRESH`], since a connection can last a whole listening
/// session while the batteries run down. An unfinished read is aborted when
/// the connection ends.
struct Battery {
    peripheral: btleplug::platform::Peripheral,
    /// Read since the start command went out (or poses came).
    begun: bool,
    task: Option<tokio::task::JoinHandle<BatteryStatus>>,
    known: Option<BatteryStatus>,
    last_read: Instant,
}

impl Battery {
    /// Not read before [`Battery::begin`].
    fn new(peripheral: btleplug::platform::Peripheral) -> Self {
        Self {
            peripheral,
            begun: false,
            task: None,
            known: None,
            last_read: Instant::now(),
        }
    }

    /// The first read, once the start command is out: queued after it on
    /// the link, it cannot hold it back. Costs a flag check after.
    fn begin(&mut self) {
        if !self.begun {
            self.begun = true;
            self.spawn_read();
        }
    }

    fn spawn_read(&mut self) {
        let peripheral = self.peripheral.clone();
        self.task = Some(tokio::spawn(
            async move { ble::read_battery(&peripheral).await },
        ));
    }

    /// Publish a finished read, or start the next one when it is due. Costs
    /// a flag check (or a clock read) otherwise. `silence`: see
    /// [`publish_battery`].
    async fn collect(&mut self, out: &mut Output, silence: Option<Silence>) {
        match &self.task {
            Some(task) if task.is_finished() => {
                let task = self.task.take().expect("matched Some");
                let status = task.await.unwrap_or(BatteryStatus::Unreadable);
                self.last_read = Instant::now();
                publish_battery(&mut self.known, status, out, silence);
            }
            Some(_) => {}
            None if self.begun && self.last_read.elapsed() >= BATTERY_REFRESH => self.spawn_read(),
            None => {}
        }
    }

    /// The status message the battery calls for, once read.
    fn warning(&self) -> Option<&'static str> {
        battery_warning(self.known?)
    }

    fn known(&self) -> Option<BatteryStatus> {
        self.known
    }
}

impl Drop for Battery {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// How often a connected tracker's battery is read again.
const BATTERY_REFRESH: Duration = Duration::from_secs(60);

/// Take a battery reading into `known` and the status: the level, and the
/// warning it calls for. A warning that no longer applies is cleared (only
/// when it is still the message shown). A refresh that fails after a good
/// reading keeps that reading: one failed GATT read on a live link is not a
/// flat battery.
///
/// `silence`: what the session has said about a tracker that is not
/// streaming. The message stays that diagnosis, brought up to date with the
/// reading known now, whatever the reading (unchanged, invalid or unreadable
/// included): a tracker that never streamed gets the hint the battery calls
/// for, a dozing one keeps the wake instruction, with the battery's warning.
fn publish_battery(
    known: &mut Option<BatteryStatus>,
    status: BatteryStatus,
    out: &mut Output,
    silence: Option<Silence>,
) {
    if matches!(*known, Some(BatteryStatus::Ok(_))) && status == BatteryStatus::Unreadable {
        debug!("battery refresh failed — keeping the last reading");
        return;
    }
    let before = known.and_then(battery_warning);
    let changed = *known != Some(status);
    if changed {
        ble::log_battery(status);
    }
    *known = Some(status);
    let warning = battery_warning(status);
    let hint = (silence == Some(Silence::NeverStarted)).then(|| never_started_hint(Some(status)));
    if let Some(hint) = hint.filter(|_| changed) {
        warn!(battery = %status, "still no orientation frame since connect. {hint}");
    }
    out.update(|s| {
        s.battery = match status {
            BatteryStatus::Ok(pct) => Some(pct),
            _ => None,
        };
        if let Some(hint) = hint {
            s.message = Some(format!("connected but not streaming. {hint}"));
            return;
        }
        if silence == Some(Silence::Dozing) {
            s.message = Some(doze_message(warning));
            return;
        }
        match warning {
            Some(warning) => s.message = Some(warning.to_string()),
            None if before.is_some() && s.message.as_deref() == before => s.message = None,
            None => {}
        }
    });
}

/// Why a connected tracker is not streaming, as the session has said it:
/// a battery reading brings that message up to date and never replaces it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Silence {
    /// No pose since connect, and the session has said so.
    NeverStarted,
    /// The stream ran and went stale.
    Dozing,
}

/// The status message of a stream gone stale: the wake instruction, with
/// the battery's warning when it has one.
fn doze_message(battery_warning: Option<&str>) -> String {
    match battery_warning {
        Some(warning) => format!("{DOZE_HINT}; {warning}"),
        None => DOZE_HINT.into(),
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

    fn test_output() -> (Output, std::net::UdpSocket) {
        let sink = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let settings = crate::output::OscSettings {
            target: sink.local_addr().unwrap().to_string(),
            address: "/test".into(),
            max_hz: 60.0,
            smoothing: 0.0,
            recenter_on_start: false,
        };
        let out = Output::osc(
            &settings,
            std::sync::Arc::new(crate::output::Recenter::default()),
        )
        .unwrap();
        (out, sink)
    }

    #[test]
    fn a_silent_trackers_diagnosis_outlives_every_reading() {
        let (mut out, _sink) = test_output();
        let mut known = None;
        let low = format!(
            "connected but not streaming. {}",
            never_started_hint(Some(BatteryStatus::Ok(8)))
        );
        for status in [
            BatteryStatus::Ok(8),
            BatteryStatus::Ok(8),
            BatteryStatus::Unreadable,
        ] {
            publish_battery(&mut known, status, &mut out, Some(Silence::NeverStarted));
            assert_eq!(out.status().message.as_deref(), Some(&*low));
        }
        let mut known = None;
        for status in [BatteryStatus::Unreadable, BatteryStatus::Unreadable] {
            publish_battery(&mut known, status, &mut out, Some(Silence::NeverStarted));
            let hint = never_started_hint(Some(status));
            let said = format!("connected but not streaming. {hint}");
            assert_eq!(out.status().message.as_deref(), Some(&*said));
        }
        publish_battery(
            &mut known,
            BatteryStatus::Ok(80),
            &mut out,
            Some(Silence::NeverStarted),
        );
        let good = format!(
            "connected but not streaming. {}",
            never_started_hint(Some(BatteryStatus::Ok(80)))
        );
        assert_eq!(out.status().message.as_deref(), Some(&*good));
    }

    #[test]
    fn a_battery_refresh_updates_the_level_and_its_warning() {
        let (mut out, _sink) = test_output();
        let mut known = None;
        receiving(&mut out, None);

        publish_battery(&mut known, BatteryStatus::Ok(21), &mut out, None);
        assert_eq!(out.status().battery, Some(21));
        assert_eq!(out.status().message, None);

        // The gauge drops below the threshold while the link stays up.
        publish_battery(&mut known, BatteryStatus::Ok(20), &mut out, None);
        let low = battery_warning(BatteryStatus::Ok(20));
        assert_eq!(out.status().battery, Some(20));
        assert_eq!(out.status().message.as_deref(), low);

        // One failed refresh keeps the last good reading and its warning.
        publish_battery(&mut known, BatteryStatus::Unreadable, &mut out, None);
        assert_eq!(known, Some(BatteryStatus::Ok(20)));
        assert_eq!(out.status().battery, Some(20));
        assert_eq!(out.status().message.as_deref(), low);

        // Fresh batteries clear the warning it published, not another message.
        publish_battery(&mut known, BatteryStatus::Ok(90), &mut out, None);
        assert_eq!(out.status().battery, Some(90));
        assert_eq!(out.status().message, None);
        out.update(|s| s.message = Some("something else".into()));
        publish_battery(&mut known, BatteryStatus::Ok(89), &mut out, None);
        assert_eq!(out.status().message.as_deref(), Some("something else"));
    }

    #[test]
    fn a_dozing_trackers_wake_hint_outlives_every_reading() {
        let (mut out, _sink) = test_output();
        let mut known = None;
        let dozing = Some(Silence::Dozing);
        receiving(&mut out, None);
        out.set_state(State::Stale, Some(doze_message(None)));
        // A first reading that lands late, then refreshes: unchanged,
        // invalid, a failed read after a good one, and fresh batteries.
        for status in [
            BatteryStatus::Ok(12),
            BatteryStatus::Ok(12),
            BatteryStatus::Invalid(255),
            BatteryStatus::Ok(12),
            BatteryStatus::Unreadable,
            BatteryStatus::Ok(90),
        ] {
            publish_battery(&mut known, status, &mut out, dozing);
            let warning = known.and_then(battery_warning);
            assert_eq!(
                out.status().message,
                Some(doze_message(warning)),
                "{status}"
            );
            assert!(
                out.status()
                    .message
                    .as_deref()
                    .unwrap()
                    .starts_with(DOZE_HINT)
            );
        }
        // Low again, then poses resume: the ordinary warning is back alone.
        publish_battery(&mut known, BatteryStatus::Ok(12), &mut out, dozing);
        assert_eq!(
            out.status().message,
            Some(doze_message(battery_warning(BatteryStatus::Ok(12))))
        );
        receiving(&mut out, known.and_then(battery_warning));
        assert_eq!(
            out.status().message.as_deref(),
            battery_warning(BatteryStatus::Ok(12))
        );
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
            std::sync::Arc::new(crate::output::Recenter::default()),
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
