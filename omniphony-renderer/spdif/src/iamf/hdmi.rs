//! AOMedia IAMF over HDMI v1.0.0, §§1.2, 2.2 and 3.3.
//! This is an explicit, aligned preamble codec. No live dispatch or guessing
//! the unit of Pd. See docs/iamf-hdmi.md for the two open wire questions.

use super::{IamfSequence, OBU_CODEC_CONFIG, obus};
use crate::SYNC_BYTES;

/// Pa through Pf, each a 16-bit word.
pub const PREAMBLE_BYTES: usize = 12;
const SPACING_BYTES: usize = 8;
const IAMF_PE: u16 = 3;

/// Table 1, bitstream number zero. Only the listed combinations are valid.
/// The values are Pc, including the extended-type escape and the mode bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum Mode {
    Normal = 0x001f,
    Hbr2 = 0x011f,
    Hbr4 = 0x051f,
    Hbr8 = 0x091f,
    Hbr16 = 0x0d1f,
}

impl Mode {
    const ALL: [Self; 5] = [
        Self::Normal,
        Self::Hbr2,
        Self::Hbr4,
        Self::Hbr8,
        Self::Hbr16,
    ];

    /// IEC 60958 frames in 20 ms, independent of physical channel packing.
    pub const fn period_frames(self) -> usize {
        match self {
            Self::Normal => 960,
            Self::Hbr2 => 1920,
            Self::Hbr4 => 3840,
            Self::Hbr8 => 7680,
            Self::Hbr16 => 15360,
        }
    }

    pub const fn period_bytes(self) -> usize {
        self.period_frames() * 4
    }

    /// Table 3. The four words of spacing stay outside the payload.
    pub const fn capacity(self) -> usize {
        self.period_bytes() - PREAMBLE_BYTES - SPACING_BYTES
    }

    /// Smallest fixed mode for one complete unit per period, including any
    /// descriptors carried with that unit. No overlap between periods.
    pub fn for_peak(bytes: usize) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|mode| bytes > 0 && bytes <= mode.capacity())
    }

    /// Offline sizing for a parsed sequence. Allow a seek to any unit, so
    /// even the largest unit must fit together with its descriptors.
    /// This checks the transport constraints, not IAMF decoder conformance.
    pub fn for_sequence(sequence: &IamfSequence) -> Result<Self, &'static str> {
        let mut found = false;
        for obu in obus(&sequence.descriptors).map_err(|_| "malformed descriptors")? {
            if obu.obu_type == OBU_CODEC_CONFIG {
                let timing = obu
                    .codec_timing(&sequence.descriptors)
                    .map_err(|_| "malformed codec config")?;
                if timing.sample_rate != Some(48_000) || timing.samples != 960 {
                    return Err("every codec config must specify 960 samples at a known 48000 Hz");
                }
                found = true;
            }
        }
        if !found {
            return Err("no codec config");
        }
        let max_unit = sequence
            .units
            .iter()
            .map(Vec::len)
            .max()
            .ok_or("no temporal units")?;
        max_unit
            .checked_add(sequence.descriptors.len())
            .and_then(Self::for_peak)
            .ok_or("temporal unit with descriptors exceeds HBR x16 capacity")
    }

    /// Encode the six words in little-endian carrier order. Pd is the raw
    /// length code, including Pe and Pf in the caller's length unit.
    pub fn preamble(self, pd: u16) -> [u8; PREAMBLE_BYTES] {
        let mut bytes = [0; PREAMBLE_BYTES];
        bytes[..4].copy_from_slice(&SYNC_BYTES);
        bytes[4..6].copy_from_slice(&(self as u16).to_le_bytes());
        bytes[6..8].copy_from_slice(&pd.to_le_bytes());
        bytes[8..10].copy_from_slice(&IAMF_PE.to_le_bytes());
        bytes
    }
}

/// Read the mode and raw Pd at an aligned Pa. Accept only Table 1's Pe=3,
/// including HBR. Never classify another extended type as private IAMF.
/// The caller must validate Pd and the available payload before use.
pub fn read_preamble(bytes: &[u8]) -> Option<(Mode, u16)> {
    let header = bytes.first_chunk::<PREAMBLE_BYTES>()?;
    let pc = u16::from_le_bytes([header[4], header[5]]);
    let mode = Mode::ALL.into_iter().find(|&m| m as u16 == pc)?;
    let pd = u16::from_le_bytes([header[6], header[7]]);
    (*header == mode.preamble(pd)).then_some((mode, pd))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_one_and_three() {
        for (mode, pc_high, frames, bytes) in [
            (Mode::Normal, 0, 960, 3820),
            (Mode::Hbr2, 1, 1920, 7660),
            (Mode::Hbr4, 5, 3840, 15340),
            (Mode::Hbr8, 9, 7680, 30700),
            (Mode::Hbr16, 13, 15360, 61420),
        ] {
            let header = [0x72, 0xf8, 0x1f, 0x4e, 31, pc_high, 0x34, 0x12, 3, 0, 0, 0];
            assert_eq!(mode.preamble(0x1234), header);
            assert_eq!(read_preamble(&header), Some((mode, 0x1234)));
            assert_eq!(mode.period_frames(), frames);
            assert_eq!(mode.capacity(), bytes);
            assert_eq!(Mode::for_peak(bytes), Some(mode));
            assert_ne!(Mode::for_peak(bytes + 1), Some(mode));
        }
        assert_eq!(Mode::for_peak(0), None);
        assert_eq!(Mode::for_peak(3821), Some(Mode::Hbr2));
        assert_eq!(Mode::for_peak(61421), None);
        assert_eq!(Mode::for_peak(usize::MAX), None);
    }

    #[test]
    fn only_a_complete_unambiguous_header_is_recognised() {
        let good = Mode::Hbr2.preamble(100);
        for n in 0..PREAMBLE_BYTES {
            assert_eq!(read_preamble(&good[..n]), None);
        }
        for (offset, value) in [
            (0, 0),
            (3, 0),
            (4, 0x1d),
            (4, 0x3f),
            (4, 0x9f),
            (5, 2),
            (5, 4),
            (5, 0x11),
            (5, 0x21),
            (8, 1),
            (9, 1),
            (10, 1),
            (11, 1),
        ] {
            let mut bad = good;
            bad[offset] = value;
            assert_eq!(read_preamble(&bad), None);
        }
    }
}
