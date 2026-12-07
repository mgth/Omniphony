//! Source-independent orientation math.
//!
//! The quaternion is stored as `(w, x, y, z)`, mirroring Omniphony's
//! `HeadPose`. yaw/pitch/roll are extracted for the intrinsic Z(yaw)-X(pitch)-
//! Y(roll) sequence that matches `HeadPose::from_euler_deg` (ADM convention:
//! yaw about +Z, pitch about +X, roll about +Y). Near pitch = ±90° the Euler
//! triple hits gimbal lock; the quaternion stays valid, which is why the
//! outputs send the quaternion.

/// How close to vertical (degrees from straight up or down) a head has no
/// heading to take as forward.
pub const VERTICAL_DEG: f32 = 1.0;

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

    /// The horizontal heading (yaw, degrees), when there is one: `None`
    /// within [`VERTICAL_DEG`] of looking straight up or down, where the
    /// forward direction has (almost) no horizontal part and its yaw is
    /// rounding noise (a pole read exactly comes out as 0° or 180° at
    /// random).
    pub fn heading_deg(&self) -> Option<f32> {
        let [w, x, y, z] = self.quat;
        // The forward axis's horizontal part, whose angle is the yaw and
        // whose length is cos(pitch).
        let horizontal = (2.0 * (w * z - x * y)).hypot(1.0 - 2.0 * (x * x + z * z));
        (horizontal >= VERTICAL_DEG.to_radians().sin()).then_some(self.yaw_deg)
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
/// In `f64`: the smoothing filter keeps its state at that precision, where a
/// step much smaller than an `f32` can hold still adds up.
pub fn nlerp(a: [f64; 4], b: [f64; 4], t: f64) -> [f64; 4] {
    let dot: f64 = a.iter().zip(b).map(|(a, b)| a * b).sum();
    let sign = if dot < 0.0 { -1.0 } else { 1.0 };
    let mut q = [0.0; 4];
    for i in 0..4 {
        q[i] = a[i] + t * (sign * b[i] - a[i]);
    }
    let n = q.iter().map(|v| v * v).sum::<f64>().sqrt();
    if n > f64::EPSILON {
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

    /// A head pitched `pitch` degrees, turned `yaw` degrees.
    fn pitched(yaw: f32, pitch: f32) -> Orientation {
        let half = pitch.to_radians() * 0.5;
        Orientation::from_quat(half.cos(), half.sin(), 0.0, 0.0).with_yaw_offset(-yaw)
    }

    /// Straight up or down, and within a degree of it, there is no heading,
    /// whatever the yaw the pose was built with; short of that, the heading
    /// is the yaw.
    #[test]
    fn a_vertical_head_has_no_heading() {
        for pitch in [90.0, -90.0, 89.5, -89.5] {
            for yaw in [0.0, 40.0, -135.0] {
                let o = pitched(yaw, pitch);
                assert_eq!(o.heading_deg(), None, "pitch {pitch}, yaw {yaw}: {o:?}");
            }
        }
        for pitch in [0.0, 45.0, -60.0, 88.5, -88.5] {
            for yaw in [0.0, 40.0, -135.0] {
                let heading = pitched(yaw, pitch).heading_deg();
                let heading = heading.unwrap_or_else(|| panic!("pitch {pitch}, yaw {yaw}"));
                near(heading, yaw, 1e-2);
            }
        }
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
