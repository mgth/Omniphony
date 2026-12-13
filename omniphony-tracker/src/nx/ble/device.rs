//! Discovery, connection and the start handshake.

use std::time::{Duration, Instant};

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use dbus::arg::PropMap;

use btleplug::api::{
    Central, CharPropFlags, Characteristic, Manager as _, Peripheral as _, PeripheralProperties,
    WriteType,
};
use btleplug::platform::{Adapter, Manager, Peripheral, PeripheralId};
use tracing::{debug, info, warn};

use super::discovery::Discovery;
use super::link::{BluezBus, DeviceLink, Registration, Started};
use super::release::{Release, Releases};
use super::uuids;
use crate::nx::error::NxError;
use crate::shutdown::Shutdown;

const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
const DEVICE: &str = "org.bluez.Device1";

/// Default advertised-name substring used to recognise the tracker (the
/// command line's default).
#[cfg(test)]
const DEFAULT_NAME: &str = "nx tracker";

/// The device's MAC address, as `--nx-address` takes it.
pub fn device_address(p: &Peripheral) -> String {
    p.address().to_string()
}

/// A device named by `--nx-address`, parsed once so that every way of writing
/// it names the same tracker (`AA:BB:CC:DD:EE:FF`, `aabbccddeeff`). Compared
/// with the peripherals as an identifier, never as text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceAddress(btleplug::api::BDAddr);

