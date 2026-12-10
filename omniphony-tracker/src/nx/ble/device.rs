//! Discovery, connection and the start handshake.

use std::time::{Duration, Instant};

use btleplug::api::{
    Central, CentralEvent, CharPropFlags, Characteristic, Manager as _, Peripheral as _,
    PeripheralProperties, RetrievePeripheralsOptions, ScanFilter, WriteType,
};
use btleplug::platform::{Adapter, Manager, Peripheral, PeripheralId};
use tracing::{debug, info, warn};

use super::uuids;
use crate::nx::error::NxError;
use crate::shutdown::Shutdown;

/// Default advertised-name substring used to recognise the tracker.
pub const DEFAULT_NAME: &str = "nx tracker";

/// The identifier `scan` shows and `--nx-address` matches: the MAC address
/// where the platform exposes it, CoreBluetooth's peripheral UUID on macOS
/// (there `address()` is all zeros for every device, so it can neither tell
/// two trackers apart nor match a real MAC).
pub fn device_address(p: &Peripheral) -> String {
    #[cfg(target_os = "macos")]
    {
        p.id().to_string()
    }
    #[cfg(not(target_os = "macos"))]
    {
        p.address().to_string()
    }
}

/// One entry of a BLE scan.
#[derive(Clone, Debug)]
pub struct ScannedDevice {
    pub address: String,
    pub name: Option<String>,
    /// The signal strength last heard, if the stack reports one: its absence
    /// says nothing about a connection (CoreBluetooth records a discovery
    /// without one).
    pub rssi: Option<i16>,
    /// A connection to it is confirmed: the system holds it, or the stack
    /// says it is up.
    pub connected: bool,
    /// Whether the advertised name looks like an Nx tracker.
    pub is_nx: bool,
}

/// A device named by `--nx-address`, parsed once so that every way of writing
/// it names the same tracker: the MAC address (`AA:BB:CC:DD:EE:FF`,
/// `aabbccddeeff`), or on macOS the peripheral UUID (see [`device_address`]).
/// Compared with the peripherals as an identifier, never as text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceAddress(
    #[cfg(target_os = "macos")] uuid::Uuid,
    #[cfg(not(target_os = "macos"))] btleplug::api::BDAddr,
);

/// What `--nx-address` takes on this platform, for the error that refuses it.
#[cfg(target_os = "macos")]
const ADDRESS_FORM: &str = "the peripheral UUID that `scan` shows";
#[cfg(not(target_os = "macos"))]
const ADDRESS_FORM: &str = "a MAC address such as AA:BB:CC:DD:EE:FF";

impl std::str::FromStr for DeviceAddress {
    type Err = NxError;

    fn from_str(s: &str) -> Result<Self, NxError> {
        let invalid = || NxError::InvalidAddress(s.to_owned(), ADDRESS_FORM);
        let s = s.trim();
        // Hex digits and separators only, checked first: btleplug's MAC
        // parser cuts the text at byte offsets (a multibyte character there
        // panics) and lets a sign through in front of each byte.
        let allowed = |c: char| c.is_ascii_hexdigit() || c == ':' || c == '-';
        if !s.chars().all(allowed) {
            return Err(invalid());
        }
        // A MAC address: six bytes of two digits, with colons or without.
        #[cfg(not(target_os = "macos"))]
        {
            let bytes: Vec<&str> = if s.contains(':') {
                s.split(':').collect()
            } else {
                vec![s]
            };
            let two_digits = |b: &&str| b.len() == 2 && b.bytes().all(|c| c.is_ascii_hexdigit());
            let well_formed = match bytes.as_slice() {
                [compact] => compact.len() == 12 && compact.bytes().all(|c| c.is_ascii_hexdigit()),
                bytes => bytes.len() == 6 && bytes.iter().all(two_digits),
            };
            if !well_formed {
                return Err(invalid());
            }
        }
        s.parse().map(Self).map_err(|_| invalid())
    }
}

impl std::fmt::Display for DeviceAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl DeviceAddress {
    /// Whether `p` is the device this names.
    pub fn names(&self, p: &Peripheral) -> bool {
        #[cfg(target_os = "macos")]
        {
            p.id() == PeripheralId::from(self.0)
        }
        #[cfg(not(target_os = "macos"))]
        {
            p.address() == self.0
        }
    }

    /// The identifier of the device this names, where one can be made
    /// without having heard the device (not under BlueZ, whose identifier is
    /// an object path of the adapter's).
    fn peripheral_id(&self) -> Option<PeripheralId> {
        #[cfg(any(windows, target_os = "macos"))]
        {
            Some(self.0.into())
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            None
        }
    }
}

/// How to locate the tracker.
#[derive(Clone, Debug)]
pub struct ConnectOptions {
    /// Exact device; takes precedence over `name_contains` when set.
    pub address: Option<DeviceAddress>,
    /// Case-insensitive substring the advertised name must contain.
    pub name_contains: String,
    /// How long to look for the device before failing.
    pub scan_secs: u64,
    /// Notification rate (Hz) requested in the start command. Ignored by
    /// [`connect_raw`] (which sends no command). 50 default; ~100 max.
    pub rate_hz: u32,
}

/// A connected, started tracker ready to stream notifications.
pub struct Tracker {
    pub peripheral: Peripheral,
    pub notify_char: Characteristic,
    /// `a011`, where the start command goes ([`send_start`]).
    pub write_char: Characteristic,
    pub name: Option<String>,
    pub address: String,
}

/// At or below this percentage, warn that the batteries are about to take the
/// stream down with them.
pub const LOW_BATTERY_PCT: u8 = 20;

/// Outcome of reading the SIG *Battery Level* characteristic (0x2A19).
///
/// Observed 2026-08-21 with flat batteries: the link came up (`Connected: yes`)
/// but a plain read of 0x2A19 returned `org.bluez.Error.Failed`, and BlueZ
/// logged `btd_battery_update() error updating battery: percentage is not
/// valid` as the device pushed out-of-range values. So both `Unreadable` and
/// `Invalid` on a live link mean "replace the batteries", not "it is asleep":
/// a merely dozing tracker still answers a 0x2A19 read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatteryStatus {
    /// A sane percentage (0..=100).
    Ok(u8),
    /// The device reported a percentage above 100 — the gauge is out of range.
    Invalid(u8),
    /// The characteristic exists but the read failed on a live link.
    Unreadable,
    /// The device exposes no battery characteristic.
    Absent,
}

impl std::fmt::Display for BatteryStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BatteryStatus::Ok(pct) => write!(f, "{pct}%"),
            BatteryStatus::Invalid(raw) => write!(f, "invalid ({raw}% reported)"),
            BatteryStatus::Unreadable => write!(f, "unreadable"),
            BatteryStatus::Absent => write!(f, "absent"),
        }
    }
}

/// Classify a raw 0x2A19 value. Split from the I/O so it can be unit-tested.
fn classify_battery(value: &[u8]) -> BatteryStatus {
    match value.first() {
        Some(&pct) if pct <= 100 => BatteryStatus::Ok(pct),
        Some(&pct) => BatteryStatus::Invalid(pct),
        None => BatteryStatus::Unreadable,
    }
}

