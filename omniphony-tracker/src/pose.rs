//! Source-independent orientation math.
//!
//! The quaternion is stored as `(w, x, y, z)`, mirroring Omniphony's
//! `HeadPose`. yaw/pitch/roll are extracted for the intrinsic Z(yaw)-X(pitch)-
//! Y(roll) sequence that matches `HeadPose::from_euler_deg` (ADM convention:
//! yaw about +Z, pitch about +X, roll about +Y). Near pitch = ±90° the Euler
//! triple hits gimbal lock; the quaternion stays valid, which is why the
//! outputs send the quaternion.

/// Head orientation.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Orientation {
    /// Unit quaternion `(w, x, y, z)`.
    pub quat: [f32; 4],
    pub yaw_deg: f32,
    pub pitch_deg: f32,
    pub roll_deg: f32,
}

impl Orientation {
    /// Build an orientation from a (possibly unnormalised) quaternion `(w, x, y, z)`.
    pub fn from_quat(w: f32, x: f32, y: f32, z: f32) -> Self {
        let norm = (w * w + x * x + y * y + z * z).sqrt();
        let inv = if norm > f32::EPSILON { 1.0 / norm } else { 1.0 };
        let (w, x, y, z) = (w * inv, x * inv, y * inv, z * inv);

        // Intrinsic Z(yaw)-X(pitch)-Y(roll), i.e. the inverse of Omniphony's
        // `from_euler_deg` (q = qz * qx * qy).
        let pitch = (2.0 * (y * z + w * x)).clamp(-1.0, 1.0).asin();
        let yaw = (2.0 * (w * z - x * y)).atan2(1.0 - 2.0 * (x * x + z * z));
        let roll = (2.0 * (w * y - x * z)).atan2(1.0 - 2.0 * (x * x + y * y));

        Orientation {
            quat: [w, x, y, z],
            yaw_deg: yaw.to_degrees(),
            pitch_deg: pitch.to_degrees(),
            roll_deg: roll.to_degrees(),
        }
    }

    /// Build from a quaternion in wire order `(x, y, z, w)`.
    pub fn from_xyzw([x, y, z, w]: [f32; 4]) -> Self {
        Self::from_quat(w, x, y, z)
    }

    /// The quaternion in wire order `(x, y, z, w)` (Android rotation-vector
    /// order, what Omniphony reads as `from_quat(w, x, y, z)`).
    pub fn xyzw(&self) -> [f32; 4] {
        let [w, x, y, z] = self.quat;
        [x, y, z, w]
    }

    /// Re-reference yaw so that `yaw_offset_deg` becomes the new zero, leaving
    /// pitch/roll untouched (premultiply by a `-yaw_offset` rotation about +Z).
    /// Used for "forward = current heading" recentering.
    pub fn with_yaw_offset(self, yaw_offset_deg: f32) -> Self {
        let half = (-yaw_offset_deg).to_radians() * 0.5;
        let (s, c) = half.sin_cos();
        let [w, x, y, z] = self.quat;
        Self::from_quat(c * w - s * z, c * x - s * y, c * y + s * x, c * z + s * w)
    }
}

/// Normalised linear interpolation between two quaternions, taking the shorter
/// arc (quaternion double-cover). `t = 0` keeps `a`, `t = 1` reaches `b`.
pub fn nlerp(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    let dot = a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3];
    let b = if dot < 0.0 {
        [-b[0], -b[1], -b[2], -b[3]]
    } else {
        b
    };
    let mut q = [
        a[0] + t * (b[0] - a[0]),
        a[1] + t * (b[1] - a[1]),
        a[2] + t * (b[2] - a[2]),
        a[3] + t * (b[3] - a[3]),
    ];
    let n = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if n > f32::EPSILON {
        for v in &mut q {
            *v /= n;
        }
    }
    q
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(actual: f32, expected: f32, tol: f32) {
        assert!(
            (actual - expected).abs() <= tol,
            "expected {expected} +/- {tol}, got {actual}"
        );
    }

    #[test]
    fn from_quat_identity() {
        let o = Orientation::from_quat(1.0, 0.0, 0.0, 0.0);
        near(o.yaw_deg, 0.0, 1e-3);
        near(o.pitch_deg, 0.0, 1e-3);
        near(o.roll_deg, 0.0, 1e-3);
    }

    #[test]
    fn xyzw_round_trip() {
        let o = Orientation::from_xyzw([0.0, 0.0, 0.6, 0.8]);
        assert_eq!(o.quat, [0.8, 0.0, 0.0, 0.6]);
        assert_eq!(o.xyzw(), [0.0, 0.0, 0.6, 0.8]);
    }

    #[test]
    fn nlerp_t0_keeps_a_t1_reaches_b() {
        let a = [1.0, 0.0, 0.0, 0.0];
        let b = [0.0, 1.0, 0.0, 0.0];
        assert_eq!(nlerp(a, b, 0.0), a);
        let r = nlerp(a, b, 1.0);
        assert!((r[1] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn nlerp_takes_shorter_arc() {
        // a and -a are the same rotation; interpolating to -a must stay put.
        let a = [1.0, 0.0, 0.0, 0.0];
        let neg = [-1.0, 0.0, 0.0, 0.0];
        let r = nlerp(a, neg, 0.5);
        assert!((r[0].abs() - 1.0).abs() < 1e-6);
    }
}
