//! Head orientation as a unit quaternion.
//!
//! The pose rotates *world* (ADM) coordinates into *head-relative* coordinates,
//! so a binaural object's direction tracks head movement: `head_relative =
//! pose.rotate(world_position)`. Identity = listener facing ADM front (+Y),
//! up = +Z, right = +X.
//!
//! Quaternion is stored normalised as `(w, x, y, z)`. The math here is
//! hand-rolled (no external dependency) and gimbal-lock-free, consistent with
//! the minimal vector helpers in `spatial_vbap::vbap_native`.

/// Unit quaternion describing the listener's head orientation.
///
/// Equal poses are the same rotation: `q` and `-q` turn the same way (a
/// sensor may send either), so they compare equal, identity included, and
/// so do two that differ by normalisation rounding only (`[0.99, 0, 0, 0]`
/// is identity): within [`HeadPose::SAME_ROTATION_DOT`].
#[derive(Debug, Clone, Copy)]
pub struct HeadPose {
    pub w: f32,
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

impl PartialEq for HeadPose {
    fn eq(&self, other: &Self) -> bool {
        // Against the norms as computed, not 1: a normalised pose is unit
        // only to a few `f32` steps, and a pose equals itself.
        let dot = |a: &Self, b: &Self| a.w * b.w + a.x * b.x + a.y * b.y + a.z * b.z;
        let d = dot(self, other);
        d * d
            >= Self::SAME_ROTATION_DOT
                * Self::SAME_ROTATION_DOT
                * dot(self, self)
                * dot(other, other)
    }
}

impl Default for HeadPose {
    fn default() -> Self {
        Self::identity()
    }
}

impl HeadPose {
    /// `|q1 · q2| / (|q1| |q2|)` at or above which two quaternions are one
    /// rotation:
    /// they differ by less than about 0.08° (`cos(θ/2) ≥ 1 - 2.5e-7`, a
    /// few `f32` steps below 1): the rounding of a normalisation and of
    /// this product, not a turn anyone makes.
    pub const SAME_ROTATION_DOT: f32 = 1.0 - 2.5e-7;

    /// No rotation (listener facing ADM front).
    pub const fn identity() -> Self {
        Self {
            w: 1.0,
            x: 0.0,
            y: 0.0,
            z: 0.0,
        }
    }

    /// Build from raw quaternion components, normalising. Falls back to identity
    /// if the input is degenerate (near-zero norm), so the audio path can never
    /// produce NaNs from a bad sensor packet.
    pub fn from_quat(w: f32, x: f32, y: f32, z: f32) -> Self {
        Self::try_from_quat(w, x, y, z).unwrap_or_else(Self::identity)
    }

    /// [`from_quat`](Self::from_quat) without its fallback: `None` for
    /// components it cannot normalize (a norm below 1e-9, or not finite),
    /// for a caller that refuses them instead of reading identity.
    pub fn try_from_quat(w: f32, x: f32, y: f32, z: f32) -> Option<Self> {
        let n = (w * w + x * x + y * y + z * z).sqrt();
        if !n.is_finite() || n < 1e-9 {
            return None;
        }
        let inv = 1.0 / n;
        Some(Self {
            w: w * inv,
            x: x * inv,
            y: y * inv,
            z: z * inv,
        })
    }

    /// Quaternion components as `[w, x, y, z]`, for compact config storage.
    pub fn to_quat_array(self) -> [f32; 4] {
        [self.w, self.x, self.y, self.z]
    }

    /// Rebuild from a `[w, x, y, z]` array (normalising, see [`Self::from_quat`]).
    pub fn from_quat_array(a: [f32; 4]) -> Self {
        Self::from_quat(a[0], a[1], a[2], a[3])
    }

    /// Where the listener looks, as `(yaw, pitch)` degrees in the world
    /// frame: the head's front axis mapped back into world coordinates
    /// (the inverse of [`Self::rotate`]), yaw positive to the right, pitch
    /// positive up. The convention a BRIR set's orientations use.
    pub fn yaw_pitch_deg(self) -> (f32, f32) {
        let v = self.conjugate().rotate([0.0, 1.0, 0.0]);
        let yaw = v[0].atan2(v[1]).to_degrees();
        let pitch = v[2].atan2((v[0] * v[0] + v[1] * v[1]).sqrt()).to_degrees();
        (yaw as f32, pitch as f32)
    }

