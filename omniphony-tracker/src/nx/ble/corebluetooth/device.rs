//! CoreBluetooth: the radio, discovery, the connection to a possibly-asleep
//! tracker and its subscription.

use std::time::{Duration, Instant};

use btleplug::api::{
    Central, CentralState, Manager as _, Peripheral as _, RetrievePeripheralsOptions, ScanFilter,
};
use btleplug::platform::{Adapter, Manager, Peripheral, PeripheralId};
use objc2_core_bluetooth::{CBManager, CBManagerAuthorization};
use tracing::{debug, info, warn};

use super::link::DeviceLink;
use crate::nx::ble::release::Releases;
use crate::nx::ble::select::{LIVE_FIRST, choose, held_matches, name_matches};
use crate::nx::ble::tracker::{ConnectOptions, Held, Tracker};
use crate::nx::ble::{device_address, uuids};
use crate::nx::error::NxError;

/// The radio. A Mac has one, and btleplug builds a new CoreBluetooth central
/// (with a thread of its own) on every listing: the one made at start is
/// kept, and follows the radio as it is switched off and on.
pub struct Adapters {
    _manager: Manager,
    current: Adapter,
    /// What the adapter calls itself, for the messages.
    name: String,
}

impl Adapters {
    /// Fails with [`NxError::NotAllowed`] if this process may not use
    /// Bluetooth: the user said no (or a policy does), and asking again
    /// changes nothing until it is allowed. While the system asks the user
    /// (the first time), this waits for the answer; a refusal there is found
    /// by the first scan, which fails the same way ([`scan_for_match`]).
    pub async fn open() -> Result<Self, NxError> {
        let not_allowed = |e| match e {
            btleplug::Error::PermissionDenied => NxError::NotAllowed,
            e => NxError::Bt(e),
        };
        let manager = Manager::new().await.map_err(not_allowed)?;
        let current = manager
            .adapters()
            .await
            .map_err(not_allowed)?
            .into_iter()
            .next()
            .ok_or(NxError::NoAdapter)?;
        let name = current
            .adapter_info()
            .await
            .unwrap_or_else(|_| "CoreBluetooth".into());
        Ok(Self {
            _manager: manager,
            current,
            name,
        })
    }

    pub fn current(&self) -> &Adapter {
        &self.current
    }

    pub fn current_name(&self) -> &str {
        &self.name
    }

    /// Resolve once the wait for the tracker should be given up for a new
    /// scan: at `limit` when it is looked for by name (another one may have
    /// turned up), never otherwise (there is no other adapter to try, and
    /// the request stays pending until the tracker wakes).
    pub async fn handoff_due(&mut self, limit: Duration, by_name: bool) -> NxError {
        if !by_name {
            return std::future::pending().await;
        }
        tokio::time::sleep(limit).await;
        NxError::ConnectTimeout(limit.as_secs())
    }

    /// There is no other adapter to move to.
    pub async fn advance(&mut self) -> Result<(), NxError> {
        Ok(())
    }

    /// The radio is never replaced: the central made at start follows it.
    pub async fn replace_if_gone(&mut self) -> Result<bool, NxError> {
        Ok(false)
    }
}

/// Discovery under CoreBluetooth is this process's own ([`scan_for_match`]
/// starts and stops it): nothing of it outlives the process, and a stop
/// never has to be asked again.
#[derive(Clone)]
pub struct Discovery;

impl Discovery {
    pub async fn open() -> Result<Self, NxError> {
        Ok(Self)
    }

    pub async fn stop(&self, _adapter: &str) -> Result<(), NxError> {
        Ok(())
    }
}

/// This process's subscription to the tracker's notifications. It ends with
/// its connection ([`DeviceLink::disconnect`], at every session's end): no
/// `unsubscribe` is written, which another application's subscription to
/// the same tracker would not survive if the system passed it on.
pub struct Registration;

impl Drop for Registration {
    fn drop(&mut self) {
        debug!("subscription left to the release of the connection");
    }
}

/// Subscribe to the tracker's `a015` notifications.
pub async fn subscribe(tracker: &Tracker, _link: &DeviceLink) -> Result<Registration, NxError> {
    tracker
        .peripheral
        .subscribe(&tracker.notify_char)
        .await
        .map_err(NxError::from)?;
    Ok(Registration)
}

/// How long a connected device has to have its services, characteristics
/// and descriptors read. A link lost meanwhile ends the wait at once, and
/// the caller's shutdown too.
const SERVICES_TIMEOUT: Duration = Duration::from_secs(30);

