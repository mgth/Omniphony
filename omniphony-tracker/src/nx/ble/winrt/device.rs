//! WinRT: the radio, discovery, the connection to a possibly-asleep tracker
//! and its subscription.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use btleplug::api::{
    Central, CentralEvent, CentralState, Manager as _, Peripheral as _, PeripheralProperties,
    ScanFilter,
};
use btleplug::platform::{Adapter, Manager, Peripheral, PeripheralId};
use futures::{FutureExt as _, StreamExt as _};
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
/// there is nothing to rotate through: the one listed at start is kept, and
/// replaced only when it is not on while another one is
/// ([`Adapters::replace_if_gone`]).
pub struct Adapters {
    manager: Manager,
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
            manager,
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

    /// There is no other adapter to move to, but a radio that is not on (a
    /// scan found it off, or missed the tracker) may have been replaced
    /// ([`Adapters::replace_if_gone`]).
    pub async fn advance(&mut self) -> Result<(), NxError> {
        self.replace_if_gone().await.map(drop)
    }

    /// If the radio this adapter was made on is not on (a dongle unplugged,
    /// and maybe plugged in again, or the radio switched off), take the first
    /// one there is now if that one is on. Whether it was replaced. None
    /// listed, or the listing failing, is not an error: the dongle may come
    /// back, and the current one is kept meanwhile.
    pub async fn replace_if_gone(&mut self) -> Result<bool, NxError> {
        if matches!(
            self.current.adapter_state().await,
            Ok(CentralState::PoweredOn)
        ) {
            return Ok(false);
        }
        let fresh = match self.manager.adapters().await {
            Ok(listed) => listed.into_iter().next(),
            Err(e) => {
                debug!(%e, "listing the radios failed");
                None
            }
        };
        let Some(fresh) = fresh else {
            return Ok(false);
        };
        if !matches!(fresh.adapter_state().await, Ok(CentralState::PoweredOn)) {
            return Ok(false);
        }
        info!("the Bluetooth radio was replaced: using the one there is now");
        self.current = fresh;
        Ok(true)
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

/// How long one connection attempt may take. btleplug's is the device's
/// services, read uncached, which it gives no limit, and some drivers never
/// answer an uncached read: past this, the attempt is dropped (its device
/// object with it) and made again.
const CONNECT_ATTEMPT: Duration = Duration::from_secs(15);

/// Bring up the link to a possibly-asleep tracker.
///
/// Windows keeps no connection pending here: an attempt ends, the link up
/// or the tracker unreachable (asleep, out of range), or is cut short at
/// [`CONNECT_ATTEMPT`]. So the link is asked for again after a pause until
/// the tracker wakes, and the user is reminded now and then. An error that
/// asking again cannot cure ([`is_definitive`]: access denied, a protocol
/// error) is returned, so the caller reports it instead of showing a
/// sleeping tracker.
///
/// Waits for as long as it takes; the caller bounds it when looking by name
/// ([`Adapters::handoff_due`]). Abandoned, it leaves nothing behind: a
/// connection still being made is dropped with its future, and whatever an
/// attempt that did not succeed left (a link that fell as it came up,
/// btleplug's flag left up) is released before the next one, or before a
/// refusal is returned.
pub async fn wait_for_connection(target: &Peripheral, link: &DeviceLink) -> Result<Held, NxError> {
    const RETRY_AFTER: Duration = Duration::from_secs(2);
    const HINT_EVERY: Duration = Duration::from_secs(120);
    let mut next_hint = Instant::now() + HINT_EVERY;
    loop {
        let failed = match tokio::time::timeout(CONNECT_ATTEMPT, link.connect()).await {
            Ok(Ok(state)) if state.connected => {
                return Ok(Held {
                    generation: state.generation,
                    ours: true,
                });
            }
            Ok(Ok(_)) => {
                debug!("the link fell as it came up — asking again");
                None
            }
            Ok(Err(e)) => {
                debug!(%e, "the connection attempt failed");
                Some(e)
            }
            Err(_) => {
                debug!("the connection attempt took too long — asking again");
                None
            }
        };
        // Whatever the attempt left: a link that fell as it came up, or
        // btleplug's flag, which an attempt that failed (refused, cut short)
        // after the link came up leaves up once its device object is
        // dropped. Released here, since the caller only knows of a link it
        // was handed, so that the next look sees the truth.
        if let Err(e) = link.disconnect().await {
            debug!(%e, "releasing what the attempt left failed");
        }
        if let Some(e) = failed
            && is_definitive(&e)
        {
            return Err(e.into());
        }
        if Instant::now() >= next_hint {
            info!(address = %device_address(target), "waiting for the tracker — short-press its button to wake it");
            next_hint = Instant::now() + HINT_EVERY;
        }
        tokio::time::sleep(RETRY_AFTER).await;
    }
}

/// Whether a connect error is one asking again will not cure: access
/// denied, or a protocol error. Windows reports a tracker that sleeps or is
/// out of range as unreachable (btleplug's `NotConnected`), and a failed
/// exchange as a communication error: both are asked again. So is
/// btleplug's `DeviceNotFound`, which it reports for any failure to open
/// the device or its session, not only for an unknown one.
pub fn is_definitive(error: &btleplug::Error) -> bool {
    use btleplug::Error as E;
    matches!(error, E::PermissionDenied | E::NotSupported(_))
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
    forget_unheld(adapter, opts).await;
    // Followed from before discovery starts: no advertisement is missed.
    let heard = Heard::start(adapter).await;
    adapter.start_scan(ScanFilter::default()).await?;
    let result = async {
        let started = Instant::now();
        let window = Duration::from_secs(opts.scan_secs.max(1));
        let deadline = started + window;
        // Beside the discovery, not before it: the system may take seconds
        // to answer, and a tracker that advertises is found meanwhile. Done
        // a little before the window ends, so that its answer is in for the
        // look that decides.
        let margin = (window / 4).min(RETRIEVAL_MARGIN);
        let retrieval = held_by_system(adapter, opts, deadline - margin);
        tokio::pin!(retrieval);
        // What the system's list has given so far, each as soon as it is in.
        let mut held: Vec<Peripheral> = Vec::new();
        let mut listing = true;
        loop {
            while listing && let Some(next) = retrieval.next().now_or_never() {
                match next {
                    Some(p) => held.push(p),
                    None => listing = false,
                }
            }
            let matches = find_matches(adapter, opts, &heard, &held).await?;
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
                next = retrieval.next(), if listing => match next {
                    Some(p) => held.push(p),
                    None => listing = false,
                },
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

/// btleplug keeps every device it ever heard, and nothing heard once and
/// gone (a phone's rotating address) is ever let go: the list each look
/// reads would grow as long as the helper searches. Past [`FORGET_ABOVE`]
/// devices it is cleared before a scan, while none of its links is up (a
/// link held is never one to lose track of). The device asked for by
/// address, if it was heard before, is re-added (without what it
/// advertised: shown by its address until it is heard again): it may be
/// asleep and still be waited for. A tracker looked for by name is not
/// (btleplug would re-add it without its name): it is heard again when it
/// wakes.
async fn forget_unheld(adapter: &Adapter, opts: &ConnectOptions) {
    let listed = adapter.peripherals().await.unwrap_or_default();
    if listed.len() <= FORGET_ABOVE {
        return;
    }
    for p in &listed {
        if p.is_connected().await.unwrap_or(false) {
            return;
        }
    }
    let keep = opts
        .address
        .as_ref()
        .and_then(|a| listed.iter().find(|p| a.names(p)).map(|p| p.id()));
    debug!(
        devices = listed.len(),
        "forgetting the devices heard before"
    );
    if let Err(e) = adapter.clear_peripherals().await {
        debug!(%e, "forgetting the devices heard before failed");
        return;
    }
    if let Some(id) = keep
        && let Err(e) = adapter.add_peripheral(&id).await
    {
        debug!(%e, "keeping the tracker asked for failed");
    }
}

/// How many devices heard before are kept track of, at most, between scans.
const FORGET_ABOVE: usize = 256;

/// How long before the scan window's end the system's list of connected
/// trackers has to be in (at most a quarter of the window).
const RETRIEVAL_MARGIN: Duration = Duration::from_millis(500);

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
/// for the engine's helper of another run) that are the one looked for: by
/// the address asked for, else by the Nx service and the name. A tracker in
/// use has stopped advertising: without this, it is never found. Listed by
/// this process, each device read on its own ([`connected_device`]), so that
/// one that cannot be read (a keyboard whose session fails) does not hide
/// the others, and each one given as soon as it is read, not after the
/// slowest; the listing, and each device, within `deadline`. A failure is
/// logged and the search goes on with what the discovery hears. The devices
/// this process holds connected itself are left out: btleplug lists them,
/// and their services are not read a second time. (Each is still opened, to
/// read its address, and closed again: an instance of this process's own.)
///
/// btleplug only learns a device's name once this process connects to it:
/// the name is the system's own for it, and one whose name cannot be had is
/// not taken for a name other than the default.
fn held_by_system<'a>(
    adapter: &'a Adapter,
    opts: &'a ConnectOptions,
    deadline: Instant,
) -> impl futures::Stream<Item = Peripheral> + 'a {
    let deadline = tokio::time::Instant::from_std(deadline);
    let by_address = opts.address.as_ref().map(|a| a.peripheral_id());
    let wanted = opts.name_contains.to_lowercase();
    let listing = async move {
        let mut ours = HashSet::new();
        for p in adapter.peripherals().await.unwrap_or_default() {
            if p.is_connected().await.unwrap_or(false) {
                ours.insert(p.address());
            }
        }
        let ids = match tokio::time::timeout_at(deadline, connected_devices()).await {
            Ok(Ok(ids)) => ids,
            Ok(Err(e)) => {
                info!(%e, "the system did not list its connected devices: a tracker in use elsewhere may be missed");
                Vec::new()
            }
            Err(_) => {
                info!(
                    "the system took too long to list its connected devices: a tracker in use elsewhere may be missed"
                );
                Vec::new()
            }
        };
        let ours = Arc::new(ours);
        ids.into_iter().map(move |id| {
            let ours = ours.clone();
            let by_address = by_address.clone();
            let wanted = wanted.clone();
            async move {
                let device = tokio::time::timeout_at(
                    deadline,
                    connected_device(id, &ours, by_address.is_some()),
                )
                .await
                .ok()
                .flatten()?;
                let id = PeripheralId::from(device.address);
                let wanted = match &by_address {
                    Some(address) => *address == id,
                    None => device.nx && held_matches(device.name, &wanted),
                };
                if !wanted {
                    return None;
                }
                match adapter.add_peripheral(&id).await {
                    Ok(p) => Some(p),
                    Err(e) => {
                        debug!(%e, "a connected tracker cannot be taken up");
                        None
                    }
                }
            }
        })
    };
    as_read(listing)
}

/// Each look's answer as soon as it is in, not once the slowest is: a look
/// that stalls (an unrelated device slow to answer) holds back none of the
/// others. The looks come from `listing`, once it is done.
fn as_read<T, L, I, F>(listing: L) -> impl futures::Stream<Item = T>
where
    L: std::future::Future<Output = I>,
    I: IntoIterator<Item = F>,
    F: std::future::Future<Output = Option<T>>,
{
    futures::stream::once(listing)
        .flat_map(|looks| {
            looks
                .into_iter()
                .collect::<futures::stream::FuturesUnordered<_>>()
        })
        .filter_map(std::future::ready)
}

/// One device the system holds connected, as far as it could be read.
struct Connected {
    address: btleplug::api::BDAddr,
    /// The system's name for it, if it has one.
    name: Option<String>,
    /// It has the Nx service (from the system's cache: no exchange).
    nx: bool,
}

/// The ids of the Bluetooth LE devices the system holds connected. Cancelled
/// if the caller gives up first (drops this): WinRT's would run on.
async fn connected_devices() -> windows::core::Result<Vec<windows::core::HSTRING>> {
    use windows::Devices::Bluetooth::{BluetoothConnectionStatus, BluetoothLEDevice};
    use windows::Devices::Enumeration::DeviceInformation;
    let selector = BluetoothLEDevice::GetDeviceSelectorFromConnectionStatus(
        BluetoothConnectionStatus::Connected,
    )?;
    let finding = DeviceInformation::FindAllAsyncAqsFilter(&selector)?;
    let cancel = finding.clone();
    let cancel = OnDrop::new(move || {
        let _ = cancel.Cancel();
    });
    let found = finding.await;
    cancel.disarm();
    // A device whose id cannot be had is left out, not the whole list.
    Ok(found?.into_iter().filter_map(|d| d.Id().ok()).collect())
}

/// What can be read of the connected device `id`; `None` if it cannot be
/// opened, has no address, or is one this process holds (`ours`). Looking
/// `by_address`, the address is all that is read: a service lookup that
/// stalls would lose a tracker already found.
/// Everything opened is closed again, and an operation still running when
/// the caller gives up (drops this) is cancelled: WinRT's would run on.
async fn connected_device(
    id: windows::core::HSTRING,
    ours: &HashSet<btleplug::api::BDAddr>,
    by_address: bool,
) -> Option<Connected> {
    use windows::Devices::Bluetooth::GenericAttributeProfile::GattCommunicationStatus;
    use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothLEDevice};
    let opening = BluetoothLEDevice::FromIdAsync(&id).ok()?;
    let device = {
        let cancel = opening.clone();
        let cancel = OnDrop::new(move || {
            let _ = cancel.Cancel();
        });
        let device = opening.await;
        cancel.disarm();
        device.ok()?
    };
    let closing = device.clone();
    let _close = OnDrop::new(move || {
        let _ = closing.Close();
    });
    let address = btleplug::api::BDAddr::try_from(device.BluetoothAddress().ok()?).ok()?;
    if ours.contains(&address) {
        return None;
    }
    if by_address {
        return Some(Connected {
            address,
            name: None,
            nx: false,
        });
    }
    let name = device
        .Name()
        .ok()
        .map(|n| n.to_string_lossy())
        .filter(|n| !n.is_empty());
    let service = windows::core::GUID::from_u128(uuids::SERVICE.as_u128());
    let asked = device
        .GetGattServicesForUuidWithCacheModeAsync(service, BluetoothCacheMode::Cached)
        .ok();
    let nx = match asked {
        Some(asked) => {
            let cancel = asked.clone();
            let cancel = OnDrop::new(move || {
                let _ = cancel.Cancel();
            });
            let answered = asked.await;
            cancel.disarm();
            match answered {
                Ok(result) => {
                    let services = result.Services().ok();
                    let found = result.Status().ok() == Some(GattCommunicationStatus::Success)
                        && services.as_ref().and_then(|s| s.Size().ok()).unwrap_or(0) > 0;
                    for service in services.into_iter().flatten() {
                        let _ = service.Close();
                    }
                    found
                }
                Err(_) => false,
            }
        }
        None => false,
    };
    Some(Connected { address, name, nx })
}

/// Runs its closure when dropped: what has to happen however a future ends,
/// dropped at an await included.
struct OnDrop<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> OnDrop<F> {
    fn new(f: F) -> Self {
        Self(Some(f))
    }

    /// What it would run is no longer needed: dropped unrun.
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl<F: FnOnce()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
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
    fn a_match_read_is_given_before_a_slower_look_ends() {
        use futures::future::{BoxFuture, pending, ready};
        let looks: Vec<BoxFuture<'static, Option<u32>>> = vec![
            Box::pin(pending()),
            Box::pin(ready(None)),
            Box::pin(ready(Some(7))),
        ];
        let found = as_read(ready(looks));
        futures::pin_mut!(found);
        assert_eq!(found.next().now_or_never(), Some(Some(7)));
        // The stalled look still holds the end back.
        assert_eq!(found.next().now_or_never(), None);
    }

    #[test]
    fn only_a_refusal_ends_the_wait_for_the_tracker() {
        use btleplug::Error as E;
        assert!(is_definitive(&E::PermissionDenied));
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