    /// Build from intrinsic yaw→pitch→roll Euler angles in degrees.
    ///
    /// Axis convention (ADM): yaw about +Z (turn left/right), pitch about +X
    /// (nod up/down), roll about +Y (tilt). The exact mapping is refined when
    /// SensorsOSC axis wiring is finalised (M2); the rotation itself is correct
    /// for any consistent choice.
    pub fn from_euler_deg(yaw_deg: f32, pitch_deg: f32, roll_deg: f32) -> Self {
        let (sy, cy) = (yaw_deg.to_radians() * 0.5).sin_cos();
        let (sp, cp) = (pitch_deg.to_radians() * 0.5).sin_cos();
        let (sr, cr) = (roll_deg.to_radians() * 0.5).sin_cos();
        // q = qz(yaw) * qx(pitch) * qy(roll)
        let qz = HeadPose {
            w: cy,
            x: 0.0,
            y: 0.0,
            z: sy,
        };
        let qx = HeadPose {
            w: cp,
            x: sp,
            y: 0.0,
            z: 0.0,
        };
        let qy = HeadPose {
            w: cr,
            x: 0.0,
            y: sr,
            z: 0.0,
        };
        qz.mul(qx).mul(qy).normalized()
    }

    /// The rotation that maps a vector's coordinates in the frame whose axes
    /// are `right`, `front`, `up` (given in the source frame, orthonormal)
    /// onto the source frame's own axes — i.e. `rotate(v)` returns
    /// `[right·v, front·v, up·v]`. Standard rotation-matrix-to-quaternion
    /// conversion of the matrix whose rows are the three axes.
    pub fn from_rows(right: [f32; 3], front: [f32; 3], up: [f32; 3]) -> Self {
        let m = [right, front, up];
        let tr = m[0][0] + m[1][1] + m[2][2];
        let (w, x, y, z) = if tr > 0.0 {
            let s = (tr + 1.0).sqrt() * 2.0;
            (
                0.25 * s,
                (m[2][1] - m[1][2]) / s,
                (m[0][2] - m[2][0]) / s,
                (m[1][0] - m[0][1]) / s,
            )
        } else if m[0][0] > m[1][1] && m[0][0] > m[2][2] {
            let s = (1.0 + m[0][0] - m[1][1] - m[2][2]).sqrt() * 2.0;
            (
                (m[2][1] - m[1][2]) / s,
                0.25 * s,
                (m[0][1] + m[1][0]) / s,
                (m[0][2] + m[2][0]) / s,
            )
        } else if m[1][1] > m[2][2] {
            let s = (1.0 + m[1][1] - m[0][0] - m[2][2]).sqrt() * 2.0;
            (
                (m[0][2] - m[2][0]) / s,
                (m[0][1] + m[1][0]) / s,
                0.25 * s,
                (m[1][2] + m[2][1]) / s,
            )
        } else {
            let s = (1.0 + m[2][2] - m[0][0] - m[1][1]).sqrt() * 2.0;
            (
                (m[1][0] - m[0][1]) / s,
                (m[0][2] + m[2][0]) / s,
                (m[1][2] + m[2][1]) / s,
                0.25 * s,
            )
        };
        Self::from_quat(w, x, y, z)
    }

    /// Unit rotation axis of this rotation, for a positive angle in
    /// `(0, π]` (the sign of `w` is normalised first: `q` and `−q` are one
    /// rotation). `None` for a rotation too small to have an axis.
    pub fn axis(self) -> Option<[f32; 3]> {
        let sign = if self.w < 0.0 { -1.0 } else { 1.0 };
        let (x, y, z) = (self.x * sign, self.y * sign, self.z * sign);
        let n = (x * x + y * y + z * z).sqrt();
        if n < 1e-4 {
            return None;
        }
        Some([x / n, y / n, z / n])
    }

    /// Hamilton product `self * rhs`.
    pub fn mul(self, r: HeadPose) -> HeadPose {
        HeadPose {
            w: self.w * r.w - self.x * r.x - self.y * r.y - self.z * r.z,
            x: self.w * r.x + self.x * r.w + self.y * r.z - self.z * r.y,
            y: self.w * r.y - self.x * r.z + self.y * r.w + self.z * r.x,
            z: self.w * r.z + self.x * r.y - self.y * r.x + self.z * r.w,
        }
    }

