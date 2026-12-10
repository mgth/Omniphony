//! Bluetooth LE layer: discovery, connection, start command, and the raw
//! notification stream.

pub mod uuids;

mod device;
mod link;
mod stream;

pub use device::{
    Adapters, BatteryStatus, ConnectOptions, Held, LOW_BATTERY_PCT, Tracker, device_address,
    interruptible, log_battery, read_battery, scan_for_match, send_start, stop_scan, subscribe_on,
    unsubscribe, wait_for_connection,
};
pub use link::{DeviceLink, LinkState};
pub use stream::{Frame, frames};
