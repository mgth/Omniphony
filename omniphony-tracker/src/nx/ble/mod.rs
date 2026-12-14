//! Bluetooth LE layer: discovery, connection, start command, and the raw
//! notification stream.
//!
//! What depends on the platform's Bluetooth stack is its backend's
//! ([`backend`]): the adapters, discovery, a device's link and whose it is,
//! the notification registration. One backend is compiled per target, so
//! there is no trait: each offers the same items under the same names, and
//! the session loop ([`crate::nx`]) and the rest of this module are written
//! against those alone. What a backend offers:
//!
//! - `DeviceAddress` (`FromStr`, `Display`, `names(&Peripheral)`): what
//!   `--nx-address` takes, and `device_address(&Peripheral)`, as it is shown
//!   (the MAC address, or on macOS the identifier the system gives it).
//! - `Adapters`: `open`, `current` (the btleplug `Adapter` scanned now),
//!   `current_name`, `advance`, `replace_if_gone`, and `handoff_due`, which
//!   resolves once a pending connection should be given up for a new scan.
//! - `Discovery`: `open`, `Clone`, and `stop(adapter)`, which
//!   [`Releases`] asks again while it fails.
//! - `scan_for_match`, `wait_for_connection` (to a [`Held`] link),
//!   `discover` (the services, once all are there) and `subscribe` (a
//!   registration held until it is dropped).
//! - `DeviceLink`, one device's link followed from before it is looked at:
//!   `open` (on the adapter it was found on), `state`, `changes` (a watch
//!   of its [`LinkState`]), `sync` (the state once every earlier change is
//!   seen), `disconnect`, and `frames` (the notification stream and the
//!   answer that it is taken).
//! - `LinkState`: `connected`, `pending` (a request of this process still
//!   being carried out), `gone` (the watch is over), `generation` (how many
//!   times the link came up), `ours` (the generation a request of this
//!   process brought up), `holds(generation)` and `ours_up()`. The session
//!   loop only ever disconnects a link that is `ours_up()` or `pending`: a
//!   backend whose links cannot be another client's says so there.

pub mod uuids;

#[cfg(target_os = "linux")]
#[path = "bluez/mod.rs"]
mod backend;
#[cfg(windows)]
#[path = "winrt/mod.rs"]
mod backend;
#[cfg(target_os = "macos")]
#[path = "corebluetooth/mod.rs"]
mod backend;

/// The MAC address, where the platform shows it (not CoreBluetooth).
#[cfg(not(target_os = "macos"))]
mod address;

mod release;
mod select;
mod stream;
mod tracker;

pub use backend::{
    Adapters, DeviceLink, Discovery, LinkState, device_address, scan_for_match, subscribe,
    wait_for_connection,
};
pub use release::{Release, Releases};
pub use stream::{Frame, frames};
pub use tracker::{
    BatteryStatus, ConnectOptions, Held, LOW_BATTERY_PCT, interruptible, log_battery, prepare,
    read_battery, send_start,
};
