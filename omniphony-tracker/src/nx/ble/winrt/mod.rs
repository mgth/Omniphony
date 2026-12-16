//! The WinRT backend (Windows), through btleplug.
//!
//! Windows shares a device's link between the applications that use it: this
//! process's connection is a reference of its own, and closing it (btleplug's
//! `disconnect`, which drops its device object) drops that reference alone.
//! Another application's link is never this process's to take down, so none
//! of the BlueZ backend's proof of ownership is needed here. btleplug only
//! follows a device's link once this process has connected to it, so every
//! link seen up here is one this process holds a reference on
//! ([`LinkState::ours`]), whoever else uses it, and releasing that reference
//! is always safe.
//!
//! What has to be released is the reference itself, link up or not: while
//! this process holds the device, with a characteristic subscribed, Windows
//! may bring the link back when the tracker advertises. A link lost is
//! therefore still `pending` here until it is released
//! ([`LinkState::pending`]).

mod device;
mod link;

pub use super::address::{DeviceAddress, device_address};
pub use device::{Adapters, Discovery, discover, scan_for_match, subscribe, wait_for_connection};
pub use link::{DeviceLink, LinkState};