/// What `--nx-address` takes, for the error that refuses it.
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
        // Six bytes of two digits, with colons or without.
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
        p.address() == self.0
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

    /// The current adapter's name in BlueZ (`hci0`).
    pub fn current_name(&self) -> &str {
        self.key.split_whitespace().next().unwrap_or(&self.key)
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
    pub async fn advance(&mut self) -> Result<(), NxError> {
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

/// How long a connected device has to have its services resolved, and how
/// often that is asked meanwhile.
const SERVICES_TIMEOUT: Duration = Duration::from_secs(10);
const SERVICES_POLL: Duration = Duration::from_millis(200);

/// Read the device's services once they are all there: BlueZ reports a link
/// (found up, or just made) before it has resolved the services, lists them
/// as it finds them, and a characteristic not listed yet is not an absent
/// one. Only its `ServicesResolved` says the list is complete: an error if
/// it does not come within [`SERVICES_TIMEOUT`], or the link is lost first.
/// The callers make the wait interruptible.
async fn discover(target: &Peripheral) -> Result<(), NxError> {
    resolved::wait(target).await?;
    match tokio::time::timeout(SERVICES_TIMEOUT, target.discover_services()).await {
        Ok(listed) => Ok(listed?),
        Err(_) => Err(NxError::ServicesTimeout(SERVICES_TIMEOUT.as_secs())),
    }
}

/// BlueZ's `ServicesResolved`, which btleplug does not expose.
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

/// Scan until the tracker matching `opts` is seen (or the scan window elapses),
/// then stop scanning and return its handle (NOT connected).
///
/// A controller that is powered off is not scanned ([`NxError::AdapterOff`]):
/// discovery never powers it on ([`Discovery`]). Every window starts
/// discovery afresh, and nothing scans while the tracker is connected.
/// Discovery is stopped on every return path once it was asked for, errors
/// included; a stop that fails is kept in `releases`, asked again until
/// BlueZ takes it.
///
/// When looking by name, a match that is heard in this window or connected is
/// returned at once, unless it is in `tried` (did not answer, or not
/// usefully). Live ones get [`LIVE_FIRST`] to show up; then one only cached
/// is taken, or a tried one that is heard or connected, and at the window's
/// end any. The least recently tried comes first. A device asked for by
/// address is returned as is.
///
/// Heard means an advertisement came in this window ([`Heard`]), not that
/// BlueZ lists a signal strength: it keeps the one of an earlier
/// advertisement for as long as any client's discovery runs, a sleeping
/// tracker's included. The price: while another client's discovery runs,
/// BlueZ signals an awake tracker it already knows only when its strength
/// changes by several dB, so a steady one may count as cached, and be taken
/// [`LIVE_FIRST`] later (or, tried before, at the window's end).
pub async fn scan_for_match(
    adapter: &Adapter,
    name: &str,
    discovery: &Discovery,
    releases: &mut Releases,
    opts: &ConnectOptions,
    tried: &[PeripheralId],
) -> Result<Peripheral, NxError> {
    if !discovery.powered(name).await? {
        return Err(NxError::AdapterOff(name.to_string()));
    }
    let tried = if opts.address.is_some() { &[] } else { tried };
    // Followed from before discovery starts: no advertisement is missed.
    let heard = Heard::start(name).await;
    // A device BlueZ did not know before this window was heard in it.
    let known: HashSet<PeripheralId> = adapter
        .peripherals()
        .await?
        .iter()
        .map(|p| p.id())
        .collect();
    // This window's discovery is the one a failed stop left, if any.
    let left_running = releases
        .adopt(|r| matches!(r, Release::Discovery { adapter, .. } if adapter == name))
        .await;
    if let Err(e) = discovery.start(name, left_running).await {
        // Its answer may have been lost with the discovery started all the
        // same: stopped, so the next window starts clean.
        stop_discovery(discovery, name, releases).await;
        return Err(e);
    }
    let result = async {
        let started = Instant::now();
        let window = Duration::from_secs(opts.scan_secs.max(1));
        let deadline = started + window;
        // The latest view of every match: a look the deadline cut short
        // updates the devices it reached and keeps the matches on devices
        // still listed it did not reach, as last seen, so the window's end
        // still chooses among all of them.
        let mut matches: Vec<(Peripheral, bool)> = Vec::new();
        loop {
            let look = find_matches(adapter, opts, heard.as_ref(), &known, deadline).await?;
            matches = match look.cut_short {
                None => look.found,
                Some(cut) => merge_matches(
                    std::mem::take(&mut matches),
                    look.found,
                    |id| cut.unread(id),
                    |p| p.id(),
                ),
            };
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
            let pause = Duration::from_millis(300).min(deadline.saturating_duration_since(now));
            tokio::time::sleep(pause).await;
        }
    }
    .await;
    stop_discovery(discovery, name, releases).await;
    result
}

/// Stop this process's discovery on `adapter`; kept in `releases` if BlueZ
/// refuses.
async fn stop_discovery(discovery: &Discovery, adapter: &str, releases: &mut Releases) {
    if let Err(e) = discovery.stop(adapter).await {
        debug!(%e, "stopping discovery failed: asked again later");
        releases.push(Release::Discovery {
            discovery: discovery.clone(),
            adapter: adapter.to_string(),
        });
    }
}

/// The devices heard advertising on one adapter since the watch began: those
/// whose signal strength, manufacturer or service data BlueZ signalled, or
/// that BlueZ added with a signal strength. Followed on a bus connection of
/// its own, believing only BlueZ ([`BluezBus`]): another client cannot make a
/// device look heard.
struct Heard {
    ids: Arc<Mutex<HashSet<String>>>,
    stop: Arc<AtomicBool>,
}

impl Heard {
    /// `None` if the adapter's signals cannot be followed: then a signal
    /// strength listed is taken for an advertisement heard.
    async fn start(adapter: &str) -> Option<Self> {
        /// How often the thread looks whether it is still wanted.
        const POLL: Duration = Duration::from_millis(100);
        let root = format!("/org/bluez/{adapter}");
        let ids = Arc::new(Mutex::new(HashSet::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (heard, stopped) = (Arc::clone(&ids), Arc::clone(&stop));
        let (opened, opening) = tokio::sync::oneshot::channel();
        let spawned = std::thread::Builder::new()
            .name("bluez-heard".into())
            .spawn(move || {
                let bus = BluezBus::open(&[
                    format!(
                        "type='signal',sender='org.bluez',path_namespace='{root}',\
                         interface='{PROPERTIES}',member='PropertiesChanged'"
                    ),
                    format!(
                        "type='signal',sender='org.bluez',path='/',\
                         interface='{OBJECT_MANAGER}',member='InterfacesAdded'"
                    ),
                ]);
                if let Err(e) = &bus {
                    debug!(%e, "advertisements cannot be followed");
                }
                // Its starter gone (dropped), nobody would stop it.
                if opened.send(bus.is_ok()).is_err() {
                    return;
                }
                let Ok(bus) = bus else {
                    return;
                };
                let mut believed = true;
                while !stopped.load(Ordering::Relaxed) {
                    if bus.channel.read_write(Some(POLL)).is_err() {
                        return;
                    }
                    while let Some(message) = bus.channel.pop_message() {
                        if bus.owner_left(&message) {
                            // Another BlueZ's signals are not this one's.
                            believed = false;
                        }
                        if believed && let Some(id) = advertised(&bus, &message, &root) {
                            heard.lock().unwrap_or_else(|e| e.into_inner()).insert(id);
                        }
                    }
                }
            });
        if spawned.is_err() {
            return None;
        }
        match tokio::time::timeout(Duration::from_secs(5), opening).await {
            Ok(Ok(true)) => Some(Self { ids, stop }),
            _ => {
                stop.store(true, Ordering::Relaxed);
                None
            }
        }
    }

    fn contains(&self, id: &PeripheralId) -> bool {
        self.ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id.to_string())
    }
}

impl Drop for Heard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The device (`hci0/dev_…`) a BlueZ signal says was heard advertising.
fn advertised(bus: &BluezBus, message: &dbus::Message, root: &str) -> Option<String> {
    /// A device right under the adapter: its id, as btleplug names it.
    fn device(root: &str, path: &str) -> Option<String> {
        let node = path.strip_prefix(root)?.strip_prefix('/')?;
        (!node.is_empty() && !node.contains('/'))
            .then(|| path.strip_prefix("/org/bluez/").unwrap_or(path).to_string())
    }
    let is_device = |p: &str| device(root, p).is_some();
    if bus.bluez_signal(message, PROPERTIES, "PropertiesChanged", is_device) {
        let (interface, changed, _) = message.read3::<&str, PropMap, Vec<String>>().ok()?;
        let heard = ["RSSI", "ManufacturerData", "ServiceData"];
        if interface == DEVICE && heard.iter().any(|k| changed.contains_key(*k)) {
            return device(root, &message.path()?);
        }
    } else if bus.bluez_signal(message, OBJECT_MANAGER, "InterfacesAdded", |p| p == "/") {
        let (path, interfaces) = message
            .read2::<dbus::Path, std::collections::HashMap<String, PropMap>>()
            .ok()?;
        if interfaces.get(DEVICE)?.contains_key("RSSI") {
            return device(root, &path);
        }
    }
    None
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
/// [`wait_for_connection`]): discover services and find `a015` and `a011`,
/// so that the subscription ([`subscribe`]) is known before it is asked for.
/// The start command is the caller's ([`send_start`]), written once it has opened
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
pub async fn prepare(target: Peripheral, name: Option<String>) -> Result<Tracker, NxError> {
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

    Ok(Tracker {
        peripheral: target,
        notify_char,
        write_char,
        name,
        address,
    })
}

/// Register for the tracker's `a015` notifications, on a connection of this
/// registration's own: held for the session, dropped at its end, which
/// releases it ([`Registration`]). A failed start leaves nothing to release.
pub async fn subscribe(tracker: &Tracker, link: &DeviceLink) -> Result<Registration, NxError> {
    link.register(tracker.notify_char.service_uuid, tracker.notify_char.uuid)
        .await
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

/// A link up, and whose: brought up by a request of this process (`ours`),
/// or found up. Known by the generation it came up in (see [`DeviceLink`]).
#[derive(Clone, Copy, Debug)]
pub struct Held {
    pub generation: u64,
    pub ours: bool,
}

/// Bring up the link to a possibly-asleep tracker without spamming BlueZ.
///
/// BlueZ keeps a *pending* connection to a known device and completes it the
/// moment the device re-advertises (i.e. when the user short-presses its
/// button). So the link is asked for once and then waited for, as BlueZ
/// signals it: asking again while one is pending only returns `In Progress`.
/// The request is asked again when BlueZ ends it without a link, and now and
/// then when it is another client's, and the user is reminded periodically.
///
/// A connect error that waiting cannot cure ([`is_definitive`]: pairing
/// rejected, permission denied, the attempt failed, the device or adapter
/// gone) is returned, so the caller reports it instead of showing a sleeping
/// tracker.
///
/// Waits for as long as it takes, the right thing for a sleeping tracker on
/// the only adapter; the caller bounds it when there is another adapter to
/// try ([`Adapters::handoff_due`]). Abandoned, it leaves a request of this
/// process pending ([`super::link::LinkState::pending`]).
pub async fn wait_for_connection(target: &Peripheral, link: &DeviceLink) -> Result<Held, NxError> {
    const REARM_EVERY: Duration = Duration::from_secs(60);
    const RETRY_AFTER: Duration = Duration::from_secs(2);
    const HINT_EVERY: Duration = Duration::from_secs(120);
    // While no request of this process is pending (another client's is, or
    // none): `Connected` read again this often, since BlueZ 5.66 to 5.72 may
    // bring a link up without signalling it.
    const RECONCILE_EVERY: Duration = Duration::from_secs(1);

    let mut changes = link.changes();
    let mut ask_at = Some(Instant::now());
    // A request of this process answered up, or a link of its own up since
    // this generation: down again, it was reached and lost, and is asked
    // again soon (not left to the re-arm meant for another client's).
    let mut answered_up = false;
    let mut lost_after = link.state().generation;
    let mut next_hint = Instant::now() + HINT_EVERY;
    let mut reconcile_at = Instant::now() + RECONCILE_EVERY;
    loop {
        if link.state().gone {
            return Err(NxError::Bt(btleplug::Error::DeviceNotFound));
        }
        if ask_at.is_some_and(|at| Instant::now() >= at) {
            match link.request().await {
                Started::Pending => debug!("connect pending — waiting for the tracker to wake"),
                Started::Up => answered_up = true,
                Started::Elsewhere => {
                    debug!("another client's connection is being made — waiting for it")
                }
                Started::Refused(e) if is_definitive(&e) => return Err(e.into()),
                Started::Refused(e) => debug!(%e, "connect refused for now"),
                Started::Unknown => debug!("BlueZ did not answer the connect in time"),
            }
            ask_at = None;
        }
        let state = link.state();
        if state.gone {
            return Err(NxError::Bt(btleplug::Error::DeviceNotFound));
        }
        if state.connected {
            // Seen up, maybe only for a moment (a tracker reached and lost
            // as it wakes): confirmed by a read on the same connection, once
            // every change signalled before is seen.
            let state = match link.sync().await {
                Ok(read) if !read.connected => continue,
                Ok(read) => read,
                Err(e) => {
                    debug!(%e, "the link's state is unreadable: taken as seen");
                    state
                }
            };
            return Ok(Held {
                generation: state.generation,
                ours: state.ours == Some(state.generation),
            });
        }
        if let Some(e) = link.take_failure() {
            if is_definitive(&e) {
                return Err(e.into());
            }
            debug!(%e, "the connect ended without a link — asking again");
            ask_at = Some(Instant::now() + RETRY_AFTER);
        }
        if ask_at.is_none() && !state.pending {
            let lost = answered_up || state.ours.is_some_and(|g| g > lost_after);
            ask_at = Some(if lost {
                debug!("the link was reached and lost — asking again");
                answered_up = false;
                lost_after = state.generation;
                Instant::now() + RETRY_AFTER
            } else {
                // Another client's, or not taken: asked again now and then,
                // in case it was dropped.
                Instant::now() + REARM_EVERY
            });
        }
        let mut wake = ask_at.map_or(next_hint, |at| at.min(next_hint));
        if !state.pending {
            wake = wake.min(reconcile_at);
        }
        tokio::select! {
            changed = changes.changed() => {
                if changed.is_err() {
                    return Err(NxError::Bus("the device watch ended".into()));
                }
            }
            _ = tokio::time::sleep_until(wake.into()) => {}
        }
        let now = Instant::now();
        if !link.state().pending && now >= reconcile_at {
            // A link it finds up counts as seen: not this process's.
            if let Err(e) = link.sync().await {
                debug!(%e, "the link's state is unreadable for now");
            }
            reconcile_at = Instant::now() + RECONCILE_EVERY;
        }
        if now >= next_hint {
            info!(address = %device_address(target), "waiting for the tracker — short-press its button to wake it");
            next_hint = now + HINT_EVERY;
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

/// Whether a connect error is a definitive failure rather than a pending
/// connection to a tracker that is asleep (`In Progress`, a D-Bus reply
/// timeout, "not connected" — all cured by waiting).
pub fn is_definitive(error: &btleplug::Error) -> bool {
    use btleplug::Error as E;
    match error {
        E::PermissionDenied | E::DeviceNotFound | E::NotSupported(_) => true,
        E::TimedOut(_) | E::NotConnected => false,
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

/// Whether a matching device shows it advertises in this window: heard by
/// the advertisement watch, or newly listed with a signal strength. Without
/// the watch (it could not be set up), only a device newly listed counts: a
/// signal strength BlueZ kept from before (another client's discovery keeps
/// it for a sleeping device) says nothing.
fn advertises(heard: Option<bool>, known_before: bool, rssi: bool) -> bool {
    match heard {
        Some(heard) => heard || (!known_before && rssi),
        None => !known_before,
    }
}

/// The peripherals known to the adapter that match `opts`, and whether each
/// is live: heard in this window ([`Heard`]; with no events, one with a
/// signal strength), new in this window (not `known` before it: BlueZ only
/// lists a device it has heard), or connected. The one asked for by address
/// counts as live.
///
/// Within the scan's `deadline`: the listing and each read stop when it
/// comes (slow devices cannot hold the window open), and what was found by
/// then is returned, with the devices left unread if not every one listed was
/// read.
async fn find_matches(
    adapter: &Adapter,
    opts: &ConnectOptions,
    heard: Option<&Heard>,
    known: &HashSet<PeripheralId>,
    deadline: Instant,
) -> Result<Look, NxError> {
    let deadline = tokio::time::Instant::from_std(deadline);
    let wanted_name = opts.name_contains.to_lowercase();
    let Ok(listed) = tokio::time::timeout_at(deadline, adapter.peripherals()).await else {
        return Ok(Look {
            found: Vec::new(),
            cut_short: Some(CutShort::Unlisted),
        });
    };
    let listed = listed?;
    if let Some(addr) = &opts.address {
        let found = listed.into_iter().find(|p| addr.names(p));
        return Ok(Look {
            found: found.map(|p| (p, true)).into_iter().collect(),
            cut_short: None,
        });
    }
    let mut found = Vec::new();
    // Listed but not read (a failed read says nothing): a match an earlier
    // look made is only kept on one of these when this look is cut short,
    // not on a device read as no longer matching, nor one no longer listed.
    let mut unread = Vec::new();
    let mut listed = listed.into_iter();
    while let Some(p) = listed.next() {
        let Ok(props) = tokio::time::timeout_at(deadline, properties(&p)).await else {
            unread.extend(std::iter::once(p).chain(listed).map(|p| p.id()));
            return Ok(Look {
                found,
                cut_short: Some(CutShort::Unread(unread)),
            });
        };
        let Some(props) = props else {
            unread.push(p.id());
            continue;
        };
        let id = p.id();
        if name_matches(&props, &wanted_name) {
            let advertised = advertises(
                heard.map(|h| h.contains(&id)),
                known.contains(&id),
                props.rssi.is_some(),
            );
            let live = advertised
                || tokio::time::timeout_at(deadline, p.is_connected())
                    .await
                    .is_ok_and(|c| c.unwrap_or(false));
            found.push((p, live));
        }
    }
    Ok(Look {
        found,
        cut_short: None,
    })
}

/// What one look at an adapter's devices found.
struct Look {
    /// The matches, and whether each is live.
    found: Vec<(Peripheral, bool)>,
    /// Whether the deadline cut the look short, and where. `None`: every
    /// device listed was read (or its read failed).
    cut_short: Option<CutShort>,
}

/// Where the deadline cut a look short.
enum CutShort {
    /// Before the listing came: nothing is known of any device.
    Unlisted,
    /// Among the reads: the devices listed and not read.
    Unread(Vec<PeripheralId>),
}

impl CutShort {
    /// Whether the look left `id` unread, so a match made on it before is
    /// kept as last seen.
    fn unread(&self, id: &PeripheralId) -> bool {
        match self {
            CutShort::Unlisted => true,
            CutShort::Unread(unread) => unread.contains(id),
        }
    }
}

/// `kept` updated by a look the deadline cut short: the matches it found as
/// it saw them, then the kept ones on devices it left `unread` (one it read
/// and found no longer matching, or no longer listed, is dropped).
fn merge_matches<P, I: PartialEq>(
    kept: Vec<(P, bool)>,
    seen: Vec<(P, bool)>,
    unread: impl Fn(&I) -> bool,
    id: impl Fn(&P) -> I,
) -> Vec<(P, bool)> {
    let mut merged = seen;
    for (p, live) in kept {
        let i = id(&p);
        if unread(&i) && !merged.iter().any(|(q, _)| id(q) == i) {
            merged.push((p, live));
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_look_cut_short_keeps_the_matches_it_did_not_reach() {
        let kept = vec![(1, false), (2, false), (3, true)];
        // Reached 2 (now live) and a new 4, not 1 nor 3.
        let seen = vec![(2, true), (4, false)];
        let merged = merge_matches(kept, seen, |i| [1, 3].contains(i), |p| *p);
        assert_eq!(merged, vec![(2, true), (4, false), (1, false), (3, true)]);
        assert_eq!(
            merge_matches(Vec::new(), vec![(5, true)], |_| true, |p| *p),
            vec![(5, true)]
        );
    }

    #[test]
    fn a_look_cut_short_drops_the_matches_it_read_as_no_longer_matching() {
        let kept = vec![(1, true), (2, false), (3, false)];
        // Read 1 (renamed: no match) and 2 (still a match), not 3.
        let seen = vec![(2, true)];
        let merged = merge_matches(kept, seen, |i| *i == 3, |p| *p);
        assert_eq!(merged, vec![(2, true), (3, false)]);
    }

    #[test]
    fn a_look_cut_short_drops_the_matches_no_longer_listed() {
        let kept = vec![(1, false), (2, false)];
        // 1 is gone from the listing; 2 listed, not read.
        let merged = merge_matches(kept, Vec::new(), |i| *i == 2, |p| *p);
        assert_eq!(merged, vec![(2, false)]);
    }

    #[test]
    fn a_kept_signal_strength_is_not_an_advertisement() {
        // The watch up: heard, or new with a signal strength.
        assert!(advertises(Some(true), true, false));
        assert!(advertises(Some(false), false, true));
        assert!(!advertises(Some(false), true, true));
        // No watch: a device known before with a kept signal strength is
        // a cached one, a newly listed one is awake.
        assert!(!advertises(None, true, true));
        assert!(advertises(None, false, true));
        assert!(advertises(None, false, false));
    }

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

    /// Every way of writing one device names the same one; anything else is
    /// refused rather than never found.
    #[test]
    fn an_address_is_one_device_however_it_is_written() {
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
