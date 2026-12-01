//! Waves Nx Head Tracker orientation decoder.
//!
//! Determined empirically from captured `a015` frames: the 10-byte payload
//! carries a **unit quaternion** as 4 little-endian `int16` in Q1.14 fixed
//! point (divide by 16384), in order `(x, y, z, w)`. The trailing 2 bytes
//! (`00 03`) are constant and ignored. Evidence: across every captured frame
//! and axis the 4-tuple norm is 1.0000 (sd 2e-5) for this reading, while every
//! other candidate (BE, float32) is noise.

use anyhow::{Result, ensure};

use crate::pose::Orientation;

/// Fixed-point divisor (Q1.14).
const Q14: f32 = 16384.0;
/// Accepted range of the decoded quaternion's norm. Real frames sit at 1.0000
/// (sd 2e-5); anything far from it (an all-zero notification, a corrupted or
/// foreign payload) is not an orientation and must not count as a sample.
const MIN_NORM: f32 = 0.5;
const MAX_NORM: f32 = 1.5;

fn read_i16le(p: &[u8], i: usize) -> f32 {
    i16::from_le_bytes([p[2 * i], p[2 * i + 1]]) as f32
}

/// Decode a raw `a015` payload: 4x `int16` LE, scale 1/16384, order `(x, y, z, w)`.
///
/// Rejects a payload whose quaternion is not close to unit norm (e.g. ten
/// zero bytes), so the caller never reports it as a received sample.
pub fn decode(payload: &[u8]) -> Result<Orientation> {
    ensure!(
        payload.len() >= 8,
        "payload too short for Nx quaternion: got {} bytes, need >= 8",
        payload.len()
    );
    let x = read_i16le(payload, 0) / Q14;
    let y = read_i16le(payload, 1) / Q14;
    let z = read_i16le(payload, 2) / Q14;
    let w = read_i16le(payload, 3) / Q14;
    let norm = (x * x + y * y + z * z + w * w).sqrt();
    ensure!(
        norm.is_finite() && (MIN_NORM..=MAX_NORM).contains(&norm),
        "Nx quaternion is not a unit quaternion (norm {norm})"
    );
    Ok(Orientation::from_quat(w, x, y, z))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decode a frame given as a contiguous hex string (as logged in the CSVs).
    fn d(hex: &str) -> Orientation {
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("valid hex"))
            .collect();
        decode(&bytes).expect("decode")
    }

    fn near(actual: f32, expected: f32, tol: f32) {
        assert!(
            (actual - expected).abs() <= tol,
            "expected {expected} +/- {tol}, got {actual}"
        );
    }

    // The vectors below are real captured frames (still/yaw/pitch/roll),
    // with reference angles cross-checked in an independent f64 reimplementation.

    #[test]
    fn still_is_identity() {
        let o = d("ffff0000ffffff3f0003");
        near(o.quat[0], 1.0, 1e-3); // w
        near(o.yaw_deg, 0.0, 0.1);
        near(o.pitch_deg, 0.0, 0.1);
        near(o.roll_deg, 0.0, 0.1);
    }

    #[test]
    fn yaw_isolates_to_yaw() {
        let o = d("f1ff1400ff3f25000003");
        near(o.yaw_deg, 179.74, 0.5);
        near(o.pitch_deg, 0.0, 1.0);
        near(o.roll_deg, 0.0, 1.0);
    }

    #[test]
    fn pitch_isolates_to_pitch() {
        let o = d("7818d6ffb4ff223b0003");
        near(o.pitch_deg, 44.96, 0.5);
        near(o.yaw_deg, 0.0, 1.0);
        near(o.roll_deg, 0.0, 1.0);
    }

    #[test]
    fn roll_isolates_to_roll() {
        let o = d("fcfb9e36540209210003");
        near(o.roll_deg, 117.68, 0.5);
        near(o.pitch_deg, 0.0, 1.0);
    }

    #[test]
    fn quaternion_is_unit_norm() {
        let o = d("fcfb9e36540209210003");
        let n = o.quat.iter().map(|c| c * c).sum::<f32>().sqrt();
        near(n, 1.0, 1e-4);
    }

    #[test]
    fn wire_order_is_the_payload_order() {
        // The stdio/OSC output (x, y, z, w) is the payload's own component
        // order, normalised: same frame as `nxosc --profile omniphony`.
        let o = d("7818d6ffb4ff223b0003");
        let raw = [0x1878, -0x002a, -0x004c, 0x3b22].map(|v: i32| v as f32 / Q14);
        let n = raw.iter().map(|c| c * c).sum::<f32>().sqrt();
        for (got, want) in o.xyzw().iter().zip(raw) {
            near(*got, want / n, 1e-6);
        }
    }

    #[test]
    fn rejects_short_payload() {
        assert!(decode(&[0, 1, 2, 3]).is_err());
    }

    #[test]
    fn rejects_zero_quaternion() {
        assert!(decode(&[0; 10]).is_err());
        assert!(decode(&[0; 8]).is_err());
    }

    #[test]
    fn rejects_quaternion_far_from_unit_norm() {
        // w = 0.25: norm 0.25.
        assert!(decode(&[0, 0, 0, 0, 0, 0, 0x00, 0x10, 0x00, 0x03]).is_err());
        // All components at i16::MAX: norm ~4.
        assert!(decode(&[0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f]).is_err());
        // w = 1.0 exactly is accepted.
        assert!(decode(&[0, 0, 0, 0, 0, 0, 0x00, 0x40, 0x00, 0x03]).is_ok());
    }

    #[test]
    fn yaw_offset_zeroes_yaw_keeps_pitch_roll() {
        let o = d("f1ff1400ff3f25000003"); // yaw ~179.74
        let c = o.with_yaw_offset(o.yaw_deg);
        near(c.yaw_deg, 0.0, 0.05);
        near(c.pitch_deg, o.pitch_deg, 0.1);
        near(c.roll_deg, o.roll_deg, 0.1);
    }
}
