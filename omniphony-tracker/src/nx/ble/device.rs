//! Discovery, connection and the start handshake.

use std::time::{Duration, Instant};

use btleplug::api::{
    Central, CharPropFlags, Characteristic, Manager as _, Peripheral as _, ScanFilter, WriteType,
};
use btleplug::platform::{Adapter, Manager, Peripheral};
use tracing::{debug, info, warn};

use super::uuids;
use crate::nx::error::NxError;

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
    pub rssi: Option<i16>,
    /// Whether the advertised name looks like an Nx tracker.
    pub is_nx: bool,
}

/// How to locate the tracker.
#[derive(Clone, Debug)]
pub struct ConnectOptions {
    /// Exact MAC address; takes precedence over `name_contains` when set.
    pub address: Option<String>,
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

/// Open the BlueZ session and return its first adapter.
///
/// Each call creates a fresh `Manager` (a new D-Bus connection); callers that
/// reconnect in a loop MUST create one adapter up front and reuse it via the
/// `*_on` variants, otherwise a socket leaks per attempt until the process hits
/// `EMFILE` ("Too many open files") and can no longer open any BLE socket.
pub async fn first_adapter() -> Result<Adapter, NxError> {
    let manager = Manager::new().await?;
    let adapters = manager.adapters().await?;
    adapters.into_iter().next().ok_or(NxError::NoAdapter)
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
    /// Whether discovery runs on `current` for good ([`DISCOVERY_STAYS_ON`]).
    discovering: bool,
    /// How many adapters the last listing had.
    count: usize,
}

/// CoreBluetooth (macOS) and WinRT (Windows) give one adapter, and btleplug
/// 0.11.8 builds a new one on every `adapters()` call, which is never released:
/// a CoreBluetooth thread on macOS, a radio `StateChanged` handler on Windows.
/// There the adapter is listed once and kept. (WinRT also names every adapter
/// "WinRT", so they could not be told apart anyway.)
const SINGLE_ADAPTER: bool = cfg!(any(target_os = "macos", windows));

/// btleplug 0.11.8's WinRT backend adds a `Received` handler to the adapter's
/// advertisement watcher on every `start_scan` and never removes it, so each
/// discovery window would leave one more. On Windows discovery is started once
/// ([`Adapters::start_discovery`]) and left running; [`scan_for_match`] then
/// only looks.
const DISCOVERY_STAYS_ON: bool = cfg!(windows);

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
            discovering: false,
            count,
        })
    }

    /// Where discovery stays on ([`DISCOVERY_STAYS_ON`]), start it on the
    /// current adapter the first time. Elsewhere [`scan_for_match`] runs each
    /// discovery window itself.
    pub async fn start_discovery(&mut self) -> Result<(), NxError> {
        if DISCOVERY_STAYS_ON && !self.discovering {
            self.current.start_scan(ScanFilter::default()).await?;
            self.discovering = true;
        }
        Ok(())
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

    /// Whether there is another adapter to try (as of the last listing).
    pub fn several(&self) -> bool {
        self.count > 1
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
        self.discovering = false;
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
        self.discovering = false;
        Ok(true)
    }
}

/// Scan for `duration` and return everything seen, Nx-trackers first.
pub async fn scan(duration: Duration) -> Result<Vec<ScannedDevice>, NxError> {
    let adapter = first_adapter().await?;
    adapter.start_scan(ScanFilter::default()).await?;
    tokio::time::sleep(duration).await;
    stop_scan(&adapter).await;

    let mut out = Vec::new();
    for p in adapter.peripherals().await? {
        let (name, rssi) = match p.properties().await? {
            Some(props) => (props.local_name, props.rssi),
            None => (None, None),
        };
        let is_nx = name
            .as_deref()
            .map(|n| n.to_lowercase().contains(DEFAULT_NAME))
            .unwrap_or(false);
        out.push(ScannedDevice {
            address: device_address(&p),
            name,
            rssi,
            is_nx,
        });
    }
    // Nx trackers first, then strongest signal first.
    out.sort_by(|a, b| b.is_nx.cmp(&a.is_nx).then(b.rssi.cmp(&a.rssi)));
    Ok(out)
}

/// Locate the tracker and bring up a connection with services discovered,
/// WITHOUT subscribing or writing any command. Creates a one-shot adapter; loops
/// should use [`connect_raw_on`] with a shared adapter to avoid leaking sockets.
pub async fn connect_raw(opts: &ConnectOptions) -> Result<Peripheral, NxError> {
    let adapter = first_adapter().await?;
    connect_raw_on(&adapter, opts).await
}