/// Read the battery level over an established link. Never fails the caller: a
/// failed read is itself a diagnosis ([`BatteryStatus::Unreadable`]).
pub async fn read_battery(peripheral: &Peripheral) -> BatteryStatus {
    let Some(c) = find_char(peripheral, uuids::CHAR_BATTERY_LEVEL) else {
        return BatteryStatus::Absent;
    };
    match peripheral.read(&c).await {
        Ok(value) => classify_battery(&value),
        Err(e) => {
            debug!(%e, "battery level read failed");
            BatteryStatus::Unreadable
        }
    }
}

/// Every Bluetooth adapter of one `Manager` (one D-Bus session, kept for the
/// whole reconnect loop), with the one currently scanned.
///
/// A tracker paired through a second adapter (a USB dongle beside the built-in
/// controller) is only found by scanning that adapter, so the loop moves on to
/// the next one after each scan that misses the tracker or fails (a controller
/// that is listed but radio-blocked) ([`Adapters::advance`]). Adapters are
/// taken in the order of their name (`hci0`, `hci1`, …), so the rotation is
/// stable whatever order the backend lists them in.
pub struct Adapters {
    manager: Manager,
    current: Adapter,
    /// The current adapter's name, to find its place in a fresh listing.
    key: String,
    /// How many adapters the last listing had.
    count: usize,
}

/// Where the one adapter listed at start is kept, never listed again: every
/// CoreBluetooth (macOS) `adapters()` call builds another adapter with its own
/// thread, and WinRT (Windows) names every adapter "WinRT", so they cannot be
/// told apart to rotate through them.
const SINGLE_ADAPTER: bool = cfg!(any(target_os = "macos", windows));

impl Adapters {
    /// Open the session and start on its first adapter.
    pub async fn open() -> Result<Self, NxError> {
        let manager = Manager::new().await?;
        let listed = Self::listed(&manager).await?;
        let count = listed.len();
        let (key, current) = listed.into_iter().next().ok_or(NxError::NoAdapter)?;
        Ok(Self {
            manager,
            current,
            key,
            count,
        })
    }

    /// The adapters there are now, by name; one whose name is unreadable
    /// (going away) is left out.
    async fn listed(manager: &Manager) -> Result<Vec<(String, Adapter)>, NxError> {
        let mut listed = Vec::new();
        for adapter in manager.adapters().await? {
            if let Ok(key) = adapter.adapter_info().await {
                listed.push((key, adapter));
            }
        }
        listed.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(listed)
    }

    pub fn current(&self) -> &Adapter {
        &self.current
    }

    /// Resolve once a connection pending for `limit` should be given up for a
    /// new discovery: at `limit` when the tracker is looked for by name
    /// (`by_name`: another one may have turned up, on this adapter or on
    /// another), else when there is another adapter to look for that very
    /// device on. The adapters are listed again while waiting, since one can
    /// be plugged in during a connection pending for as long as the tracker
    /// sleeps. Also resolve, at any time, when the current adapter is gone: its
    /// pending connection never completes, and BlueZ may not even answer it.
    pub async fn handoff_due(&mut self, limit: Duration, by_name: bool) -> NxError {
        const RELIST_EVERY: Duration = Duration::from_secs(5);
        let give_up = Instant::now() + limit;
        loop {
            let expired = Instant::now() >= give_up;
            if by_name && expired {
                return NxError::ConnectTimeout(limit.as_secs());
            }
            if SINGLE_ADAPTER {
                if !by_name {
                    return std::future::pending().await;
                }
            } else {
                match Self::listed(&self.manager).await {
                    Ok(listed) => {
                        self.count = listed.len();
                        if !listed.iter().any(|(key, _)| *key == self.key) {
                            debug!(key = %self.key, "the adapter is gone");
                            return NxError::AdapterGone;
                        }
                    }
                    Err(e) => debug!(%e, "listing the adapters failed"),
                }
                if expired && self.count > 1 {
                    return NxError::ConnectTimeout(limit.as_secs());
                }
            }
            let wait = match give_up.saturating_duration_since(Instant::now()) {
                Duration::ZERO => RELIST_EVERY,
                left => left.min(RELIST_EVERY),
            };
            tokio::time::sleep(wait).await;
        }
    }

    /// Move to the adapter after the current one, by name, among those there
    /// are now (wrapping round; the same one when it is the only one). None at
    /// all is an error.
    ///
    /// Where there is a single adapter ([`SINGLE_ADAPTER`]) the current one is
    /// kept as it is.
    pub async fn advance(&mut self) -> Result<(), NxError> {
        if SINGLE_ADAPTER {
            return Ok(());
        }
        let mut listed = Self::listed(&self.manager).await?;
        if listed.is_empty() {
            return Err(NxError::NoAdapter);
        }
        let count = listed.len();
        self.count = count;
        // The first one named after the current one; the first of all when
        // the current one is the last (or gone).
        let next = listed
            .iter()
            .position(|(key, _)| *key > self.key)
            .unwrap_or(0);
        let (key, adapter) = listed.swap_remove(next);
        if count > 1 {
            info!(from = %self.key, to = %key, "trying the next Bluetooth adapter");
        }
        self.key = key;
        self.current = adapter;
        Ok(())
    }

    /// If the current adapter is gone (unplugged, hci0 replaced by hci1),
    /// start again from the first one there is now. Whether it was replaced.
    pub async fn replace_if_gone(&mut self) -> Result<bool, NxError> {
        if SINGLE_ADAPTER {
            return Ok(false);
        }
        let Err(gone) = self.current.adapter_info().await else {
            return Ok(false);
        };
        warn!("the Bluetooth adapter is gone ({gone}): looking for another");
        let listed = Self::listed(&self.manager).await?;
        self.count = listed.len();
        let (key, adapter) = listed.into_iter().next().ok_or(NxError::NoAdapter)?;
        self.key = key;
        self.current = adapter;
        Ok(true)
    }
}

/// Every adapter there is, for a one-shot diagnostic (loops use [`Adapters`]).
async fn all_adapters() -> Result<Vec<(String, Adapter)>, NxError> {
    let listed = Adapters::listed(&Manager::new().await?).await?;
    if listed.is_empty() {
        return Err(NxError::NoAdapter);
    }
    Ok(listed)
}

/// Scan for `duration` on every adapter at once and return everything seen,
/// Nx-trackers first. An adapter that cannot scan is reported and skipped;
/// it is an error when none can.
pub async fn scan(duration: Duration) -> Result<Vec<ScannedDevice>, NxError> {
    let adapters = all_adapters().await?;
    let scans = adapters
        .iter()
        .map(|(_, adapter)| scan_adapter(adapter, duration));
    let mut out = Vec::new();
    let mut scanned = false;
    let mut failed = None;
    for ((key, _), result) in adapters.iter().zip(futures::future::join_all(scans).await) {
        match result {
            Ok(devices) => {
                scanned = true;
                out.extend(devices);
            }
            Err(e) => {
                warn!(adapter = %key, "scan failed: {e}");
                failed = Some(e);
            }
        }
    }
    match failed {
        Some(e) if !scanned => Err(e),
        _ => Ok(merge_scans(out)),
    }
}

/// One entry per address (the strongest sighting, an Nx if any sighting says
/// so, connected if any adapter holds it): Nx trackers first, then strongest
/// signal first.
fn merge_scans(mut devices: Vec<ScannedDevice>) -> Vec<ScannedDevice> {
    let connected: std::collections::HashSet<String> = devices
        .iter()
        .filter(|d| d.connected)
        .map(|d| d.address.clone())
        .collect();
    devices.sort_by(|a, b| b.is_nx.cmp(&a.is_nx).then(b.rssi.cmp(&a.rssi)));
    let mut seen = std::collections::HashSet::new();
    devices.retain(|d| seen.insert(d.address.clone()));
    for d in &mut devices {
        d.connected = connected.contains(&d.address);
    }
    devices
}

