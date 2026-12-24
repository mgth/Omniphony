//! Reading a WAV file: the object test's clips and the output correction's
//! filters. Never on the audio thread.
//!
//! The reader is deliberately small — canonical RIFF/WAVE, PCM and IEEE float,
//! including `WAVE_FORMAT_EXTENSIBLE`. That is what a test signal or a
//! correction filter arrives as. A compressed or exotic file is refused with a
//! message rather than half-read: both callers need the file's exact samples,
//! so one that cannot be read exactly should not be guessed at.

/// A decoded WAV file: interleaved samples in [−1, 1].
pub(crate) struct Wav {
    pub(crate) samples: Vec<f32>,
    pub(crate) channels: u16,
    pub(crate) sample_rate: u32,
}

fn u16le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn finite_or_silence(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

pub(crate) fn parse_wav(b: &[u8]) -> Result<Wav, String> {
    if b.len() < 12 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".to_string());
    }
    let mut pos = 12usize;
    let mut fmt: Option<(u16, u16, u32, u16)> = None; // (tag, channels, rate, bits)
    let mut data: Option<&[u8]> = None;
    while pos + 8 <= b.len() {
        let id = &b[pos..pos + 4];
        let size = u32le(b, pos + 4) as usize;
        let body_at = pos + 8;
        let body_end = body_at.saturating_add(size).min(b.len());
        if id == b"fmt " && body_end - body_at >= 16 {
            let f = &b[body_at..body_end];
            let mut tag = u16le(f, 0);
            let channels = u16le(f, 2);
            let rate = u32le(f, 4);
            let bits = u16le(f, 14);
            // WAVE_FORMAT_EXTENSIBLE hides the real format in the sub-format
            // GUID, whose first two little-endian bytes are the effective tag.
            if tag == 0xFFFE && f.len() >= 26 {
                tag = u16le(f, 24);
            }
            fmt = Some((tag, channels, rate, bits));
        } else if id == b"data" {
            data = Some(&b[body_at..body_end]);
        }
        // Chunks are word-aligned: an odd size is followed by a pad byte.
        pos = body_at + size + (size & 1);
    }
    let (tag, channels, sample_rate, bits) = fmt.ok_or("no fmt chunk")?;
    let data = data.ok_or("no data chunk")?;
    if channels == 0 || sample_rate == 0 {
        return Err("fmt chunk declares no channels or no sample rate".to_string());
    }
    let samples = match (tag, bits) {
        (1, 8) => data.iter().map(|&v| (v as f32 - 128.0) / 128.0).collect(),
        (1, 16) => data
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32_768.0)
            .collect(),
        (1, 24) => data
            .chunks_exact(3)
            .map(|c| {
                // Sign-extend by putting the three bytes in the top of an i32.
                let v = i32::from_le_bytes([0, c[0], c[1], c[2]]);
                v as f32 / 2_147_483_648.0
            })
            .collect(),
        (1, 32) => data
            .chunks_exact(4)
            .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f32 / 2_147_483_648.0)
            .collect(),
        // A float file can hold NaN or infinities; they read as silence; else
        // one would survive the peak normalisation (f32::max skips NaN) and
        // reach the render, or an infinite peak would zero the whole clip.
        (3, 32) => data
            .chunks_exact(4)
            .map(|c| finite_or_silence(f32::from_le_bytes([c[0], c[1], c[2], c[3]])))
            .collect(),
        (3, 64) => data
            .chunks_exact(8)
            .map(|c| {
                finite_or_silence(f64::from_le_bytes([
                    c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7],
                ]) as f32)
            })
            .collect(),
        _ => {
            return Err(format!(
                "unsupported WAVE format (tag {tag}, {bits}-bit) — PCM 8/16/24/32 \
                 and float 32/64 only"
            ));
        }
    };
    Ok(Wav {
        samples,
        channels,
        sample_rate,
    })
}