/// Read the device's services. btleplug returns once the system has listed
/// them all, or fails at once if the link drops meanwhile.
pub async fn discover(target: &Peripheral) -> Result<(), NxError> {
    match tokio::time::timeout(SERVICES_TIMEOUT, target.discover_services()).await {
        Ok(listed) => Ok(listed?),
        Err(_) => Err(NxError::ServicesTimeout(SERVICES_TIMEOUT.as_secs())),
    }
}

/// Bring up the link to a possibly-asleep tracker.
///
/// CoreBluetooth keeps the request pending until the tracker answers, with
/// no time limit: a sleeping tracker is simply waited on, and the user is
/// reminded now and then. Once the system ends the attempt without a link
/// (a refusal, a failed pairing, a handle no longer the system's), it is
/// over: what it left is released and the reason returned, so that the
/// caller reports it and looks for the tracker again (a new discovery gives
/// a new handle), instead of waiting on a request that is no longer there.
///
/// Waits for as long as it takes; the caller bounds it when looking by name
/// ([`Adapters::handoff_due`]). Abandoned, the pending request is the
/// caller's to cancel ([`DeviceLink::disconnect`]): it is held from before
/// it is made.
pub async fn wait_for_connection(target: &Peripheral, link: &DeviceLink) -> Result<Held, NxError> {
    const HINT_EVERY: Duration = Duration::from_secs(120);
    let mut hints = tokio::time::interval_at(tokio::time::Instant::now() + HINT_EVERY, HINT_EVERY);
    let connecting = link.connect();
    tokio::pin!(connecting);
    let made = loop {
        tokio::select! {
            made = &mut connecting => break made,
            _ = hints.tick() => {
                info!(address = %device_address(target), "waiting for the tracker — short-press its button to wake it");
            }
        }
    };
    let failed = match made {
        Ok(state) if state.connected => {
            return Ok(Held {
                generation: state.generation,
                ours: true,
            });
        }
        // Up and lost before it was looked at: the handle is over with it.
        Ok(_) => btleplug::Error::NotConnected,
        Err(e) => e,
    };
    warn!(address = %device_address(target), reason = %failed, "the system ended the connection attempt");
    // What the attempt left (a link that fell as it came up, a request the
    // system still keeps), released here: the caller only knows of a link
    // it was handed.
    if let Err(e) = link.disconnect().await {
        debug!(%e, "releasing what the attempt left failed");
    }
    Err(failed.into())
}

/// Scan until the tracker matching `opts` is seen (or the scan window
/// elapses), then stop scanning and return its handle (not connected).
///
/// A radio that is off is not scanned ([`NxError::AdapterOff`]), nor one
/// that cannot be used ([`NxError::AdapterUnavailable`]); one this process
/// may not use ends the search ([`NxError::NotAllowed`]). Each window
/// starts without the devices the previous ones heard ([`forget_heard`]):
/// what is listed was heard in this window. CoreBluetooth lists only what
/// this process's discovery heard, and a tracker another application holds
/// connected has stopped advertising: the trackers the system holds
/// connected with the Nx service, and the one asked for by address if the
/// system knows it, are asked for beside the discovery ([`held_by_system`]),
/// within the window.
///
/// When looking by name, a match heard in this window, or held by the
/// system, is returned at once, unless it is in `tried`. Live ones get
/// [`LIVE_FIRST`] to show up; then one only cached is taken, or a tried one
/// that is live, and at the window's end any. A device asked for by address
/// is returned as is.
pub async fn scan_for_match(
    adapter: &Adapter,
    name: &str,
    _discovery: &super::Discovery,
    releases: &mut Releases,
    opts: &ConnectOptions,
    tried: &[PeripheralId],
) -> Result<Peripheral, NxError> {
    let started = Instant::now();
    let window = Duration::from_secs(opts.scan_secs.max(1));
    let deadline = started + window;
    // Every exchange with the system goes through btleplug's one
    // CoreBluetooth thread, where a slow answer holds back all the others:
    // the whole window is bounded, the look that decides included.
    let bound = tokio::time::Instant::from_std(deadline + LAST_LOOK);
    let searched = tokio::time::timeout_at(
        bound,
        search(adapter, name, releases, opts, tried, started, deadline),
    )
    .await;
    // This process's own discovery: a stop that fails leaves nothing behind
    // elsewhere, and the next window starts it again. (Asked even if the
    // discovery never started: a stop then changes nothing.)
    if let Err(e) = adapter.stop_scan().await {
        debug!(%e, "stopping discovery failed");
    }
    searched.unwrap_or_else(|_| {
        info!(
            "the system did not answer within the scan window: Bluetooth may be stuck on this Mac"
        );
        Err(not_found(opts))
    })
}