async fn scan_adapter(
    adapter: &Adapter,
    duration: Duration,
) -> Result<Vec<ScannedDevice>, NxError> {
    adapter.start_scan(ScanFilter::default()).await?;
    let (held, ()) = tokio::join!(
        held_by_system(adapter, None, duration),
        tokio::time::sleep(duration)
    );
    // Before the discovery stops: BlueZ then forgets what only it had seen,
    // and every signal strength.
    let seen = sightings(adapter, &held).await;
    stop_scan(adapter).await;
    seen
}

/// How long the system is given to list the trackers it holds connected.
const RETRIEVE_TIMEOUT: Duration = Duration::from_secs(8);

/// The Nx trackers the system holds connected (for another process, such as
/// the engine's helper), and the device `address` names if the system knows
/// it. WinRT and CoreBluetooth list (`peripherals()`) only what this
/// process's own discovery heard, and a connected tracker has stopped
/// advertising: without these it is never found while in use. Empty under
/// BlueZ, whose list has every device it knows. A failure is logged and the
/// search goes on with what the discovery hears.
async fn held_by_system(
    adapter: &Adapter,
    address: Option<&DeviceAddress>,
    limit: Duration,
) -> Vec<Peripheral> {
    if !cfg!(any(windows, target_os = "macos")) {
        return Vec::new();
    }
    let options = RetrievePeripheralsOptions {
        identifiers: address
            .and_then(DeviceAddress::peripheral_id)
            .map(|id| vec![id]),
        services: Some(vec![uuids::SERVICE]),
    };
    let limit = limit.min(RETRIEVE_TIMEOUT);
    match tokio::time::timeout(limit, adapter.retrieve_peripherals(options)).await {
        Ok(Ok(held)) => held,
        Ok(Err(e)) => {
            info!(%e, "the system did not list its connected trackers: one in use elsewhere may be missed");
            Vec::new()
        }
        Err(_) => {
            info!(
                "the system took too long to list its connected trackers: one in use elsewhere may be missed"
            );
            Vec::new()
        }
    }
}

/// `listed` without those of `held` (by `id`).
fn without<T, Id: PartialEq>(listed: Vec<T>, held: &[T], id: impl Fn(&T) -> Id) -> Vec<T> {
    let held: Vec<Id> = held.iter().map(&id).collect();
    listed
        .into_iter()
        .filter(|l| !held.contains(&id(l)))
        .collect()
}

/// Whether a tracker the system holds connected ([`held_by_system`]: it has
/// the Nx service) is one looked for by name. Its service says more than its
/// name, which the system may not give for a device this process never
/// heard: any is a match for the default name; another name must be shown.
fn held_matches(props: Option<&PeripheralProperties>, wanted: &str) -> bool {
    wanted == DEFAULT_NAME || props.is_some_and(|props| name_matches(props, wanted))
}

/// The devices heard in the running discovery, or connected (`held`: those
/// the discovery cannot hear, see [`held_by_system`]); not those BlueZ only
/// remembers (elsewhere the list holds none).
async fn sightings(adapter: &Adapter, held: &[Peripheral]) -> Result<Vec<ScannedDevice>, NxError> {
    let mut out = Vec::new();
    // Those held first, and once: the backends also add them to their list,
    // where nothing says any more that they are connected Nx trackers.
    let listed = without(adapter.peripherals().await?, held, |p| p.id());
    for p in held {
        out.push(ScannedDevice {
            address: device_address(p),
            name: properties(p).await.and_then(|props| props.local_name),
            rssi: None,
            // The system lists these because it holds them connected.
            connected: true,
            is_nx: true,
        });
    }
    for p in listed {
        let (is_nx, name, rssi) = match properties(&p).await {
            Some(props) => (
                name_matches(&props, DEFAULT_NAME),
                props.local_name,
                props.rssi,
            ),
            None => (false, None, None),
        };
        let connected = p.is_connected().await.unwrap_or(false);
        let heard = rssi.is_some() || cfg!(any(windows, target_os = "macos"));
        if !heard && !connected {
            continue;
        }
        out.push(ScannedDevice {
            address: device_address(&p),
            name,
            rssi,
            connected,
            is_nx,
        });
    }
    Ok(out)
}

/// Whether the link to one device was lost since the watch began, even for
/// a moment between two looks at its state: the adapter's disconnection
/// events are followed. A link lost takes with it this process's
/// subscription and its claim to the link (one that is up again is whoever
/// reconnected's), and what was counted across the loss measures nothing.
#[derive(Clone)]
pub struct LinkWatch {
    lost: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The adapter's events ended: nothing is known of the link any more.
    blind: std::sync::Arc<std::sync::atomic::AtomicBool>,
    _task: std::sync::Arc<Watcher>,
}

/// The task following the events, stopped with its last watch.
struct Watcher(tokio::task::JoinHandle<()>);

impl Drop for Watcher {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl LinkWatch {
    /// Watch `id` from now on: started before the link is looked at or made.
    pub async fn start(adapter: &Adapter, id: PeripheralId) -> Result<Self, NxError> {
        use futures::StreamExt as _;
        use std::sync::atomic::Ordering;
        let mut events = adapter.events().await?;
        let lost = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let blind = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (flag, ended) = (std::sync::Arc::clone(&lost), std::sync::Arc::clone(&blind));
        let task = tokio::spawn(async move {
            while let Some(event) = events.next().await {
                if matches!(&event, CentralEvent::DeviceDisconnected(gone) if *gone == id) {
                    flag.store(true, Ordering::Relaxed);
                }
            }
            // The adapter went, and its links with it.
            ended.store(true, Ordering::Relaxed);
        });
        Ok(Self {
            lost,
            blind,
            _task: std::sync::Arc::new(Watcher(task)),
        })
    }

    pub fn lost(&self) -> bool {
        use std::sync::atomic::Ordering;
        self.lost.load(Ordering::Relaxed) || self.blind.load(Ordering::Relaxed)
    }

