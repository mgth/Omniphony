//! BlueZ: the adapters, discovery, the connection to a possibly-asleep
//! tracker and its notification registration.

use std::time::{Duration, Instant};

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use dbus::arg::PropMap;

use btleplug::api::{Central, Manager as _, Peripheral as _, PeripheralProperties};
use btleplug::platform::{Adapter, Manager, Peripheral, PeripheralId};
use tracing::{debug, info, warn};

use super::discovery::Discovery;
use super::link::{BluezBus, DeviceLink, Registration, Started};
use crate::nx::ble::release::{Release, Releases};
use crate::nx::ble::select::{CutShort, LIVE_FIRST, Look, choose, merge_matches, name_matches};
use crate::nx::ble::tracker::{ConnectOptions, Held, Tracker};
use crate::nx::error::NxError;

const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
const DEVICE: &str = "org.bluez.Device1";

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
pub async fn discover(target: &Peripheral) -> Result<(), NxError> {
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

/// Register for the tracker's `a015` notifications, on a connection of this
/// registration's own: held for the session, dropped at its end, which
/// releases it ([`Registration`]). A failed start leaves nothing to release.
pub async fn subscribe(tracker: &Tracker, link: &DeviceLink) -> Result<Registration, NxError> {
    link.register(tracker.notify_char.service_uuid, tracker.notify_char.uuid)
        .await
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

#[cfg(test)]
mod tests {
    use super::*;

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
