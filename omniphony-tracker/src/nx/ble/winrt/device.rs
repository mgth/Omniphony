//! WinRT: the radio, discovery, the connection to a possibly-asleep tracker
//! and its subscription.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use btleplug::api::{
    Central, CentralEvent, CentralState, Manager as _, Peripheral as _, PeripheralProperties,
    RetrievePeripheralsOptions, ScanFilter,
};
use btleplug::platform::{Adapter, Manager, Peripheral, PeripheralId};
use futures::StreamExt as _;
use tracing::{debug, info};

use super::link::DeviceLink;
use crate::nx::ble::release::Releases;
use crate::nx::ble::select::{LIVE_FIRST, choose, name_matches};
use crate::nx::ble::tracker::{ConnectOptions, Held, Tracker};
use crate::nx::ble::{device_address, uuids};
use crate::nx::error::NxError;

/// The command line's default name (`--nx-name`): any tracker with the Nx
/// service is one, whatever the system calls it.
const DEFAULT_NAME: &str = "nx tracker";

/// The radio. Windows names every adapter "WinRT" and drives them as one, so
/// there is nothing to rotate through: the one listed at start is kept.
pub struct Adapters {
    _manager: Manager,
    current: Adapter,
    /// What the adapter calls itself, for the messages.
    name: String,
}