/// WAV files built in memory, for the tests of this module and its callers.
#[cfg(test)]
pub(crate) mod test_files {
    /// A WAV of `chunks` (id, body) after the RIFF/WAVE header, each padded to
    /// an even size as the format requires.
    pub(crate) fn riff(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut body = b"WAVE".to_vec();
        for (id, data) in chunks {
            body.extend_from_slice(*id);
            body.extend_from_slice(&(data.len() as u32).to_le_bytes());
            body.extend_from_slice(data);
            if data.len() % 2 == 1 {
                body.push(0);
            }
        }
        let mut b = b"RIFF".to_vec();
        b.extend_from_slice(&(body.len() as u32).to_le_bytes());
        b.extend_from_slice(&body);
        b
    }

    /// A 16-byte `fmt ` body.
    pub(crate) fn fmt(tag: u16, channels: u16, rate: u32, bits: u16) -> Vec<u8> {
        let align = channels * bits / 8;
        let mut f = Vec::new();
        f.extend_from_slice(&tag.to_le_bytes());
        f.extend_from_slice(&channels.to_le_bytes());
        f.extend_from_slice(&rate.to_le_bytes());
        f.extend_from_slice(&(rate * align as u32).to_le_bytes());
        f.extend_from_slice(&align.to_le_bytes());
        f.extend_from_slice(&bits.to_le_bytes());
        f
    }
}

#[cfg(test)]
mod tests {
    use super::test_files::{fmt, riff};
    use super::*;

