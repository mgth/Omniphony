//! The WinRT backend (Windows), through btleplug.
//!
//! Windows shares a device's link between the applications that use it, and
//! counts them: this process's connection is a reference of its own, and
//! closing it (btleplug's `disconnect`) drops that reference alone. Another
//! application's link is never this process's to take down, so none of the
//! BlueZ backend's proof of ownership is needed here: every link this
//! process holds is one it made ([`LinkState::ours`]), and releasing it is
//! always safe.
//!
//! What has to be released is the reference itself, link up or not: while
//! this process holds the device, with a characteristic subscribed, Windows
//! brings the link back whenever the tracker advertises. A link lost is
//! therefore still `pending` here until it is released
//! ([`LinkState::pending`]).

mod device;
mod link;

pub use super::address::{DeviceAddress, device_address};
pub use device::{Adapters, Discovery, discover, scan_for_match, subscribe, wait_for_connection};
pub use link::{DeviceLink, LinkState};
