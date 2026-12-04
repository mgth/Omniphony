//! Bluetooth LE layer: discovery, connection, start command, and the raw
//! notification stream.

pub mod uuids;

mod device;
mod stream;

pub use device::{
    Adapters, BatteryStatus, ConnectOptions, LOW_BATTERY_PCT, LinkWatch, Tracker, device_address,
    disconnect, interruptible, is_connected, log_battery, read_battery, scan_for_match, send_start,
    stop_scan, subscribe_on, unsubscribe, wait_for_connection,
};
pub use stream::{Frame, frames};