    /// The link was just brought up by this process: what was lost before
    /// (an attempt that came up and fell while the tracker woke, a status
    /// change reported while the connect was still pending) was not this
    /// link. Only a loss from now on counts.
    pub fn made(&self) {
        self.lost.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A diagnostic's connection to the tracker.
pub struct Connection {
    pub peripheral: Peripheral,
    /// The link was brought up here, not found up (another process, such as
    /// the engine's helper, may be using that one).
    opened: bool,
    watch: LinkWatch,
}

impl Connection {
    /// Drop the link if this connection brought it up, and it is still that
    /// link: one lost since and up again is another client's.
    pub async fn close(&self) {
        if self.opened
            && !self.watch.lost()
            && let Err(e) = self.peripheral.disconnect().await
        {
            debug!(%e, "disconnect failed");
        }
    }

    /// Whether a loss of the link was seen since it was looked at: known at
    /// once, without asking the Bluetooth stack.
    pub fn seen_lost(&self) -> bool {
        self.watch.lost()
    }

    /// An error once the link was lost, even if it is up again: what a
    /// diagnostic read or counted across the loss says nothing about the
    /// tracker ([`NxError::LinkLost`]).
    pub async fn link_up(&self) -> Result<(), NxError> {
        if self.watch.lost() {
            return Err(NxError::LinkLost);
        }
        match self.peripheral.is_connected().await {
            Ok(true) => Ok(()),
            Ok(false) => Err(NxError::LinkLost),
            Err(e) => Err(e.into()),
        }
    }
}

/// Locate the tracker, on whichever adapter reaches it, and bring up a
/// connection with services discovered, WITHOUT subscribing or writing any
/// command. Opens its own D-Bus session: for one-shot diagnostics, not loops.
pub async fn connect_raw(opts: &ConnectOptions, stop: &Shutdown) -> Result<Connection, NxError> {
    connect_any(opts, false, stop).await
}

/// As [`connect_raw`], also subscribed to `a015`: an adapter refused the
/// subscription is passed over like one that cannot connect.
pub async fn connect_subscribed(
    opts: &ConnectOptions,
    stop: &Shutdown,
) -> Result<Connection, NxError> {
    connect_any(opts, true, stop).await
}

async fn connect_any(
    opts: &ConnectOptions,
    subscribe: bool,
    stop: &Shutdown,
) -> Result<Connection, NxError> {
    let mut error: Option<NxError> = None;
    let mut note = |key: &str, e: NxError| {
        info!(adapter = %key, "no connection through this adapter: {e}");
        // A failure to reach a device says more than its absence from
        // another adapter.
        let absent = matches!(e, NxError::NotFound(_) | NxError::NotFoundAddress(_));
        if error.is_none() || !absent {
            error = Some(e);
        }
    };
    for (key, adapter) in all_adapters().await? {
        // Every matching device once, then the next adapter.
        let mut tried = Vec::new();
        loop {
            let found = interruptible(stop, scan_for_match(&adapter, opts, &tried)).await;
            let target = match found {
                Ok(target) if tried.contains(&target.id()) => break,
                Ok(target) => target,
                Err(NxError::Interrupted) => {
                    stop_scan(&adapter).await;
                    return Err(NxError::Interrupted);
                }
                Err(e) => {
                    note(&key, e);
                    break;
                }
            };
            tried.push(target.id());
            match connect_to(&adapter, target, subscribe, stop).await {
                Ok(connection) => return Ok(connection),
                Err(NxError::Interrupted) => return Err(NxError::Interrupted),
                Err(e) => note(&key, e),
            }
            if opts.address.is_some() {
                break;
            }
        }
    }
    Err(error.unwrap_or(NxError::NoAdapter))
}

/// Run `work`, abandoning it with [`NxError::Interrupted`] once `stop` is
/// requested (Ctrl-C).
pub async fn interruptible<T>(
    stop: &Shutdown,
    work: impl std::future::Future<Output = Result<T, NxError>>,
) -> Result<T, NxError> {
    tokio::select! {
        r = work => r,
        _ = crate::nx::wait_shutdown(stop) => Err(NxError::Interrupted),
    }
}

/// Issue one `connect()`. `ours` is set when the link, if one comes up, is
/// this request's doing (also while it is in flight, for a caller that
/// abandons it): not when another client's was already in progress. A
/// request of ours that outlived its reply stays ours. A link that came up
/// just before the request is a success, and whoever's it was.
async fn request_connection(target: &Peripheral, ours: &mut bool) -> Result<(), btleplug::Error> {
    let before = std::mem::replace(ours, true);
    let result = target.connect().await;
    match result {
        Err(e) if is_already_connected(&e) => {
            *ours = before;
            Ok(())
        }
        Err(e) => {
            if is_in_progress(&e) {
                *ours = before;
            }
            Err(e)
        }
        Ok(()) => Ok(()),
    }
}

/// BlueZ's answer once the device is connected.
fn is_already_connected(error: &btleplug::Error) -> bool {
    format!("{error} {error:?}").contains(ALREADY_CONNECTED)
}

/// BlueZ's answer while a connection to the device is already being made.
fn is_in_progress(error: &btleplug::Error) -> bool {
    format!("{error} {error:?}").contains("org.bluez.Error.InProgress")
}

/// How long a connected device has to have its services resolved, and how
/// often that is asked meanwhile.
const SERVICES_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(target_os = "linux")]
const SERVICES_POLL: Duration = Duration::from_millis(200);

/// Read the device's services once they are all there: BlueZ reports a link
/// (found up, or just made) before it has resolved the services, lists them
/// as it finds them, and a characteristic not listed yet is not an absent
/// one. Only its `ServicesResolved` says the list is complete: an error if
/// it does not come within [`SERVICES_TIMEOUT`], or the link is lost first.
/// The callers make the wait interruptible. Elsewhere the backend's own
/// discovery returns once it is complete.
async fn discover(target: &Peripheral) -> Result<(), NxError> {
    #[cfg(target_os = "linux")]
    resolved::wait(target).await?;
    match tokio::time::timeout(SERVICES_TIMEOUT, target.discover_services()).await {
        Ok(listed) => Ok(listed?),
        Err(_) => Err(NxError::ServicesTimeout(SERVICES_TIMEOUT.as_secs())),
    }
}

/// BlueZ's `ServicesResolved`, which btleplug does not expose.
#[cfg(target_os = "linux")]
mod resolved {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use btleplug::api::Peripheral as _;
    use btleplug::platform::Peripheral;
    use dbus::arg::{PropMap, prop_cast};
    use dbus::blocking::SyncConnection;
    use dbus::blocking::stdintf::org_freedesktop_dbus::Properties as _;

    use super::{NxError, SERVICES_POLL, SERVICES_TIMEOUT};

    /// How long BlueZ has to answer one read of the device's properties.
    const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

    /// What the wait does next, from the device's `Connected` and
    /// `ServicesResolved` and whether the time is up.
    pub(super) fn verdict(
        connected: bool,
        resolved: bool,
        timed_out: bool,
    ) -> Option<Result<(), NxError>> {
        if connected && resolved {
            Some(Ok(()))
        } else if !connected {
            Some(Err(NxError::Bt(btleplug::Error::NotConnected)))
        } else if timed_out {
            Some(Err(NxError::ServicesTimeout(SERVICES_TIMEOUT.as_secs())))
        } else {
            None
        }
    }

    fn blocking<T: Send + 'static>(
        work: impl FnOnce() -> Result<T, dbus::Error> + Send + 'static,
    ) -> impl Future<Output = Result<T, NxError>> {
        let task = tokio::task::spawn_blocking(work);
        async move {
            match task.await {
                Ok(Ok(value)) => Ok(value),
                Ok(Err(e)) => Err(NxError::Bus(e.to_string())),
                Err(e) => Err(NxError::Bus(e.to_string())),
            }
        }
    }

