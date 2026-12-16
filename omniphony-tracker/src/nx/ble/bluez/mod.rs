//! The BlueZ backend (Linux): the system's Bluetooth service over D-Bus.
//! btleplug finds the devices and reads and writes their characteristics;
//! what it does not expose (whose a link is, discovery sessions, services
//! resolved, notifications from BlueZ alone) is read from BlueZ directly.

mod device;
mod discovery;
mod link;

pub use super::address::{DeviceAddress, device_address};
pub use device::{Adapters, discover, scan_for_match, subscribe, wait_for_connection};
pub use discovery::Discovery;
pub use link::{DeviceLink, LinkState};