/// Why a radio in `state` is not scanned, if it is not: switched off, or
/// it cannot be used. In the second case (btleplug's `Unknown`: not
/// allowed, no radio, being reset) `authorization` is read, and a refusal
/// ends the search.
fn unusable(
    state: CentralState,
    name: &str,
    authorization: impl FnOnce() -> CBManagerAuthorization,
) -> Option<NxError> {
    match state {
        CentralState::PoweredOff => Some(NxError::AdapterOff(name.to_string())),
        CentralState::Unknown if refused(authorization()) => Some(NxError::NotAllowed),
        CentralState::Unknown => Some(NxError::AdapterUnavailable(name.to_string())),
        CentralState::PoweredOn => None,
    }
}

/// Whether `authorization` says this process may not use Bluetooth: the user
/// said no (at the system's prompt, or in System Settings since), or a
/// policy does. Not yet answered is not a refusal.
fn refused(authorization: CBManagerAuthorization) -> bool {
    authorization == CBManagerAuthorization::Denied
        || authorization == CBManagerAuthorization::Restricted
}

/// Whether this process may use Bluetooth, as the system says now. btleplug
/// asks only when it starts, which may be before the user answered the
/// system's first prompt.
fn authorization() -> CBManagerAuthorization {
    // SAFETY: a class method that takes nothing and returns a plain integer
    // value; CoreBluetooth lets it be called from any thread, before or
    // after a manager is made (btleplug calls it the same way at start).
    unsafe { CBManager::authorization_class() }
}

/// How long after the window's end its last look may take.
const LAST_LOOK: Duration = Duration::from_millis(250);

/// The error of a window that found no match.
fn not_found(opts: &ConnectOptions) -> NxError {
    match &opts.address {
        Some(a) => NxError::NotFoundAddress(a.to_string()),
        None => NxError::NotFound(opts.name_contains.clone()),
    }
}

/// The window of [`scan_for_match`], from `started` to `deadline`.
async fn search(
    adapter: &Adapter,
    name: &str,
    releases: &mut Releases,
    opts: &ConnectOptions,
    tried: &[PeripheralId],
    started: Instant,
    deadline: Instant,
) -> Result<Peripheral, NxError> {
    if let Ok(state) = adapter.adapter_state().await
        && let Some(e) = unusable(state, name, authorization)
    {
        return Err(e);
    }
    let tried = if opts.address.is_some() { &[] } else { tried };
    let fresh = forget_heard(adapter).await;
    adapter.start_scan(ScanFilter::default()).await?;
    let window = deadline.saturating_duration_since(started);
    // Beside the discovery, not before it: a tracker that advertises is
    // found meanwhile. Done a little before the window ends, so that its
    // answer is in for the look that decides.
    let margin = (window / 4).min(RETRIEVAL_MARGIN);
    let retrieval = held_by_system(adapter, opts, deadline - margin);
    tokio::pin!(retrieval);
    let mut held: Option<Vec<Peripheral>> = None;
    loop {
        let matches =
            find_matches(adapter, opts, fresh, held.as_deref().unwrap_or_default()).await?;
        let now = Instant::now();
        let expired = now >= deadline;
        let candidates: Vec<_> = matches.iter().map(|(p, live)| (p.id(), *live)).collect();
        let settled = now.duration_since(started) >= LIVE_FIRST;
        if let Some(i) = choose(&candidates, tried, settled, expired) {
            return Ok(matches[i].0.clone());
        }
        if expired {
            return Err(not_found(opts));
        }
        releases.poll();
        // Never past the deadline: its look is the one that decides.
        let pause = tokio::time::sleep(
            Duration::from_millis(300).min(deadline.saturating_duration_since(now)),
        );
        tokio::select! {
            found = &mut retrieval, if held.is_none() => held = Some(found),
            _ = pause => {}
        }
    }
}

/// Start the window without the devices btleplug heard before: it keeps
/// every device it ever heard, with what it last advertised, so being
/// listed says nothing of being awake now, and the list would grow as long
/// as the helper searches. Cleared only while none of this process's links
/// is up (clearing would cancel it): then the list is kept as it is, and
/// only what is connected counts as live. Whether the list was cleared.
async fn forget_heard(adapter: &Adapter) -> bool {
    for p in adapter.peripherals().await.unwrap_or_default() {
        if p.is_connected().await.unwrap_or(false) {
            debug!("a link of this process is up: the devices heard before are kept");
            return false;
        }
    }
    match adapter.clear_peripherals().await {
        Ok(()) => true,
        Err(e) => {
            debug!(%e, "forgetting the devices heard before failed");
            false
        }
    }
}

