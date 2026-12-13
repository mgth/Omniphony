//! The platform-neutral side of a tracker session: how it is looked for, the
//! characteristics it is driven through, the start command and the battery.

use btleplug::api::{CharPropFlags, Characteristic, Peripheral as _, WriteType};
use btleplug::platform::Peripheral;
use tracing::{debug, info, warn};

use super::backend::{self, DeviceAddress};
use super::uuids;
use crate::nx::error::NxError;
use crate::shutdown::Shutdown;

/// How to locate the tracker.
#[derive(Clone, Debug)]
pub struct ConnectOptions {
    /// Exact device; takes precedence over `name_contains` when set.
    pub address: Option<DeviceAddress>,
    /// Case-insensitive substring the advertised name must contain.
    pub name_contains: String,
    /// How long to look for the device before failing.
    pub scan_secs: u64,
    /// Notification rate (Hz) requested in the start command. 50 default;
    /// ~100 max.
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

/// Write type a characteristic supports (`WithResponse` when it advertises
/// `WRITE`, else `WithoutResponse`).
pub(crate) fn write_type_for(c: &Characteristic) -> WriteType {
    if c.properties.contains(CharPropFlags::WRITE) {
        WriteType::WithResponse
    } else {
        WriteType::WithoutResponse
    }
}

/// Find a characteristic by UUID on a connected peripheral.
pub(crate) fn find_char(peripheral: &Peripheral, uuid: uuid::Uuid) -> Option<Characteristic> {
    peripheral
        .characteristics()
        .into_iter()
        .find(|c| c.uuid == uuid)
}

/// On a peripheral found by [`backend::scan_for_match`] whose link is up
/// (see [`backend::wait_for_connection`]): discover its services, once the
/// backend has them all ([`backend::discover`]), and find `a015` and `a011`,
/// so that the subscription ([`backend::subscribe`]) is known before it is
/// asked for. The start command is the caller's ([`send_start`]), written
/// once it has opened the notification stream ([`super::frames`]), so frames
/// the tracker sends before acknowledging the write are not lost.
///
/// The caller drives the steps (scan, connect, subscribe, start) itself so it
/// can report each phase and abandon a pending connect on shutdown.
pub async fn prepare(target: Peripheral, name: Option<String>) -> Result<Tracker, NxError> {
    let address = backend::device_address(&target);
    backend::discover(&target).await?;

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
/// or found up. Known by the generation it came up in (see
/// [`backend::DeviceLink`]).
#[derive(Clone, Copy, Debug)]
pub struct Held {
    pub generation: u64,
    pub ours: bool,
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
