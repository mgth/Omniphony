//! What `--nx-address` takes where the platform shows a device's MAC
//! address (BlueZ, WinRT), and how a device is shown.

use btleplug::api::Peripheral as _;
use btleplug::platform::Peripheral;

use crate::nx::error::NxError;

/// The device's MAC address, as `--nx-address` takes it.
pub fn device_address(p: &Peripheral) -> String {
    p.address().to_string()
}

/// A device named by `--nx-address`, parsed once so that every way of writing
/// it names the same tracker (`AA:BB:CC:DD:EE:FF`, `aabbccddeeff`). Compared
/// with the peripherals as an identifier, never as text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceAddress(btleplug::api::BDAddr);

/// What `--nx-address` takes, for the error that refuses it.
const ADDRESS_FORM: &str = "a MAC address such as AA:BB:CC:DD:EE:FF";

impl std::str::FromStr for DeviceAddress {
    type Err = NxError;

    fn from_str(s: &str) -> Result<Self, NxError> {
        let invalid = || NxError::InvalidAddress(s.to_owned(), ADDRESS_FORM);
        let s = s.trim();
        // Hex digits and separators only, checked first: btleplug's MAC
        // parser cuts the text at byte offsets (a multibyte character there
        // panics) and lets a sign through in front of each byte.
        let allowed = |c: char| c.is_ascii_hexdigit() || c == ':' || c == '-';
        if !s.chars().all(allowed) {
            return Err(invalid());
        }
        // Six bytes of two digits, with colons or without.
        let bytes: Vec<&str> = if s.contains(':') {
            s.split(':').collect()
        } else {
            vec![s]
        };
        let two_digits = |b: &&str| b.len() == 2 && b.bytes().all(|c| c.is_ascii_hexdigit());
        let well_formed = match bytes.as_slice() {
            [compact] => compact.len() == 12 && compact.bytes().all(|c| c.is_ascii_hexdigit()),
            bytes => bytes.len() == 6 && bytes.iter().all(two_digits),
        };
        if !well_formed {
            return Err(invalid());
        }
        s.parse().map(Self).map_err(|_| invalid())
    }
}

impl std::fmt::Display for DeviceAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl DeviceAddress {
    /// Whether `p` is the device this names.
    pub fn names(&self, p: &Peripheral) -> bool {
        p.address() == self.0
    }

    /// The identifier of the device this names, made without having heard
    /// it (under WinRT, the address itself).
    #[cfg(windows)]
    pub fn peripheral_id(&self) -> btleplug::platform::PeripheralId {
        self.0.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every way of writing one device names the same one; anything else is
    /// refused rather than never found.
    #[test]
    fn an_address_is_one_device_however_it_is_written() {
        let (canonical, others, foreign): (_, &[&str], _) = (
            "AA:BB:CC:DD:EE:01",
            &[
                "aa:bb:cc:dd:ee:01",
                "AABBCCDDEE01",
                "aabbccddee01",
                " AA:BB:CC:DD:EE:01 ",
            ],
            "6f1c2a3b-4d5e-4f60-8172-8394a5b6c7d8",
        );
        let address: DeviceAddress = canonical.parse().unwrap();
        for other in others {
            assert_eq!(other.parse::<DeviceAddress>().unwrap(), address, "{other}");
        }
        for wrong in [
            foreign,
            "not an address",
            "",
            "AA:BB:CC:DD:EE",
            // Twelve bytes, a multibyte character across a byte boundary.
            "a€aaaaaaaa",
            "+a+b+c+d+e+f",
            "+a:+b:+c:+d:+e:+f",
            "a:b:c:d:e:f",
            "0aa:bb:cc:dd:ee:ff",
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