    /// Wait until BlueZ has resolved the services of `target`, a connected
    /// device. One bus connection for the wait, closed with it.
    pub(super) async fn wait(target: &Peripheral) -> Result<(), NxError> {
        let path = format!("/org/bluez/{}", target.id());
        let bus = Arc::new(blocking(SyncConnection::new_system).await?);
        let deadline = Instant::now() + SERVICES_TIMEOUT;
        loop {
            let (bus, path) = (Arc::clone(&bus), path.clone());
            let read = blocking(move || {
                bus.with_proxy("org.bluez", path, REPLY_TIMEOUT)
                    .get_all("org.bluez.Device1")
            })
            .await;
            let timed_out = Instant::now() >= deadline;
            match read {
                Ok(props) => {
                    let props: PropMap = props;
                    let flag = |name| prop_cast::<bool>(&props, name).copied().unwrap_or(false);
                    let (connected, resolved) = (flag("Connected"), flag("ServicesResolved"));
                    if let Some(done) = verdict(connected, resolved, timed_out) {
                        return done;
                    }
                }
                // One read BlueZ was slow to answer is not the device's
                // state: asked again until the time is up.
                Err(e) if timed_out => return Err(e),
                Err(e) => tracing::debug!(%e, "device state unreadable, asking again"),
            }
            tokio::time::sleep(SERVICES_POLL).await;
        }
    }
}

/// One attempt at `target`: a single `connect()` (loops that wait for a
/// sleeping tracker use [`wait_for_connection`]). A link it brought up is
/// dropped if a later step fails or is interrupted, so that another adapter
/// can find the device.
async fn connect_to(
    adapter: &Adapter,
    target: Peripheral,
    subscribe: bool,
    stop: &Shutdown,
) -> Result<Connection, NxError> {
    let watch = LinkWatch::start(adapter, target.id()).await?;
    let name = properties(&target).await.and_then(|p| p.local_name);
    let address = device_address(&target);
    let mut opened = false;
    let result = interruptible(stop, async {
        // The device may already be connected (the engine's helper streaming
        // from it, a previous run that was killed before it could disconnect,
        // or a wake-from-sleep). Re-issuing connect in that state yields a
        // BlueZ "In Progress" error, so only connect if needed.
        if target.is_connected().await.unwrap_or(false) {
            info!(?name, %address, "tracker already connected — reusing link");
        } else {
            info!(?name, %address, "connecting to tracker");
            request_connection(&target, &mut opened).await?;
            watch.made();
        }
        discover(&target).await?;
        if subscribe {
            let notify = find_char(&target, uuids::CHAR_NOTIFY)
                .ok_or(NxError::MissingCharacteristic("a015 (notify)"))?;
            target.subscribe(&notify).await?;
        }
        Ok(())
    })
    .await;
    let connection = Connection {
        peripheral: target,
        opened,
        watch,
    };
    match result {
        Ok(()) => Ok(connection),
        Err(e) => {
            connection.close().await;
            Err(e)
        }
    }
}

/// Scan until the tracker matching `opts` is seen (or the scan window elapses),
/// then stop scanning and return its handle (NOT connected).
///
/// Every window starts discovery afresh, so one the system aborted (WinRT can
/// stop a running watcher) is recovered by the next window, and nothing scans
/// while the tracker is connected. Discovery is stopped on every return path
/// once it has started, errors included: BlueZ rejects a second discovery request from a client that
/// already owns one, so a retry on the same adapter after a failed
/// enumeration would otherwise stay stuck on "busy".
///
/// When looking by name, a match that is heard in this window or connected is
/// returned at once, unless it is in `tried` (did not answer, or not
/// usefully). Live ones get [`LIVE_FIRST`] to show up; then one only cached
/// is taken, or a tried one that is heard or connected, and at the window's
/// end any. The least recently tried comes first. A device asked for by
/// address is returned as is.
pub async fn scan_for_match(
    adapter: &Adapter,
    opts: &ConnectOptions,
    tried: &[PeripheralId],
) -> Result<Peripheral, NxError> {
    let tried = if opts.address.is_some() { &[] } else { tried };
    // WinRT and CoreBluetooth keep every device ever seen: start each window
    // without the previous ones' (nothing is connected while scanning).
    if cfg!(any(windows, target_os = "macos"))
        && let Err(e) = adapter.clear_peripherals().await
    {
        debug!(%e, "clearing the discovery cache failed");
    }
    adapter.start_scan(ScanFilter::default()).await?;
    let result = async {
        let started = Instant::now();
        let window = Duration::from_secs(opts.scan_secs.max(1));
        let deadline = started + window;
        // Beside the discovery, not before it: the system may take seconds
        // to answer, and a tracker that advertises is found meanwhile.
        let retrieval = held_by_system(adapter, opts.address.as_ref(), window);
        tokio::pin!(retrieval);
        let mut held: Option<Vec<Peripheral>> = None;
        loop {
            let matches = find_matches(adapter, opts, held.as_deref().unwrap_or_default()).await?;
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
            let pause = tokio::time::sleep(Duration::from_millis(300));
            tokio::select! {
                found = &mut retrieval, if held.is_none() => held = Some(found),
                _ = pause => {}
            }
        }
    }
    .await;
    stop_scan(adapter).await;
    result
}

/// How long a window leaves live trackers to show up before one that is only
/// cached, or was already tried, is taken.
const LIVE_FIRST: Duration = Duration::from_secs(3);

/// Which of the `candidates` (id, heard now or connected) to connect to (see
/// [`scan_for_match`]).
fn choose<Id: PartialEq>(
    candidates: &[(Id, bool)],
    tried: &[Id],
    settled: bool,
    expired: bool,
) -> Option<usize> {
    let rank = |id: &Id| tried.iter().position(|t| t == id);
    let new = candidates
        .iter()
        .enumerate()
        .filter(|(_, (id, live))| rank(id).is_none() && (*live || settled || expired))
        .min_by_key(|(_, (_, live))| !*live);
    if let Some((i, _)) = new {
        return Some(i);
    }
    candidates
        .iter()
        .enumerate()
        // All tried, or new ones still given time to be heard.
        .filter(|(_, (id, live))| rank(id).is_some() && (expired || (settled && *live)))
        .min_by_key(|(_, (id, live))| (!*live, rank(id)))
        .map(|(i, _)| i)
}

/// Stop discovery, logging (not propagating) a failure: callers stop on every
/// path, including error paths whose own error is the one worth reporting.
pub async fn stop_scan(adapter: &Adapter) {
    if let Err(e) = adapter.stop_scan().await {
        debug!(%e, "stop_scan failed");
    }
}

/// Write type a characteristic supports (`WithResponse` when it advertises
/// `WRITE`, else `WithoutResponse`).
pub(super) fn write_type_for(c: &Characteristic) -> WriteType {
    if c.properties.contains(CharPropFlags::WRITE) {
        WriteType::WithResponse
    } else {
        WriteType::WithoutResponse
    }
}

/// Find a characteristic by UUID on a connected peripheral.
pub(super) fn find_char(peripheral: &Peripheral, uuid: uuid::Uuid) -> Option<Characteristic> {
    peripheral
        .characteristics()
        .into_iter()
        .find(|c| c.uuid == uuid)
}

/// On a peripheral found by [`scan_for_match`] whose link is up (see
/// [`wait_for_connection`]): discover services and subscribe to `a015`. The
/// start command is the caller's ([`send_start`]), written once it has opened
/// the notification stream ([`super::frames`]), so frames the tracker sends
/// before acknowledging the write are not lost.
///
/// The caller drives the steps (scan, connect, subscribe, start) itself so it can
/// report each phase and abandon a pending connect on shutdown. A reconnect
/// loop reuses one caller-owned [`Adapter`] (one D-Bus session for the whole
/// loop; avoids the socket leak that ends in `EMFILE`), and waits for a
/// sleeping tracker through [`wait_for_connection`], which issues `connect()`
/// once and then waits, so BlueZ is never spammed with repeated Connect calls
/// (`In Progress` / `Timeout waiting for reply`).
pub async fn subscribe_on(target: Peripheral, name: Option<String>) -> Result<Tracker, NxError> {
    let address = device_address(&target);
    discover(&target).await?;

    let notify_char = find_char(&target, uuids::CHAR_NOTIFY)
        .ok_or(NxError::MissingCharacteristic("a015 (notify)"))?;
    let write_char = find_char(&target, uuids::CHAR_WRITE)
        .ok_or(NxError::MissingCharacteristic("a011 (write/start)"))?;

    if notify_char.service_uuid != uuids::SERVICE {
        warn!(
            expected = %uuids::SERVICE,
            found = %notify_char.service_uuid,
            "notify characteristic is not under the expected orientation service"
        );
    }

    target.subscribe(&notify_char).await?;
    Ok(Tracker {
        peripheral: target,
        notify_char,
        write_char,
        name,
        address,
    })
}

/// The start-command write to `a011`, owned so it can run beside the
/// notification stream: the tracker may stream before it acknowledges it.
pub fn send_start(
    tracker: &Tracker,
    rate_hz: u32,
) -> impl std::future::Future<Output = Result<(), NxError>> + Send + 'static {
    let peripheral = tracker.peripheral.clone();
    let write_char = tracker.write_char.clone();
    async move {
        debug!(rate_hz, "writing start command to a011");
        peripheral
            .write(
                &write_char,
                &uuids::start_cmd(rate_hz),
                write_type_for(&write_char),
            )
            .await?;
        Ok(())
    }
}

