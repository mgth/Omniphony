//! Offline trial of one aligned IAMF unit per period. The Pd byte convention
//! lives only in this example. See docs/iamf-hdmi.md before using the output.
use spdif::iamf::{
    IamfSequence,
    hdmi::{Mode, PREAMBLE_BYTES, read_preamble},
};
use std::io::{BufWriter, Write};

const EXTENSION: usize = 4; // Pe + Pf
const COPY_EVERY: usize = 50; // one second at 20 ms per unit

fn write_period(
    period: &mut [u8],
    mode: Mode,
    descriptors: &[u8],
    unit: &[u8],
) -> Result<(), &'static str> {
    let len = descriptors
        .len()
        .checked_add(unit.len())
        .ok_or("length overflow")?;
    if period.len() != mode.period_bytes() || unit.is_empty() || len > mode.capacity() {
        return Err("invalid unit or period size");
    }
    // Even the largest allowed payload plus the extension fits u16.
    let pd = (len + EXTENSION) as u16;
    period[..PREAMBLE_BYTES].copy_from_slice(&mode.preamble(pd));
    let payload = &mut period[PREAMBLE_BYTES..];
    payload[..descriptors.len()].copy_from_slice(descriptors);
    payload[descriptors.len()..len].copy_from_slice(unit);
    payload[len..].fill(0);
    Ok(())
}

fn read_period(period: &[u8]) -> Option<(Mode, &[u8])> {
    let (mode, pd) = read_preamble(period)?;
    let len = usize::from(pd).checked_sub(EXTENSION)?;
    if period.len() != mode.period_bytes() || len == 0 || len > mode.capacity() {
        return None;
    }
    let (data, stuffing) = period[PREAMBLE_BYTES..].split_at(len);
    stuffing.iter().all(|&b| b == 0).then_some((mode, data))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let usage = "usage: iamf_hdmi INPUT.iamf [NEW.trial]";
    let input = args.next().ok_or(usage)?;
    let output = args.next();
    if args.next().is_some() {
        return Err(usage.into());
    }
    let sequence = IamfSequence::parse(&std::fs::read(input)?)?;
    let mode = Mode::for_sequence(&sequence)?;
    let mut file = output
        .map(std::fs::File::create_new)
        .transpose()?
        .map(BufWriter::new);
    let copy = sequence.redundant_descriptors();
    let mut period = vec![0; mode.period_bytes()];
    let mut peak = 0;
    for (index, unit) in sequence.units.iter().enumerate() {
        let prefix: &[u8] = if index == 0 {
            &sequence.descriptors
        } else if index % COPY_EVERY == 0 {
            &copy
        } else {
            &[]
        };
        write_period(&mut period, mode, prefix, unit)?;
        let (actual, data) = read_period(&period).ok_or("invalid trial period")?;
        if actual != mode || data.strip_prefix(prefix) != Some(unit.as_slice()) {
            return Err("period did not round trip".into());
        }
        peak = peak.max(data.len());
        if let Some(writer) = &mut file {
            writer.write_all(&period)?;
        }
    }
    if let Some(writer) = file {
        writer.into_inner()?;
    }
    println!(
        "Trial only (Pe=3, Pd in bytes). {mode:?}, {} units verified, {} bytes/period, peak {peak}/{} bytes, {} descriptor bytes",
        sequence.units.len(),
        period.len(),
        mode.capacity(),
        copy.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trial_byte_count_excludes_padding_and_includes_extension() {
        let mut period = vec![0xff; Mode::Normal.period_bytes()];
        let data = [0x30, 1, 0x55];
        write_period(&mut period, Mode::Normal, &[], &data).unwrap();
        assert_eq!(
            &period[..16],
            &[
                0x72, 0xf8, 0x1f, 0x4e, 31, 0, 7, 0, 3, 0, 0, 0, 0x30, 1, 0x55, 0
            ]
        );
        assert_eq!(read_period(&period), Some((Mode::Normal, &data[..])));
        assert!(read_period(&period[..period.len() - 1]).is_none());
        for pd in [0u16, 3, 4, 6, 3825, u16::MAX] {
            period[6..8].copy_from_slice(&pd.to_le_bytes());
            assert!(read_period(&period).is_none());
        }
    }

    #[test]
    fn largest_period_preserves_spacing_and_rejects_overflow() {
        let mode = Mode::Hbr16;
        let mut period = vec![0xff; mode.period_bytes()];
        let unit = vec![1; mode.capacity() - 1];
        write_period(&mut period, mode, &[2], &unit).unwrap();
        let (_, payload) = read_period(&period).unwrap();
        assert_eq!(payload[0], 2);
        assert_eq!(&payload[1..], &unit);
        assert_eq!(&period[period.len() - 8..], &[0; 8]);
        assert!(write_period(&mut period, mode, &[2, 2], &unit).is_err());
    }
}
