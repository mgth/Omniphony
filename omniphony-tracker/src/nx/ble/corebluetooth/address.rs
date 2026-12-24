//! What `--nx-address` takes under CoreBluetooth, and how a device is shown.
//! macOS shows no device's MAC address (btleplug's `address()` is all zeros
//! for every one): a device is known by the identifier the system gives it,
//! a UUID that is this Mac's own.

use btleplug::api::Peripheral as _;
use btleplug::platform::{Peripheral, PeripheralId};

use crate::nx::error::NxError;

/// The identifier the system gives the device, as `--nx-address` takes it.
pub fn device_address(p: &Peripheral) -> String {
    p.id().to_string()
}

/// A device named by `--nx-address`: the identifier, parsed once so that
/// every way of writing it names the same tracker (hyphens or none, either
/// case). Compared with the peripherals as an identifier, never as text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceAddress(uuid::Uuid);

/// What `--nx-address` takes, for the error that refuses it.
const ADDRESS_FORM: &str = "the identifier the helper logs once it finds the tracker by name, \
     a UUID such as 6F1C2A3B-4D5E-4F60-8172-8394A5B6C7D8 (macOS shows no MAC address)";

impl std::str::FromStr for DeviceAddress {
    type Err = NxError;

    fn from_str(s: &str) -> Result<Self, NxError> {
        let invalid = || NxError::InvalidAddress(s.to_owned(), ADDRESS_FORM);
        let s = s.trim();
        // Hex digits and hyphens only: `uuid` would also take braces and a
        // `urn:uuid:` prefix, which nothing here shows.
        if !s.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            return Err(invalid());
        }
        s.parse().map(Self).map_err(|_| invalid())
    }
}

impl std::fmt::Display for DeviceAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.peripheral_id().fmt(f)
    }
}

impl DeviceAddress {
    /// Whether `p` is the device this names.
    pub fn names(&self, p: &Peripheral) -> bool {
        p.id() == self.peripheral_id()
    }

    /// The identifier of the device this names, made without having heard
    /// it: the system can be asked for it by that alone.
    pub fn peripheral_id(&self) -> PeripheralId {
        self.0.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every way of writing one device names the same one; anything else,
    /// a MAC address included, is refused rather than never found.
    #[test]
    fn an_identifier_is_one_device_however_it_is_written() {
        let canonical = "6f1c2a3b-4d5e-4f60-8172-8394a5b6c7d8";
        let address: DeviceAddress = canonical.parse().unwrap();
        for other in [
            "6F1C2A3B-4D5E-4F60-8172-8394A5B6C7D8",
            "6f1c2a3b4d5e4f6081728394a5b6c7d8",
            " 6f1c2a3b-4d5e-4f60-8172-8394a5b6c7d8 ",
        ] {
            assert_eq!(other.parse::<DeviceAddress>().unwrap(), address, "{other}");
        }
        // Shown as it is logged, and read back as the same one.
        assert_eq!(
            address.to_string().parse::<DeviceAddress>().unwrap(),
            address
        );
        for wrong in [
            "AA:BB:CC:DD:EE:01",
            "AABBCCDDEE01",
            "not an address",
            "",
            "{6f1c2a3b-4d5e-4f60-8172-8394a5b6c7d8}",
            "urn:uuid:6f1c2a3b-4d5e-4f60-8172-8394a5b6c7d8",
            "6f1c2a3b-4d5e-4f60-8172-8394a5b6c7d",
            "6f1c2a3b-4d5e-4f60-8172-8394a5b6c7d8€",
        ] {
            assert!(
                matches!(
                    wrong.parse::<DeviceAddress>(),
                    Err(NxError::InvalidAddress(..))
                ),
                "{wrong:?}"
            );
        }
    }
}