/// Log a battery reading taken on a live link (see [`read_battery`]). The
/// read is the caller's, made once the notification stream is open, so a
/// slow or failing gauge never delays the first poses.
pub fn log_battery(battery: BatteryStatus) {
    match battery {
        BatteryStatus::Ok(pct) if pct <= LOW_BATTERY_PCT => {
            warn!(battery = %battery, "battery low — expect the stream to stop before long")
        }
        BatteryStatus::Ok(pct) => info!(battery = pct, "battery level"),
        BatteryStatus::Invalid(_) | BatteryStatus::Unreadable => warn!(
            battery = %battery,
            "battery gauge is not answering sanely on a live link — flat batteries are the \
             usual cause, and they stop the tracker streaming while the BLE link stays up"
        ),
        BatteryStatus::Absent => debug!("device exposes no battery characteristic"),
    }
}

/// Bring up the link to a possibly-asleep tracker without spamming BlueZ.
///
/// BlueZ keeps a *pending* connection to a known device and completes it the
/// moment the device re-advertises (i.e. when the user short-presses its
/// button). So we issue `connect()` once and then **wait, polling
/// `is_connected`** — re-issuing Connect each retry only returns `In Progress`
/// while one is pending (and the call that does wait returns `Timeout waiting
/// for reply` after BlueZ's D-Bus timeout); both are pure log noise. The first
/// connect also covers the normal fast path. We re-arm occasionally in case
/// BlueZ drops the pending connection, and remind the user periodically.
///
/// A connect error that waiting cannot cure ([`is_definitive`]: pairing
/// rejected, permission denied, the attempt failed, the device or adapter gone)
/// is returned, so
/// the caller reports it instead of showing a sleeping tracker.
///
/// Waits for as long as it takes, the right thing for a sleeping tracker on
/// the only adapter; the caller bounds it when there is another adapter to
/// try ([`Adapters::handoff_due`]).
///
/// `ours` tells whether the link (or the pending request, if the wait is
/// abandoned) is this process's, see [`request_connection`].
pub async fn wait_for_connection(target: &Peripheral, ours: &mut bool) -> Result<(), NxError> {
    const POLL: Duration = Duration::from_secs(2);
    const REARM_EVERY: Duration = Duration::from_secs(60);
    const HINT_EVERY: Duration = Duration::from_secs(120);

    if let Err(e) = request_connection(target, ours).await {
        if attempt_over(&e) {
            return Err(e.into());
        }
        debug!(%e, "connect pending — waiting for the tracker to wake");
    }
    let mut last_rearm = Instant::now();
    let mut last_hint = Instant::now();
    loop {
        match target.is_connected().await {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            // The device (or its adapter) is gone: a replacement adapter only
            // turns up through a new discovery, so hand back to the caller.
            Err(e) if is_definitive(&e) => return Err(e.into()),
            Err(e) => debug!(%e, "connection state unreadable — still waiting"),
        }
        tokio::time::sleep(POLL).await;
        let now = Instant::now();
        if now.duration_since(last_rearm) >= REARM_EVERY {
            // Re-arm in case the pending connect was dropped; "In Progress" (one
            // is still pending) is expected and harmless here.
            if let Err(e) = request_connection(target, ours).await {
                if attempt_over(&e) {
                    return Err(e.into());
                }
                debug!(%e, "re-arm connect");
            }
            last_rearm = Instant::now();
        }
        if now.duration_since(last_hint) >= HINT_EVERY {
            info!(address = %device_address(target), "waiting for the tracker — short-press its button to wake it");
            last_hint = now;
        }
    }
}

/// D-Bus error names of a connect that waiting will not cure.
const DEFINITIVE_CONNECT_ERRORS: [&str; 2] = [
    "org.freedesktop.DBus.Error.UnknownObject",
    "org.freedesktop.DBus.Error.AccessDenied",
];

/// What BlueZ's own errors are named: it answered, so the attempt is over,
/// refused or failed (`Failed`, `le-connection-abort-by-local`)…
const BLUEZ_ERROR: &str = "org.bluez.Error.";

/// …except these, about a link being made or already up.
const BLUEZ_NOT_OVER: [&str; 2] = ["org.bluez.Error.InProgress", ALREADY_CONNECTED];
const ALREADY_CONNECTED: &str = "org.bluez.Error.AlreadyConnected";

/// Whether the attempt `connect()` made is over with this error. On Windows
/// any error is: WinRT keeps nothing pending once the call returned (an
/// unreachable device is reported as `NotConnected`), and btleplug drops the
/// handle it would be noticed connected by.
fn attempt_over(error: &btleplug::Error) -> bool {
    cfg!(windows) || is_definitive(error)
}

/// What CoreBluetooth answers once it has discarded the peripheral (Bluetooth
/// turned off, say): the handle never connects again, only a new discovery
/// yields a working one.
const DISCARDED_PERIPHERAL: [&str; 2] = ["Device disconnected", "Peripheral no longer available"];

/// Whether a connect error is a definitive failure rather than a pending
/// connection to a tracker that is asleep (`In Progress`, a D-Bus reply
/// timeout, "not connected" — all cured by waiting).
pub fn is_definitive(error: &btleplug::Error) -> bool {
    use btleplug::Error as E;
    match error {
        E::PermissionDenied | E::DeviceNotFound | E::NotSupported(_) => true,
        E::TimedOut(_) | E::NotConnected => false,
        E::RuntimeError(text) if DISCARDED_PERIPHERAL.contains(&text.as_str()) => true,
        // BlueZ errors arrive boxed (bluez-async's `DbusError`): their
        // display text is the D-Bus message alone ("Authentication
        // Rejected"); the error name is only in the debug form ("D-Bus
        // error: <message> (<name>)"), so both are searched.
        other => {
            let text = format!("{other} {other:?}");
            let named = |names: &[&str]| names.iter().any(|name| text.contains(name));
            named(&DEFINITIVE_CONNECT_ERRORS)
                || (text.contains(BLUEZ_ERROR) && !named(&BLUEZ_NOT_OVER))
        }
    }
}