/// How long before the scan window's end the system's list of connected
/// trackers has to be in (at most a quarter of the window).
const RETRIEVAL_MARGIN: Duration = Duration::from_millis(500);

/// The trackers the system holds connected (for another application, or
/// for the engine's helper of another run) that are the one looked for:
/// the one asked for by address, if the system knows it, connected or not
/// (a connection to it can be asked for without hearing it), else those
/// with the Nx service whose name matches. A tracker in use has stopped
/// advertising: without this, it is never found. Within `deadline`; a
/// failure is logged and the search goes on with what the discovery hears.
async fn held_by_system(
    adapter: &Adapter,
    opts: &ConnectOptions,
    deadline: Instant,
) -> Vec<Peripheral> {
    let options = match &opts.address {
        Some(address) => RetrievePeripheralsOptions {
            identifiers: Some(vec![address.peripheral_id()]),
            services: None,
        },
        None => RetrievePeripheralsOptions {
            identifiers: None,
            services: Some(vec![uuids::SERVICE]),
        },
    };
    let deadline = tokio::time::Instant::from_std(deadline);
    let listed = match tokio::time::timeout_at(deadline, adapter.retrieve_peripherals(options))
        .await
    {
        Ok(Ok(listed)) => listed,
        Ok(Err(e)) => {
            info!(%e, "the system did not list its connected trackers: one in use elsewhere may be missed");
            return Vec::new();
        }
        Err(_) => {
            info!(
                "the system took too long to list its connected trackers: one in use elsewhere may be missed"
            );
            return Vec::new();
        }
    };
    if let Some(address) = &opts.address {
        return listed.into_iter().filter(|p| address.names(p)).collect();
    }
    let wanted = opts.name_contains.to_lowercase();
    let mut held = Vec::new();
    for p in listed {
        let name = p
            .properties()
            .await
            .ok()
            .flatten()
            .and_then(|props| props.local_name);
        if held_matches(name, &wanted) {
            held.push(p);
        }
    }
    held
}

/// The matches among the devices btleplug lists and those the system holds
/// (`held`), and whether each is live: heard in this window (everything
/// listed, when the list was `fresh`), connected, or held by the system.
/// The one asked for by address counts as live. btleplug answers from
/// memory: nothing here waits on the radio.
async fn find_matches(
    adapter: &Adapter,
    opts: &ConnectOptions,
    fresh: bool,
    held: &[Peripheral],
) -> Result<Vec<(Peripheral, bool)>, NxError> {
    let listed = adapter.peripherals().await?;
    if let Some(address) = &opts.address {
        let found = listed
            .into_iter()
            .chain(held.iter().cloned())
            .find(|p| address.names(p));
        return Ok(found.map(|p| (p, true)).into_iter().collect());
    }
    let wanted = opts.name_contains.to_lowercase();
    let mut found: Vec<(Peripheral, bool)> = Vec::new();
    for p in listed {
        let Ok(Some(props)) = p.properties().await else {
            continue;
        };
        if !name_matches(&props, &wanted) {
            continue;
        }
        let live = fresh || p.is_connected().await.unwrap_or(false);
        found.push((p, live));
    }
    for p in held {
        match found.iter_mut().find(|(f, _)| f.id() == p.id()) {
            Some((_, live)) => *live = true,
            None => found.push((p.clone(), true)),
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a refusal ends the search; a radio that is off or cannot be used
    /// otherwise is skipped, and the authorization is read only when the
    /// state cannot tell.
    #[test]
    fn a_refused_permission_ends_the_search_and_nothing_else_does() {
        let unread = || -> CBManagerAuthorization { panic!("read for nothing") };
        assert!(unusable(CentralState::PoweredOn, "r", unread).is_none());
        assert!(matches!(
            unusable(CentralState::PoweredOff, "r", unread),
            Some(NxError::AdapterOff(_))
        ));
        for (authorization, fatal) in [
            (CBManagerAuthorization::Denied, true),
            (CBManagerAuthorization::Restricted, true),
            // The prompt still up, or no radio while allowed.
            (CBManagerAuthorization::NotDetermined, false),
            (CBManagerAuthorization::AllowedAlways, false),
        ] {
            let outcome = unusable(CentralState::Unknown, "r", || authorization);
            if fatal {
                assert!(
                    matches!(outcome, Some(NxError::NotAllowed)),
                    "{authorization:?}"
                );
            } else {
                assert!(
                    matches!(outcome, Some(NxError::AdapterUnavailable(_))),
                    "{authorization:?}"
                );
            }
        }
    }
}