impl Adapters {
    pub async fn open() -> Result<Self, NxError> {
        let manager = Manager::new().await?;
        let current = manager
            .adapters()
            .await?
            .into_iter()
            .next()
            .ok_or(NxError::NoAdapter)?;
        let name = current
            .adapter_info()
            .await
            .unwrap_or_else(|_| "WinRT".into());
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
    /// turned up), never otherwise (there is no other adapter to try).
    pub async fn handoff_due(&mut self, limit: Duration, by_name: bool) -> NxError {
        if !by_name {
            return std::future::pending().await;
        }
        tokio::time::sleep(limit).await;
        NxError::ConnectTimeout(limit.as_secs())
    }

    /// The one adapter there is stays the current one.
    pub async fn advance(&mut self) -> Result<(), NxError> {
        Ok(())
    }

    /// Never replaced: btleplug's WinRT adapter follows the system's radio.
    pub async fn replace_if_gone(&mut self) -> Result<bool, NxError> {
        Ok(false)
    }
}

/// Discovery under WinRT is this process's own watcher ([`scan_for_match`]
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
/// its hold on the device ([`DeviceLink::disconnect`], at every session's
/// end): no `unsubscribe` is written, since that writes the device's
/// configuration descriptor, which another application's subscription may
/// rely on.
pub struct Registration;

impl Drop for Registration {
    fn drop(&mut self) {
        debug!("subscription left to the release of the device");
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

/// How long a connected device has to have its services read. Windows reads
/// them one service at a time, and btleplug gives each of its uncached
/// reads (the characteristics, then their descriptors) five seconds before
/// it falls back to the cache: on a driver where uncached reads stall, that
/// is ten seconds a service. The tracker has about six; this leaves them all
/// their fallbacks. A link lost meanwhile ends the wait at once, and the
/// caller's shutdown too.
const SERVICES_TIMEOUT: Duration = Duration::from_secs(90);

/// Read the device's services. btleplug returns once Windows has listed
/// them all.
pub async fn discover(target: &Peripheral) -> Result<(), NxError> {
    let lost = async {
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if !target.is_connected().await.unwrap_or(false) {
                return;
            }
        }
    };
    tokio::select! {
        listed = tokio::time::timeout(SERVICES_TIMEOUT, target.discover_services()) => match listed {
            Ok(listed) => Ok(listed?),
            Err(_) => Err(NxError::ServicesTimeout(SERVICES_TIMEOUT.as_secs())),
        },
        _ = lost => Err(NxError::Bt(btleplug::Error::NotConnected)),
    }
}

/// Bring up the link to a possibly-asleep tracker.
///
/// Windows keeps no connection pending: asked for a tracker that sleeps, it
/// answers that it is unreachable after a few seconds. So the link is asked
/// for again after a pause until the tracker wakes, and the user is reminded
/// now and then. An error that asking again cannot cure ([`is_definitive`]:
/// access denied, the device unknown) is returned, so the caller reports it
/// instead of showing a sleeping tracker.
///
/// Waits for as long as it takes; the caller bounds it when looking by name
/// ([`Adapters::handoff_due`]). Abandoned, it leaves nothing behind: a
/// connection still being made is dropped with its future.
pub async fn wait_for_connection(target: &Peripheral, link: &DeviceLink) -> Result<Held, NxError> {
    const RETRY_AFTER: Duration = Duration::from_secs(2);
    const HINT_EVERY: Duration = Duration::from_secs(120);
    let mut next_hint = Instant::now() + HINT_EVERY;
    loop {
        match link.connect().await {
            Ok(state) if state.connected => {
                return Ok(Held {
                    generation: state.generation,
                    ours: true,
                });
            }
            Ok(_) => debug!("the link fell as it came up — asking again"),
            Err(e) if is_definitive(&e) => return Err(e.into()),
            Err(e) => debug!(%e, "the tracker did not answer — asking again"),
        }
        if Instant::now() >= next_hint {
            info!(address = %device_address(target), "waiting for the tracker — short-press its button to wake it");
            next_hint = Instant::now() + HINT_EVERY;
        }
        tokio::time::sleep(RETRY_AFTER).await;
    }
}

/// Whether a connect error is one asking again will not cure. Windows
/// reports a tracker that sleeps or is out of range as unreachable
/// (btleplug's `NotConnected`), and a failed exchange as a communication
/// error: both are asked again.
pub fn is_definitive(error: &btleplug::Error) -> bool {
    use btleplug::Error as E;
    matches!(
        error,
        E::PermissionDenied | E::DeviceNotFound | E::NotSupported(_)
    )
}

/// Scan until the tracker matching `opts` is seen (or the scan window
/// elapses), then stop scanning and return its handle (not connected).
///
/// A radio that is off is not scanned ([`NxError::AdapterOff`]). Windows
/// lists only what this process's discovery heard, and a tracker another
/// application holds connected has stopped advertising: the trackers the
/// system holds connected are asked for beside the discovery
/// ([`held_by_system`]), within the window.
///
/// When looking by name, a match heard in this window, connected, or held
/// by the system is returned at once, unless it is in `tried`. Live ones
/// get [`LIVE_FIRST`] to show up; then one only cached is taken, or a tried
/// one that is live, and at the window's end any. A device asked for by
/// address is returned as is.
pub async fn scan_for_match(
    adapter: &Adapter,
    name: &str,
    _discovery: &super::Discovery,
    releases: &mut Releases,
    opts: &ConnectOptions,
    tried: &[PeripheralId],
) -> Result<Peripheral, NxError> {
    if matches!(adapter.adapter_state().await, Ok(CentralState::PoweredOff)) {
        return Err(NxError::AdapterOff(name.to_string()));
    }
    let tried = if opts.address.is_some() { &[] } else { tried };
    // Followed from before discovery starts: no advertisement is missed.
    let heard = Heard::start(adapter).await;
    adapter.start_scan(ScanFilter::default()).await?;
    let result = async {
        let started = Instant::now();
        let window = Duration::from_secs(opts.scan_secs.max(1));
        let deadline = started + window;
        // Beside the discovery, not before it: the system may take seconds
        // to answer, and a tracker that advertises is found meanwhile.
        let retrieval = held_by_system(adapter, opts, deadline);
        tokio::pin!(retrieval);
        let mut held: Option<Vec<Peripheral>> = None;
        loop {
            let matches =
                find_matches(adapter, opts, &heard, held.as_deref().unwrap_or_default()).await?;
            let now = Instant::now();
            let expired = now >= deadline;
            let candidates: Vec<_> = matches.iter().map(|(p, live)| (p.id(), *live)).collect();
            let settled = now.duration_since(started) >= LIVE_FIRST;
            if let Some(i) = choose(&candidates, tried, settled, expired) {
                return Ok(matches[i].0.clone());
            }
            if expired {
                return Err(match &opts.address {
                    Some(a) => NxError::NotFoundAddress(a.to_string()),
                    None => NxError::NotFound(opts.name_contains.clone()),
                });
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
    .await;
    // This process's own watcher: a stop that fails leaves nothing behind
    // elsewhere, and the next window starts it again.
    if let Err(e) = adapter.stop_scan().await {
        debug!(%e, "stopping discovery failed");
    }
    result
}

/// The devices heard advertising since the watch began, from the adapter's
/// events: btleplug keeps every device it ever heard, with what it last
/// advertised, so being listed says nothing of being awake now.
struct Heard {
    ids: Arc<Mutex<HashSet<PeripheralId>>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Heard {
    async fn start(adapter: &Adapter) -> Self {
        let ids = Arc::new(Mutex::new(HashSet::new()));
        let task = match adapter.events().await {
            Ok(mut events) => {
                let heard = Arc::clone(&ids);
                Some(tokio::spawn(async move {
                    while let Some(event) = events.next().await {
                        if let CentralEvent::DeviceDiscovered(id)
                        | CentralEvent::DeviceUpdated(id) = event
                        {
                            heard.lock().unwrap_or_else(|e| e.into_inner()).insert(id);
                        }
                    }
                }))
            }
            Err(e) => {
                debug!(%e, "advertisements cannot be followed");
                None
            }
        };
        Self { ids, task }
    }

    /// `None`: the events could not be followed, nothing is known.
    fn contains(&self, id: &PeripheralId) -> Option<bool> {
        self.task.as_ref()?;
        Some(
            self.ids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(id),
        )
    }
}

impl Drop for Heard {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

/// The trackers the system holds connected (for another application, or
/// for the engine's helper of another run) that are the one looked for,
/// listed by the Nx service, or by the address asked for. A tracker in use
/// has stopped advertising: without this, it is never found. A failure, or
/// no answer by the window's `deadline`, is logged and the search goes on
/// with what the discovery hears.
///
/// btleplug only learns a device's name once this process connects to it:
/// when looking for a name other than the default, the system's own name
/// for each one is asked for ([`system_name`]), and one whose name cannot
/// be had is not taken for the one looked for.
async fn held_by_system(
    adapter: &Adapter,
    opts: &ConnectOptions,
    deadline: Instant,
) -> Vec<Peripheral> {
    let deadline = tokio::time::Instant::from_std(deadline);
    let options = RetrievePeripheralsOptions {
        identifiers: opts.address.map(|a| vec![a.peripheral_id()]),
        services: Some(vec![uuids::SERVICE]),
    };
    let held = match tokio::time::timeout_at(deadline, adapter.retrieve_peripherals(options)).await
    {
        Ok(Ok(held)) => held,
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
        return held.into_iter().filter(|p| address.names(p)).collect();
    }
    let wanted = opts.name_contains.to_lowercase();
    let mut matching = Vec::new();
    for p in held {
        let name = if wanted == DEFAULT_NAME {
            None
        } else {
            tokio::time::timeout_at(deadline, system_name(p.address()))
                .await
                .ok()
                .flatten()
        };
        if held_matches(name, &wanted) {
            matching.push(p);
        }
    }
    matching
}

/// Whether a tracker the system holds connected (it has the Nx service) is
/// the one looked for by `wanted` (lower case), given the system's `name`
/// for it, if it could be had. Any is one for the default name.
fn held_matches(name: Option<String>, wanted: &str) -> bool {
    if wanted == DEFAULT_NAME {
        return true;
    }
    let props = PeripheralProperties {
        local_name: name,
        ..Default::default()
    };
    name_matches(&props, wanted)
}

/// The name Windows has for the device at `address` (the one it was paired
/// under, or the user gave it).
async fn system_name(address: btleplug::api::BDAddr) -> Option<String> {
    use windows::Devices::Bluetooth::BluetoothLEDevice;
    let device = BluetoothLEDevice::FromBluetoothAddressAsync(u64::from(address))
        .ok()?
        .await
        .ok()?;
    let name = device.Name().ok().map(|n| n.to_string_lossy());
    let _ = device.Close();
    name.filter(|n| !n.is_empty())
}

/// The matches among the devices btleplug lists and those the system holds
/// connected (`held`), and whether each is live: heard in this window,
/// connected, or held by the system. The one asked for by address counts as
/// live. btleplug answers from memory: nothing here waits on the radio.
async fn find_matches(
    adapter: &Adapter,
    opts: &ConnectOptions,
    heard: &Heard,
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
        let id = p.id();
        // Without the events, a listed device counts as heard: btleplug's
        // list is all there is to go on.
        let live = heard.contains(&id).unwrap_or(true) || p.is_connected().await.unwrap_or(false);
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

    #[test]
    fn only_a_refusal_ends_the_wait_for_the_tracker() {
        use btleplug::Error as E;
        assert!(is_definitive(&E::PermissionDenied));
        assert!(is_definitive(&E::DeviceNotFound));
        assert!(is_definitive(&E::NotSupported("ProtocolError".into())));
        // Unreachable (asleep, out of range), a failed exchange, a timeout.
        assert!(!is_definitive(&E::NotConnected));
        assert!(!is_definitive(&E::Other("Communication Error:".into())));
        assert!(!is_definitive(&E::TimedOut(Duration::from_secs(5))));
    }

    #[test]
    fn a_tracker_held_elsewhere_matches_a_custom_name_only_by_its_system_name() {
        // The default name: any tracker with the Nx service.
        assert!(held_matches(None, DEFAULT_NAME));
        // Another name: the system's name has to show it.
        assert!(held_matches(Some("Nx Tracker (desk)".into()), "desk"));
        assert!(held_matches(Some("NX TRACKER".into()), "tracker"));
        assert!(!held_matches(Some("Nx Tracker".into()), "desk"));
        assert!(!held_matches(None, "tracker"));
    }
}