/// Drop the BLE link so the next connect starts from a clean state. Used after
/// the notification stream genuinely ends so a stale link is released before
/// reconnecting, and on shutdown.
pub async fn disconnect(tracker: &Tracker) -> Result<(), NxError> {
    tracker.peripheral.disconnect().await?;
    Ok(())
}

/// Release this process's notification subscription, leaving the link up.
pub async fn unsubscribe(tracker: &Tracker) -> Result<(), NxError> {
    tracker.peripheral.unsubscribe(&tracker.notify_char).await?;
    Ok(())
}

/// Whether the underlying BLE link is still up. Used to tell an idle/asleep but
/// still-connected tracker (hold the link and wait — reconnect churn is what
/// wedges this device) from a genuine disconnection (reconnect).
pub async fn is_connected(tracker: &Tracker) -> bool {
    tracker.peripheral.is_connected().await.unwrap_or(false)
}

/// Whether either of the device's names contains `wanted` (lower case): the
/// one shown (`local_name`, under BlueZ the alias the user may have given it)
/// or the one it advertises, which a rename leaves alone.
fn name_matches(props: &PeripheralProperties, wanted: &str) -> bool {
    [&props.local_name, &props.advertisement_name]
        .into_iter()
        .flatten()
        .any(|name| name.to_lowercase().contains(wanted))
}

/// The device's properties, if they can be read: one that cannot (it went
/// away since it was listed) says nothing about the others.
async fn properties(p: &Peripheral) -> Option<PeripheralProperties> {
    match p.properties().await {
        Ok(props) => props,
        Err(e) => {
            debug!(address = %device_address(p), %e, "reading properties failed");
            None
        }
    }
}

