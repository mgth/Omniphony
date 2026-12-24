//! The CoreBluetooth backend (macOS), through btleplug.
//!
//! macOS shares a device's link between the applications that use it, like
//! Windows: this process's connection is its own, and cancelling it
//! (btleplug's `disconnect`) drops this process's alone. A link seen up here
//! is this process's connection, whoever else uses the device: every one is
//! this process's to release ([`LinkState::ours`]), and none of the BlueZ
//! backend's proof of ownership is needed.
//!
//! Unlike WinRT, CoreBluetooth keeps a connection request pending until the
//! device answers, with no time limit: a sleeping tracker is waited on as a
//! pending request, which has to be cancelled when it is given up
//! ([`LinkState::pending`]). An attempt that the system ends (a refusal, a
//! failed pairing) is over: the reason is reported and the tracker is looked
//! for again.
//!
//! btleplug's handle on a device does not survive its link: once the link is
//! lost or released, btleplug forgets the device, and the handle is never
//! notified again, even if it reaches the device once more through its
//! identifier ([`LinkState::gone`]). A new handle comes with a new discovery,
//! or from the system's list ([`scan_for_match`]).

mod address;
mod device;
mod link;

pub use address::{DeviceAddress, device_address};
pub use device::{Adapters, Discovery, discover, scan_for_match, subscribe, wait_for_connection};
pub use link::{DeviceLink, LinkState};