    /// Unit-normalise, returning identity on a degenerate quaternion.
    pub fn normalized(self) -> HeadPose {
        Self::from_quat(self.w, self.x, self.y, self.z)
    }

    /// Conjugate (inverse rotation for a unit quaternion).
    pub fn conjugate(self) -> HeadPose {
        HeadPose {
            w: self.w,
            x: -self.x,
            y: -self.y,
            z: -self.z,
        }
    }

    /// Rotate a 3-D vector by this quaternion: `v' = q * v * q⁻¹`, using the
    /// branch-free `v + 2w(u×v) + 2(u×(u×v))` form (`u` = quaternion vector part).
    pub fn rotate(self, v: [f64; 3]) -> [f64; 3] {
        let ux = self.x as f64;
        let uy = self.y as f64;
        let uz = self.z as f64;
        let w = self.w as f64;
        // t = 2 * (u × v)
        let tx = 2.0 * (uy * v[2] - uz * v[1]);
        let ty = 2.0 * (uz * v[0] - ux * v[2]);
        let tz = 2.0 * (ux * v[1] - uy * v[0]);
        // v' = v + w*t + (u × t)
        [
            v[0] + w * tx + (uy * tz - uz * ty),
            v[1] + w * ty + (uz * tx - ux * tz),
            v[2] + w * tz + (ux * ty - uy * tx),
        ]
    }