    /// Build a canonical 16-bit PCM WAV in memory.
    fn wav16(channels: u16, rate: u32, frames: &[Vec<i16>]) -> Vec<u8> {
        let mut data = Vec::new();
        for f in frames {
            for s in f {
                data.extend_from_slice(&s.to_le_bytes());
            }
        }
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36u32 + data.len() as u32).to_le_bytes());
        b.extend_from_slice(b"WAVE");
        b.extend_from_slice(b"fmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes()); // PCM
        b.extend_from_slice(&channels.to_le_bytes());
        b.extend_from_slice(&rate.to_le_bytes());
        b.extend_from_slice(&(rate * channels as u32 * 2).to_le_bytes());
        b.extend_from_slice(&(channels * 2).to_le_bytes());
        b.extend_from_slice(&16u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&(data.len() as u32).to_le_bytes());
        b.extend_from_slice(&data);
        b
    }

    #[test]
    fn reads_a_canonical_16_bit_file() {
        let bytes = wav16(2, 48_000, &[vec![16_384, -16_384], vec![8_192, -8_192]]);
        let w = parse_wav(&bytes).expect("parse");
        assert_eq!(w.channels, 2);
        assert_eq!(w.sample_rate, 48_000);
        assert_eq!(w.samples.len(), 4);
        assert!((w.samples[0] - 0.5).abs() < 1e-3);
    }

    #[test]
    fn a_file_that_is_not_a_wav_is_refused_rather_than_guessed_at() {
        assert!(parse_wav(b"not a wav at all").is_err());
    }

    fn error_of(bytes: &[u8]) -> String {
        match parse_wav(bytes) {
            Ok(_) => panic!("the file was accepted"),
            Err(e) => e,
        }
    }

    #[test]
    fn a_malformed_header_is_refused_with_its_reason() {
        let pcm = vec![0u8; 8];
        assert!(error_of(&riff(&[(b"data", pcm.clone())])).contains("no fmt chunk"));
        assert!(error_of(&riff(&[(b"fmt ", fmt(1, 1, 48_000, 16))])).contains("no data chunk"));
        let zero_channels = riff(&[(b"fmt ", fmt(1, 0, 48_000, 16)), (b"data", pcm.clone())]);
        assert!(error_of(&zero_channels).contains("no channels or no sample rate"));
        let zero_rate = riff(&[(b"fmt ", fmt(1, 1, 0, 16)), (b"data", pcm.clone())]);
        assert!(error_of(&zero_rate).contains("no channels or no sample rate"));
        for (tag, bits) in [(1, 12), (3, 16), (2, 16), (0x55, 0)] {
            let file = riff(&[(b"fmt ", fmt(tag, 1, 48_000, bits)), (b"data", pcm.clone())]);
            assert!(
                error_of(&file).contains("unsupported WAVE format"),
                "tag {tag}, {bits}-bit"
            );
        }
        // A fmt chunk too short to hold a format is no fmt chunk at all.
        let short = riff(&[(b"fmt ", vec![1, 0, 1, 0]), (b"data", pcm)]);
        assert!(error_of(&short).contains("no fmt chunk"));
    }

    #[test]
    fn odd_chunks_are_skipped_with_their_pad_byte() {
        let pcm: Vec<u8> = [16_384i16, -16_384]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let file = riff(&[
            (b"LIST", vec![7; 5]),
            (b"fmt ", fmt(1, 1, 48_000, 16)),
            (b"data", pcm),
        ]);
        let w = parse_wav(&file).expect("parse");
        assert_eq!(w.samples.len(), 2);
        assert!((w.samples[0] - 0.5).abs() < 1e-3 && (w.samples[1] + 0.5).abs() < 1e-3);
    }

    #[test]
    fn a_data_chunk_longer_than_the_file_reads_what_is_there() {
        let mut file = riff(&[
            (b"fmt ", fmt(1, 1, 48_000, 16)),
            (b"data", vec![0, 64, 0, 64]),
        ]);
        // Claim far more data than follows, as a truncated download would.
        let at = file.len() - 4 - 4;
        file[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        let w = parse_wav(&file).expect("parse");
        assert_eq!(w.samples.len(), 2);
        // A trailing partial sample is dropped, not read past the end.
        file.push(0x40);
        assert_eq!(parse_wav(&file).expect("parse").samples.len(), 2);
    }

    /// Every accepted sample format, to the bit. Integers: both ends of the
    /// range and the smallest negative step. Floats: a value binary cannot
    /// hold exactly, negative zero and one above full scale.
    #[test]
    fn each_sample_format_converts_exactly() {
        let read = |tag: u16, bits: u16, data: Vec<u8>| -> Vec<u32> {
            let file = riff(&[(b"fmt ", fmt(tag, 1, 48_000, bits)), (b"data", data)]);
            let wav = parse_wav(&file).expect("parse");
            wav.samples.iter().map(|s| s.to_bits()).collect()
        };
        let bits = |v: &[f32]| -> Vec<u32> { v.iter().map(|s| s.to_bits()).collect() };

        assert_eq!(
            read(1, 8, vec![0, 127, 128, 255]),
            bits(&[-1.0, -1.0 / 128.0, 0.0, 127.0 / 128.0])
        );
        let pcm16 = [i16::MIN, -1, i16::MAX];
        assert_eq!(
            read(1, 16, pcm16.iter().flat_map(|v| v.to_le_bytes()).collect()),
            bits(&[-1.0, -1.0 / 32_768.0, 32_767.0 / 32_768.0])
        );
        let pcm24 = [-8_388_608i32, -1, 8_388_607];
        assert_eq!(
            read(
                1,
                24,
                pcm24
                    .iter()
                    .flat_map(|v| v.to_le_bytes()[..3].to_vec())
                    .collect()
            ),
            bits(&[-1.0, -1.0 / 8_388_608.0, 8_388_607.0 / 8_388_608.0])
        );
        // The last value has more bits than an f32 holds and rounds to 1.0.
        let pcm32 = [i32::MIN, -1, i32::MAX];
        assert_eq!(
            read(1, 32, pcm32.iter().flat_map(|v| v.to_le_bytes()).collect()),
            bits(&[-1.0, -1.0 / 2_147_483_648.0, 1.0])
        );
        let float32 = [0.1f32, -0.0, 1.5];
        assert_eq!(
            read(
                3,
                32,
                float32.iter().flat_map(|v| v.to_le_bytes()).collect()
            ),
            bits(&float32)
        );
        let float64 = [0.1f64, -0.0, 1.5];
        assert_eq!(
            read(
                3,
                64,
                float64.iter().flat_map(|v| v.to_le_bytes()).collect()
            ),
            bits(&float32)
        );
    }
}
