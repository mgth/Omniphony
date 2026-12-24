//! Typed errors for the BLE layer. The callers use `anyhow` and convert these
//! transparently.

use thiserror::Error;

/// What `--nx-address` takes on this platform.
#[cfg(not(target_os = "macos"))]
const ADDRESS_KIND: &str = "MAC address";
/// CoreBluetooth shows no device's MAC address: the identifier it gives the
/// tracker, which is this Mac's own.
#[cfg(target_os = "macos")]
const ADDRESS_KIND: &str = "identifier (a UUID this Mac gives it)";

/// Where the user finds what `--nx-address` takes.
#[cfg(target_os = "linux")]
const ADDRESS_SOURCE: &str = "as `bluetoothctl devices` shows it";
#[cfg(windows)]
const ADDRESS_SOURCE: &str = "as the helper logs it once it finds the tracker by name (or Windows shows it in Device Manager)";
#[cfg(target_os = "macos")]
const ADDRESS_SOURCE: &str = "as the helper logs it once it finds the tracker by name";

#[derive(Debug, Error)]
pub enum NxError {
    #[error("no Bluetooth adapter found (is the adapter powered on?)")]
    NoAdapter,

    #[error(
        "no tracker found with a name containing {0:?} — pass --nx-address with its {kind}, {hint}",
        kind = ADDRESS_KIND,
        hint = ADDRESS_SOURCE
    )]
    NotFound(String),

    #[error("{0:?} is not a tracker address: --nx-address takes {1}")]
    InvalidAddress(String, &'static str),

    #[error(
        "no device found at address {0} — check the {kind} and that the tracker is advertising",
        kind = ADDRESS_KIND
    )]
    NotFoundAddress(String),

    #[error("characteristic {0} not found on the device (wrong device, or not yet paired?)")]
    MissingCharacteristic(&'static str),

    #[error("the tracker did not connect within {0} s")]
    ConnectTimeout(u64),

    #[error("the tracker's services were not resolved within {0} s")]
    ServicesTimeout(u64),

    #[error("reading the device's state from BlueZ failed: {0}")]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Bus(String),

    /// Only BlueZ lists adapters that come and go.
    #[error("the Bluetooth adapter was removed")]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    AdapterGone,

    #[error("the Bluetooth adapter {0} is powered off — not scanned")]
    AdapterOff(String),

    /// Only CoreBluetooth says it cannot be used otherwise than switched off
    /// (no radio, being reset, the system's prompt still unanswered). A
    /// refusal is [`NxError::NotAllowed`].
    #[error(
        "the Bluetooth radio {0} cannot be used — not scanned (no radio, being reset, or the system still waits for an answer to whether the helper may use Bluetooth)"
    )]
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    AdapterUnavailable(String),

    /// Only macOS asks whether an application may use Bluetooth.
    #[error(
        "Bluetooth is not allowed for this helper — allow the application that starts it (the terminal, or the engine's host) in System Settings → Privacy & Security → Bluetooth, then start it again"
    )]
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    NotAllowed,

    #[error("interrupted")]
    Interrupted,

    #[error("writing the output failed: {0}")]
    Output(#[from] std::io::Error),

    #[error("bluetooth error: {0}")]
    Bt(#[from] btleplug::Error),
}