    /// Normalised linear interpolation toward `target` by `t` ∈ [0, 1].
    ///
    /// Cheaper than slerp and indistinguishable for the small per-update steps of
    /// head-tracking smoothing. The shorter arc is taken (sign-corrected), and the
    /// result is renormalised. `t = 1` returns `target`; `t = 0` returns `self`.
    pub fn nlerp(self, target: HeadPose, t: f32) -> HeadPose {
        // Take the shorter arc: if the quaternions are more than 90° apart,
        // negate one (q and −q are the same rotation).
        let dot = self.w * target.w + self.x * target.x + self.y * target.y + self.z * target.z;
        let s = if dot < 0.0 { -1.0 } else { 1.0 };
        let it = 1.0 - t;
        HeadPose::from_quat(
            it * self.w + t * s * target.w,
            it * self.x + t * s * target.x,
            it * self.y + t * s * target.y,
            it * self.z + t * s * target.z,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: [f64; 3], b: [f64; 3]) {
        for i in 0..3 {
            assert!((a[i] - b[i]).abs() < 1e-6, "{a:?} != {b:?}");
        }
    }

    /// `q` and `-q` are one rotation: equal, identity's two signs included,
    /// and no other pose equals either.
    #[test]
    fn a_rotation_equals_its_opposite_quaternion() {
        let turned = HeadPose::from_euler_deg(30.0, 10.0, 0.0);
        let opposite = HeadPose::from_quat(-turned.w, -turned.x, -turned.y, -turned.z);
        assert_eq!(turned, opposite);
        assert_eq!(
            HeadPose::from_quat(-1.0, 0.0, 0.0, 0.0),
            HeadPose::identity()
        );
        assert_ne!(turned, HeadPose::identity());
        let conjugate = HeadPose::from_quat(turned.w, -turned.x, -turned.y, -turned.z);
        assert_ne!(turned, conjugate);
        // Normalisation rounding is no turn: a pure-real 0.99, either sign,
        // is identity; a stored value normalised again is itself.
        for w in [0.99, -0.99, 1.0000001, -0.9999999] {
            assert_eq!(
                HeadPose::from_quat(w, 0.0, 0.0, 0.0),
                HeadPose::identity(),
                "{w}"
            );
        }
        let q = HeadPose::from_euler_deg(30.0, 0.0, 0.0);
        let renormalised = HeadPose::from_quat_array(q.to_quat_array().map(|c| -c));
        assert_eq!(renormalised, q);
        // A pose equals itself, one whose normalisation rounds far from
        // unit included.
        let p = HeadPose::from_quat(-0.861_174_1, -0.348_142_2, -0.208_176_5, -0.132_269_9);
        assert_eq!(p, p);
        for i in 0..2000 {
            let f = i as f32;
            let p = HeadPose::from_quat(
                (f * 0.37).sin(),
                (f * 1.3).cos(),
                (f * 0.71).sin(),
                (f * 2.9).cos(),
            );
            assert_eq!(p, p, "{p:?}");
            assert_eq!(
                p,
                HeadPose::from_quat_array(p.to_quat_array().map(|c| -c)),
                "{p:?}"
            );
        }
        // A turn of a fifth of a degree is one.
        assert_ne!(
            HeadPose::from_euler_deg(0.2, 0.0, 0.0),
            HeadPose::identity()
        );
    }

    #[test]
    fn identity_is_no_rotation() {
        approx(
            HeadPose::identity().rotate([0.0, 1.0, 0.0]),
            [0.0, 1.0, 0.0],
        );
    }

    /// `yaw_pitch_deg` reads the view back: a right turn is a positive yaw,
    /// and a pose built from explicit axes looking 20° up reports +20.
    #[test]
    fn yaw_pitch_reads_the_view_direction() {
        let (yaw, pitch) = HeadPose::from_euler_deg(30.0, 0.0, 0.0).yaw_pitch_deg();
        assert!((yaw - 30.0).abs() < 1e-3, "{yaw}");
        assert!(pitch.abs() < 1e-3, "{pitch}");
        let (yaw, pitch) = HeadPose::from_euler_deg(-135.0, 0.0, 0.0).yaw_pitch_deg();
        assert!((yaw + 135.0).abs() < 1e-3, "{yaw}");
        assert!(pitch.abs() < 1e-3);
        let (c, s) = (20f32.to_radians().cos(), 20f32.to_radians().sin());
        let up20 = HeadPose::from_rows([1.0, 0.0, 0.0], [0.0, c, s], [0.0, -s, c]);
        let (yaw, pitch) = up20.yaw_pitch_deg();
        assert!(yaw.abs() < 1e-3, "{yaw}");
        assert!((pitch - 20.0).abs() < 1e-3, "{pitch}");
        assert_eq!(HeadPose::identity().yaw_pitch_deg(), (0.0, 0.0));
    }

    #[test]
    fn yaw_90_turns_front_to_left() {
        // +90° yaw about +Z maps world-front (+Y) to head-left (−X, ADM left).
        let p = HeadPose::from_euler_deg(90.0, 0.0, 0.0);
        approx(p.rotate([0.0, 1.0, 0.0]), [-1.0, 0.0, 0.0]);
    }

    #[test]
    fn conjugate_undoes_rotation() {
        let p = HeadPose::from_euler_deg(37.0, -12.0, 5.0);
        let v = [0.3, -0.7, 0.5];
        approx(p.conjugate().rotate(p.rotate(v)), v);
    }

    /// `from_rows` inverts `rotate`: the rows of a rotation's matrix give
    /// back the rotation, and the identity frame gives the identity.
    #[test]
    fn from_rows_is_the_inverse_of_rotate() {
        let q = HeadPose::from_euler_deg(37.0, -12.0, 5.0);
        // Rows of R(q): R·e_i are the columns, so the rows are R^T's columns;
        // build them by rotating the unit vectors with the conjugate.
        let inv = q.conjugate();
        let row = |e: [f64; 3]| {
            let v = inv.rotate(e);
            [v[0] as f32, v[1] as f32, v[2] as f32]
        };
        let back = HeadPose::from_rows(
            row([1.0, 0.0, 0.0]),
            row([0.0, 1.0, 0.0]),
            row([0.0, 0.0, 1.0]),
        );
        let v = [0.3, -0.7, 0.5];
        approx(back.rotate(v), q.rotate(v));
        let id = HeadPose::from_rows([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]);
        approx(id.rotate(v), v);
        // Axis of a yaw is up; of a nod, the right axis.
        let up = HeadPose::from_euler_deg(60.0, 0.0, 0.0).axis().unwrap();
        assert!((up[2] - 1.0).abs() < 1e-5, "{up:?}");
        let right = HeadPose::from_euler_deg(0.0, 40.0, 0.0).axis().unwrap();
        assert!((right[0] - 1.0).abs() < 1e-5, "{right:?}");
        assert!(HeadPose::identity().axis().is_none());
    }

    #[test]
    fn degenerate_quat_falls_back_to_identity() {
        let p = HeadPose::from_quat(0.0, 0.0, 0.0, 0.0);
        assert_eq!(p, HeadPose::identity());
    }
}
