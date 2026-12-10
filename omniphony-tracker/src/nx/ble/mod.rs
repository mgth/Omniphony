//! Bluetooth LE layer: discovery, connection, start command, and the raw
//! notification stream.

pub mod uuids;

mod device;
mod discovery;
mod link;
mod release;
mod stream;

pub use device::{
    Adapters, BatteryStatus, ConnectOptions, Held, LOW_BATTERY_PCT, Tracker, device_address,
    interruptible, log_battery, prepare, read_battery, scan_for_match, send_start, subscribe,
    unsubscribe, wait_for_connection,
};
pub use discovery::Discovery;
pub use link::{DeviceLink, LinkState};
pub use release::{Release, Releases};
pub use stream::{Frame, frames};