/// As [`connect_raw`], but reusing a caller-owned [`Adapter`] so a reconnect
/// loop opens exactly one D-Bus session for its whole lifetime. Single-shot:
/// one `connect()` attempt (loops that wait for a sleeping tracker should use
/// [`connect_waiting_on`]).
pub async fn connect_raw_on(
    adapter: &Adapter,
    opts: &ConnectOptions,
) -> Result<Peripheral, NxError> {
    if DISCOVERY_STAYS_ON {
        // One-shot use: this adapter's discovery is started once, here.
        adapter.start_scan(ScanFilter::default()).await?;
    }
    let target = scan_for_match(adapter, opts).await?;
    let name = target.properties().await?.and_then(|p| p.local_name);
    let address = device_address(&target);
    // The device may already be connected (e.g. a previous run that was killed
    // before it could disconnect, or a wake-from-sleep). Re-issuing connect in
    // that state yields a BlueZ "In Progress" error, so only connect if needed.
    if target.is_connected().await.unwrap_or(false) {
        info!(?name, %address, "tracker already connected — reusing link");
    } else {
        info!(?name, %address, "connecting to tracker");
        target.connect().await?;
    }
    target.discover_services().await?;
    Ok(target)
}

/// Scan until the tracker matching `opts` is seen (or the scan window elapses),
/// then stop scanning and return its handle (NOT connected). On Windows
/// discovery is the caller's and stays on ([`DISCOVERY_STAYS_ON`]): this only
/// looks for the tracker.
///
/// Elsewhere discovery is stopped on every return path once it has started,
/// errors included: BlueZ rejects a second discovery request from a client that
/// already owns one, so a retry on the same adapter after a failed
/// enumeration would otherwise stay stuck on "busy".
pub async fn scan_for_match(
    adapter: &Adapter,
    opts: &ConnectOptions,
) -> Result<Peripheral, NxError> {
    if !DISCOVERY_STAYS_ON {
        adapter.start_scan(ScanFilter::default()).await?;
    }
    let result = async {
        let deadline = Instant::now() + Duration::from_secs(opts.scan_secs.max(1));
        loop {
            if let Some(p) = find_match(adapter, opts).await? {
                return Ok(p);
            }
            if Instant::now() >= deadline {
                return Err(match &opts.address {
                    Some(a) => NxError::NotFoundAddress(a.clone()),
                    None => NxError::NotFound(opts.name_contains.clone()),
                });
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }
    .await;
    if !DISCOVERY_STAYS_ON {
        stop_scan(adapter).await;
    }
    result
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
    target.discover_services().await?;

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
/// rejected, permission denied, the device or adapter gone) is returned, so
/// the caller reports it instead of showing a sleeping tracker.
///
/// `limit` bounds the wait ([`NxError::ConnectTimeout`]): with another adapter
/// to try, a tracker this one keeps failing to reach (a stale pairing whose
/// connects abort) may be reachable there. `None` waits for as long as it
/// takes, the right thing for a sleeping tracker on the only adapter.
pub async fn wait_for_connection(
    target: &Peripheral,
    limit: Option<Duration>,
) -> Result<(), NxError> {
    let started = Instant::now();
    const POLL: Duration = Duration::from_secs(2);
    const REARM_EVERY: Duration = Duration::from_secs(60);
    const HINT_EVERY: Duration = Duration::from_secs(120);

    if let Err(e) = target.connect().await {
        if is_definitive(&e) {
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
        if let Some(limit) = limit
            && now.duration_since(started) >= limit
        {
            return Err(NxError::ConnectTimeout(limit.as_secs()));
        }
        if now.duration_since(last_rearm) >= REARM_EVERY {
            // Re-arm in case the pending connect was dropped; "In Progress" (one
            // is still pending) is expected and harmless here.
            if let Err(e) = target.connect().await {
                if is_definitive(&e) {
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

/// BlueZ / D-Bus error names of a connect that waiting will not cure.
const DEFINITIVE_CONNECT_ERRORS: [&str; 8] = [
    "org.bluez.Error.AuthenticationRejected",
    "org.bluez.Error.AuthenticationFailed",
    "org.bluez.Error.AuthenticationCanceled",
    "org.bluez.Error.NotPermitted",
    "org.bluez.Error.NotSupported",
    "org.bluez.Error.DoesNotExist",
    "org.freedesktop.DBus.Error.UnknownObject",
    "org.freedesktop.DBus.Error.AccessDenied",
];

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
            DEFINITIVE_CONNECT_ERRORS
                .iter()
                .any(|name| text.contains(name))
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

/// Whether the underlying BLE link is still up. Used to tell an idle/asleep but
/// still-connected tracker (hold the link and wait — reconnect churn is what
/// wedges this device) from a genuine disconnection (reconnect).
pub async fn is_connected(tracker: &Tracker) -> bool {
    tracker.peripheral.is_connected().await.unwrap_or(false)
}

/// Return the first peripheral matching `opts`, if currently known to the adapter.
async fn find_match(
    adapter: &Adapter,
    opts: &ConnectOptions,
) -> Result<Option<Peripheral>, NxError> {
    let wanted_name = opts.name_contains.to_lowercase();
    for p in adapter.peripherals().await? {
        if let Some(addr) = &opts.address {
            if device_address(&p).eq_ignore_ascii_case(addr) {
                return Ok(Some(p));
            }
            continue;
        }
        if let Some(name) = p.properties().await?.and_then(|pr| pr.local_name)
            && name.to_lowercase().contains(&wanted_name)
        {
            return Ok(Some(p));
        }
    }
    Ok(None)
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
            "org.freedesktop.DBus.Error.NoReply: Did not receive a reply"
        )));
    }
}