/// The peripherals known to the adapter, and those the system holds
/// connected (`held`, see [`held_by_system`]), that match `opts`, and whether
/// each is live: heard in this window (BlueZ lists cached devices too, but
/// those have no RSSI) or connected. The one asked for by address counts as
/// live.
async fn find_matches(
    adapter: &Adapter,
    opts: &ConnectOptions,
    held: &[Peripheral],
) -> Result<Vec<(Peripheral, bool)>, NxError> {
    let wanted_name = opts.name_contains.to_lowercase();
    let listed = adapter.peripherals().await?;
    if let Some(addr) = &opts.address {
        let named = |p: &&Peripheral| addr.names(p);
        let found = listed.iter().chain(held).find(named);
        return Ok(found.map(|p| (p.clone(), true)).into_iter().collect());
    }
    let mut found = Vec::new();
    for p in held {
        if held_matches(properties(p).await.as_ref(), &wanted_name) {
            found.push((p.clone(), true));
        }
    }
    // Judged above, as held: the backends also add them to their list, where
    // they would be judged by a name and a signal they may not have.
    for p in without(listed, held, |p| p.id()) {
        if let Some(props) = properties(&p).await
            && name_matches(&props, &wanted_name)
        {
            let live = props.rssi.is_some() || p.is_connected().await.unwrap_or(false);
            found.push((p, live));
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_percentages_in_range_are_ok() {
        assert_eq!(classify_battery(&[0]), BatteryStatus::Ok(0));
        assert_eq!(classify_battery(&[100]), BatteryStatus::Ok(100));
        // Extra bytes are ignored: 0x2A19 is one byte of percent.
        assert_eq!(classify_battery(&[42, 0xff]), BatteryStatus::Ok(42));
    }

    #[test]
    fn out_of_range_percentages_are_invalid() {
        // What BlueZ rejects with "percentage is not valid".
        assert_eq!(classify_battery(&[101]), BatteryStatus::Invalid(101));
        assert_eq!(classify_battery(&[0xff]), BatteryStatus::Invalid(255));
    }

    #[test]
    fn a_renamed_tracker_matches_by_its_advertised_name() {
        let named = |local: Option<&str>, advertised: Option<&str>| PeripheralProperties {
            local_name: local.map(Into::into),
            advertisement_name: advertised.map(Into::into),
            ..Default::default()
        };
        for (local, advertised, matches) in [
            (Some("Studio headphones"), Some("Nx Tracker 2"), true),
            (Some("Nx Tracker"), None, true),
            (None, Some("NX TRACKER"), true),
            (Some("Studio headphones"), Some("Other"), false),
            (None, None, false),
        ] {
            assert_eq!(
                name_matches(&named(local, advertised), DEFAULT_NAME),
                matches,
                "{local:?} {advertised:?}"
            );
        }
    }

    #[test]
    fn a_tracker_held_connected_matches_by_its_service_or_its_name() {
        let named = |name: &str| PeripheralProperties {
            local_name: Some(name.into()),
            ..Default::default()
        };
        // Whatever the system says of its name, for the default search.
        assert!(held_matches(None, DEFAULT_NAME));
        assert!(held_matches(
            Some(&named("Studio headphones")),
            DEFAULT_NAME
        ));
        assert!(held_matches(Some(&Default::default()), DEFAULT_NAME));
        // Held ones are judged once, as held, though the backend lists them
        // too.
        assert_eq!(without(vec![1, 2, 3], &[2, 4], |n| *n), [1, 3]);
        assert_eq!(without(vec![1, 2], &[], |n| *n), [1, 2]);
        // Another name was asked for: only one shown to be it.
        assert!(held_matches(Some(&named("Nx Tracker 2")), "tracker 2"));
        assert!(!held_matches(Some(&named("Nx Tracker 1")), "tracker 2"));
        assert!(!held_matches(None, "tracker 2"));
    }

    #[test]
    fn an_address_names_an_identifier_only_where_one_can_be_made() {
        #[cfg(not(target_os = "macos"))]
        let written = "AA:BB:CC:DD:EE:01";
        #[cfg(target_os = "macos")]
        let written = "6f1c2a3b-4d5e-4f60-8172-8394a5b6c7d8";
        let address: DeviceAddress = written.parse().unwrap();
        assert_eq!(
            address.peripheral_id().is_some(),
            cfg!(any(windows, target_os = "macos"))
        );
    }

    /// Every way of writing one device names the same one; anything else is
    /// refused rather than never found.
    #[test]
    fn an_address_is_one_device_however_it_is_written() {
        #[cfg(not(target_os = "macos"))]
        let (canonical, others, foreign): (_, &[&str], _) = (
            "AA:BB:CC:DD:EE:01",
            &[
                "aa:bb:cc:dd:ee:01",
                "AABBCCDDEE01",
                "aabbccddee01",
                " AA:BB:CC:DD:EE:01 ",
            ],
            "6f1c2a3b-4d5e-4f60-8172-8394a5b6c7d8",
        );
        #[cfg(target_os = "macos")]
        let (canonical, others, foreign): (_, &[&str], _) = (
            "6f1c2a3b-4d5e-4f60-8172-8394a5b6c7d8",
            &[
                "6F1C2A3B-4D5E-4F60-8172-8394A5B6C7D8",
                "6f1c2a3b4d5e4f6081728394a5b6c7d8",
            ],
            "AA:BB:CC:DD:EE:01",
        );
        let address: DeviceAddress = canonical.parse().unwrap();
        for other in others {
            assert_eq!(other.parse::<DeviceAddress>().unwrap(), address, "{other}");
        }
        for wrong in [
            foreign,
            "not an address",
            "",
            "AA:BB:CC:DD:EE",
            // Twelve bytes, a multibyte character across a byte boundary.
            "a€aaaaaaaa",
            "+a+b+c+d+e+f",
            "+a:+b:+c:+d:+e:+f",
            "a:b:c:d:e:f",
            "0aa:bb:cc:dd:ee:ff",
        ] {
            assert!(
                matches!(
                    wrong.parse::<DeviceAddress>(),
                    Err(NxError::InvalidAddress(..))
                ),
                "{wrong:?}"
            );
        }
    }

    #[test]
    fn another_tracker_comes_before_those_already_tried() {
        // (candidates (id, live), tried, settled, expired) -> index
        type Case = (
            &'static [(u8, bool)],
            &'static [u8],
            bool,
            bool,
            Option<usize>,
        );
        let cases: [Case; 10] = [
            // Only cached: after the live ones had time to show up.
            (&[(1, false)], &[], true, false, Some(0)),
            (&[(1, false), (2, true)], &[2], false, false, None),
            // Of two new ones, the one heard now.
            (&[(1, false), (2, true)], &[], false, false, Some(1)),
            (&[(1, false)], &[], false, false, None),
            (&[(1, true), (2, false)], &[1], true, false, Some(1)),
            // Only the tried one: not at once, not while unheard.
            (&[(1, true)], &[1], false, false, None),
            (&[(1, false)], &[1], true, false, None),
            (&[(1, true)], &[1], true, false, Some(0)),
            // At the end of the window, the least recently tried.
            (&[(1, false), (2, false)], &[2, 1], true, true, Some(1)),
            (&[], &[1], true, true, None),
        ];
        for (candidates, tried, settled, expired, expected) in cases {
            assert_eq!(
                choose(candidates, tried, settled, expired),
                expected,
                "{candidates:?} {tried:?} {settled} {expired}"
            );
        }
    }

    #[test]
    fn scans_of_several_adapters_merge_by_address() {
        let seen = |address: &str, rssi, is_nx| ScannedDevice {
            address: address.into(),
            name: None,
            rssi: Some(rssi),
            connected: false,
            is_nx,
        };
        let merged = merge_scans(vec![
            seen("A", -40, false),
            seen("B", -80, true),
            seen("B", -60, true),
        ]);
        let got: Vec<_> = merged.iter().map(|d| (&*d.address, d.rssi)).collect();
        assert_eq!(got, [("B", Some(-60)), ("A", Some(-40))]);
    }

    /// A device one adapter holds connected stays connected in the merge,
    /// whichever sighting gave the strongest signal.
    #[test]
    fn a_merged_scan_keeps_a_connection_any_adapter_saw() {
        let seen = |rssi: Option<i16>, connected| ScannedDevice {
            address: "A".into(),
            name: None,
            rssi,
            connected,
            is_nx: true,
        };
        for sightings in [
            vec![seen(Some(-40), false), seen(None, true)],
            vec![seen(None, true), seen(Some(-40), false)],
        ] {
            let merged = merge_scans(sightings);
            assert_eq!(merged.len(), 1);
            assert!(merged[0].connected);
            assert_eq!(merged[0].rssi, Some(-40));
        }
        let alone = merge_scans(vec![seen(None, false)]);
        assert!(!alone[0].connected, "no signal is not a connection");
    }

    #[test]
    fn empty_read_is_unreadable() {
        assert_eq!(classify_battery(&[]), BatteryStatus::Unreadable);
    }

    #[test]
    fn status_renders_the_distinction_that_matters() {
        assert_eq!(BatteryStatus::Ok(42).to_string(), "42%");
        assert_eq!(
            BatteryStatus::Invalid(255).to_string(),
            "invalid (255% reported)"
        );
        assert_eq!(BatteryStatus::Unreadable.to_string(), "unreadable");
    }
}

#[cfg(test)]
mod definitive_tests {
    use super::is_definitive;
    use btleplug::Error as E;
    use std::time::Duration;

    fn other(text: &str) -> E {
        E::Other(text.to_string().into())
    }

    /// As BlueZ reports it: the error name and message apart, the display
    /// text only the message.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_bluez_rejection_is_definitive_by_its_dbus_name() {
        let rejected = E::from(bluez_async::BluetoothError::DbusError(
            dbus::Error::new_custom(
                "org.bluez.Error.AuthenticationRejected",
                "Authentication Rejected",
            ),
        ));
        assert!(!rejected.to_string().contains("org.bluez"), "{rejected}");
        assert!(is_definitive(&rejected));
        let pending = E::from(bluez_async::BluetoothError::DbusError(
            dbus::Error::new_custom("org.bluez.Error.InProgress", "In Progress"),
        ));
        assert!(!is_definitive(&pending));
    }

    #[test]
    fn rejected_pairing_and_gone_devices_are_definitive() {
        assert!(is_definitive(&E::PermissionDenied));
        assert!(is_definitive(&E::DeviceNotFound));
        assert!(is_definitive(&other(
            "org.bluez.Error.AuthenticationRejected: Authentication Rejected"
        )));
        assert!(is_definitive(&other(
            "org.bluez.Error.Failed: le-connection-abort-by-local"
        )));
        assert!(is_definitive(&other(
            "org.freedesktop.DBus.Error.UnknownObject: Method \"Connect\" doesn't exist"
        )));
    }

    /// As CoreBluetooth reports a peripheral it has dropped.
    #[test]
    fn a_discarded_peripheral_is_definitive() {
        for text in ["Device disconnected", "Peripheral no longer available"] {
            assert!(is_definitive(&E::RuntimeError(text.into())), "{text}");
        }
        assert!(!is_definitive(&E::RuntimeError("busy".into())));
    }

    #[test]
    fn another_clients_request_is_recognised() {
        assert!(super::is_in_progress(&other(
            "org.bluez.Error.InProgress: In Progress"
        )));
        assert!(!super::is_in_progress(&E::TimedOut(Duration::from_secs(
            25
        ))));
        #[cfg(target_os = "linux")]
        assert!(super::is_in_progress(&E::from(
            bluez_async::BluetoothError::DbusError(dbus::Error::new_custom(
                "org.bluez.Error.InProgress",
                "In Progress"
            ))
        )));
    }

    /// WinRT reports an unreachable device so; elsewhere a link may still
    /// come up.
    #[test]
    fn an_unreachable_device_ends_the_attempt_on_windows() {
        for error in [E::NotConnected, E::TimedOut(Duration::from_secs(25))] {
            assert_eq!(super::attempt_over(&error), cfg!(windows), "{error}");
        }
        assert!(super::attempt_over(&E::DeviceNotFound));
    }

    #[test]
    fn a_pending_connection_is_not() {
        assert!(!is_definitive(&E::TimedOut(Duration::from_secs(25))));
        assert!(!is_definitive(&E::NotConnected));
        assert!(!is_definitive(&other(
            "org.bluez.Error.InProgress: In Progress"
        )));
        assert!(!is_definitive(&other(
            "org.bluez.Error.AlreadyConnected: Already Connected"
        )));
        assert!(!is_definitive(&other(
            "org.freedesktop.DBus.Error.NoReply: Did not receive a reply"
        )));
    }
}
