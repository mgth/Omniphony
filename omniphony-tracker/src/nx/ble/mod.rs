//! Bluetooth LE layer: discovery, connection, start command, and the raw
//! notification stream.

pub mod gatt;
pub mod uuids;

mod device;
mod stream;

pub use device::{
    Adapters, BatteryStatus, ConnectOptions, LOW_BATTERY_PCT, ScannedDevice, Tracker, connect_raw,
    device_address, disconnect, interruptible, is_connected, link_up, log_battery, read_battery,
    scan, scan_for_match, send_start, stop_scan, subscribe_on, unsubscribe, wait_for_connection,
};
pub use stream::{Frame, frames};
