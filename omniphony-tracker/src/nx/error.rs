//! Typed errors for the BLE layer. The callers use `anyhow` and convert these
//! transparently.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum NxError {
    #[error("no Bluetooth adapter found (is the adapter powered on?)")]
    NoAdapter,

    #[error(
        "no tracker found with a name containing {0:?} — pass --nx-address with the MAC address `bluetoothctl devices` shows"
    )]
    NotFound(String),

    #[error("{0:?} is not a tracker address: --nx-address takes {1}")]
    InvalidAddress(String, &'static str),

    #[error("no device found at address {0} — check the MAC and that it is advertising")]
    NotFoundAddress(String),

    #[error("characteristic {0} not found on the device (wrong device, or not yet paired?)")]
    MissingCharacteristic(&'static str),

    #[error("the tracker did not connect within {0} s")]
    ConnectTimeout(u64),

    #[error("the tracker's services were not resolved within {0} s")]
    ServicesTimeout(u64),

    #[error("reading the device's state from BlueZ failed: {0}")]
    Bus(String),

    #[error("the Bluetooth adapter was removed")]
    AdapterGone,

    #[error("the Bluetooth adapter {0} is powered off — not scanned")]
    AdapterOff(String),

    #[error("interrupted")]
    Interrupted,

    #[error("writing the output failed: {0}")]
    Output(#[from] std::io::Error),

    #[error("bluetooth error: {0}")]
    Bt(#[from] btleplug::Error),
}
