// Used only when saf_vbap feature is disabled; suppress warnings in the default build.
#![allow(dead_code)]

// Ported from saf_vbap.c — Copyright (c) 2017-2018 Leo McCormack, ISC License
// VBAP algorithm derived from https://github.com/polarch/Vector-Base-Amplitude-Panning
// Copyright (c) 2015, Archontis Politis, BSD-3-Clause License
//
// Pure-Rust VBAP backend: findLsTriplets, invertLsMtx3D, getSpreadSrcDirs3D,
// vbap3D, generateVBAPgainTable3D.  No unsafe code, no external dependencies.

use super::convhull::convhull_3d_build;
use omniphony_geometry::f32::vec3::{cross as cross3, dot as dot3, try_normalize};

const APERTURE_LIMIT_RAD: f32 = std::f32::consts::PI; // 180 degrees

// ── Coordinate helpers ───────────────────────────────────────────────────────

/// Unit vector in the **SAF frame** (`x` front, `y` left, `z` up; azimuth
/// counter-clockwise from the front), as `saf_vbap.c` defines it. This is
/// deliberately not `omniphony_geometry::from_spherical`, which is the ADM
/// frame (`x` right, `y` front): the triangulation and its inverse matrices
/// live entirely in SAF's frame, and callers pass SAF-convention angles.
#[inline]
fn sph_to_cart(az_rad: f32, el_rad: f32) -> [f32; 3] {
    let cos_el = el_rad.cos();
    [cos_el * az_rad.cos(), cos_el * az_rad.sin(), el_rad.sin()]
}

/// The unit vector of a direction given in degrees, in the triangulation's
/// frame: what `vbap3d` tests the faces with, for callers that sweep the
/// faces themselves (the loudspeaker surface of the volumetric backend).
#[inline]
pub(crate) fn unit_direction_deg(az_deg: f32, el_deg: f32) -> [f32; 3] {
    sph_to_cart(
        az_deg * std::f32::consts::PI / 180.0,
        el_deg * std::f32::consts::PI / 180.0,
    )
}

/// A face contains a direction when every gain of `inverse · direction` is
/// above this: slightly negative, so a direction on an edge is in both faces
/// that share it rather than in neither.
pub(crate) const FACE_HIT_TOLERANCE: f32 = -0.001;

/// Normalise a 3-vector; returns the original vector if the norm is tiny.
#[inline]
fn normalise3(v: [f32; 3]) -> [f32; 3] {
    try_normalize(v, 1e-30).unwrap_or(v)
}

// ── Analytical 3×3 matrix inverse ───────────────────────────────────────────

/// Compute the inverse of a 3×3 matrix stored row-major.
/// Returns `None` if the determinant is too small (degenerate triangle).
fn inv3x3(m: &[f32; 9]) -> Option<[f32; 9]> {
    // Cofactors
    let c00 = m[4] * m[8] - m[5] * m[7];
    let c01 = -(m[3] * m[8] - m[5] * m[6]);
    let c02 = m[3] * m[7] - m[4] * m[6];
    let c10 = -(m[1] * m[8] - m[2] * m[7]);
    let c11 = m[0] * m[8] - m[2] * m[6];
    let c12 = -(m[0] * m[7] - m[1] * m[6]);
    let c20 = m[1] * m[5] - m[2] * m[4];
    let c21 = -(m[0] * m[5] - m[2] * m[3]);
    let c22 = m[0] * m[4] - m[1] * m[3];

    let det = m[0] * c00 + m[1] * c01 + m[2] * c02;
    if det.abs() < 1e-30 {
        return None;
    }
    let inv_det = 1.0 / det;

    // Transpose of cofactor matrix (adjugate) divided by det
    Some([
        c00 * inv_det,
        c10 * inv_det,
        c20 * inv_det,
        c01 * inv_det,
        c11 * inv_det,
        c21 * inv_det,
        c02 * inv_det,
        c12 * inv_det,
        c22 * inv_det,
    ])
}

// ── findLsTriplets ───────────────────────────────────────────────────────────

/// Triangulate loudspeaker positions on the unit sphere (Delaunay via convex
/// hull).  Returns:
/// - Cartesian unit vectors for each speaker `u_spkr[i] = [x, y, z]`
/// - Triangle face indices `ls_groups[n] = [i0, i1, i2]`
///
/// Faces whose outward normal opposes the triangle centroid (concave wrap) are
/// discarded.  If `omit_large_triangles` is true, faces with any edge subtending
/// ≥ 180° are also discarded.
pub fn find_ls_triplets(
    ls_dirs_deg: &[[f32; 2]],
    omit_large_triangles: bool,
) -> Option<(Vec<[f32; 3]>, Vec<[usize; 3]>)> {
    let _n = ls_dirs_deg.len();

    // Convert speaker directions to Cartesian unit vectors
    let u_spkr: Vec<[f32; 3]> = ls_dirs_deg
        .iter()
        .map(|&[az, el]| {
            let az_r = az * std::f32::consts::PI / 180.0;
            let el_r = el * std::f32::consts::PI / 180.0;
            sph_to_cart(az_r, el_r)
        })
        .collect();

    // Build convex hull (using f64 vertices as required by convhull_3d_build)
    let verts_f64: Vec<[f64; 3]> = u_spkr
        .iter()
        .map(|&[x, y, z]| [x as f64, y as f64, z as f64])
        .collect();

    let faces = convhull_3d_build(&verts_f64)?;

    // Filter: keep faces whose normal × centroid angle < π/2
    // (i.e. outward normal pointing away from origin)
    let mut valid: Vec<[usize; 3]> = faces
        .into_iter()
        .filter(|&[i0, i1, i2]| {
            let v0 = u_spkr[i0];
            let v1 = u_spkr[i1];
            let v2 = u_spkr[i2];

            let a = [v1[0] - v0[0], v1[1] - v0[1], v1[2] - v0[2]];
            let b = [v2[0] - v1[0], v2[1] - v1[1], v2[2] - v1[2]];
            let cvec = cross3(a, b);

            let centroid = [
                (v0[0] + v1[0] + v2[0]) / 3.0,
                (v0[1] + v1[1] + v2[1]) / 3.0,
                (v0[2] + v1[2] + v2[2]) / 3.0,
            ];

            let dotcc = dot3(cvec, centroid);
            // acos(clamp(dotcc, -1, 1)) < π/2  ⟺  dotcc > 0
            // (since acos is monotonically decreasing and acos(0) = π/2)
            // We clamp to avoid NaN, matching the SAF code's SAF_MAX/SAF_MIN clamp.
            let dotcc_clamped = dotcc.clamp(-0.99999999, 0.99999999);
            dotcc_clamped.acos() < std::f32::consts::FRAC_PI_2
        })
        .collect();

    // Optional: discard faces with any edge subtending ≥ APERTURE_LIMIT_DEG
    if omit_large_triangles {
        valid.retain(|&[i0, i1, i2]| {
            let v0 = u_spkr[i0];
            let v1 = u_spkr[i1];
            let v2 = u_spkr[i2];

            let a01 = dot3(v0, v1).clamp(-1.0, 1.0).acos();
            let a12 = dot3(v1, v2).clamp(-1.0, 1.0).acos();
            let a20 = dot3(v2, v0).clamp(-1.0, 1.0).acos();

            a01 < APERTURE_LIMIT_RAD && a12 < APERTURE_LIMIT_RAD && a20 < APERTURE_LIMIT_RAD
        });
    }

    if valid.is_empty() {
        return None;
    }

    Some((u_spkr, valid))
}

// ── invertLsMtx3D ────────────────────────────────────────────────────────────

/// Pre-compute per-triangle inverse speaker matrices for VBAP.
///
/// `u_spkr`: Cartesian unit vectors for each speaker (length = n_speakers).
/// `ls_groups`: triangle face indices into `u_spkr`.
///
/// Returns one row-major 3×3 inverse matrix per triangle, flattened to `[f32; 9]`.
/// Triangles whose matrix is degenerate are returned as all-zero (never matched
/// in VBAP since min_val check will fail).
pub fn invert_ls_mtx_3d(u_spkr: &[[f32; 3]], ls_groups: &[[usize; 3]]) -> Vec<[f32; 9]> {
    ls_groups
        .iter()
        .map(|&[i0, i1, i2]| {
            let s0 = u_spkr[i0];
            let s1 = u_spkr[i1];
            let s2 = u_spkr[i2];

            // Build transposed group matrix (column vectors of speaker directions)
            // tempGroup[j*3+i] = U_spkr[ls_groups[n*3+i]*3 + j]
            let m: [f32; 9] = [
                s0[0], s1[0], s2[0], s0[1], s1[1], s2[1], s0[2], s1[2], s2[2],
            ];

            inv3x3(&m).unwrap_or([0.0; 9])
        })
        .collect()
}

fn valid_triplet_count(ls_dirs_deg: &[[f32; 2]], omit_large_triangles: bool) -> Option<usize> {
    let (_, ls_groups) = find_ls_triplets(ls_dirs_deg, omit_large_triangles)?;
    if ls_groups.is_empty() {
        None
    } else {
        Some(ls_groups.len())
    }
}

fn has_pole(ls_dirs_deg: &[[f32; 2]], pole_el_deg: f32) -> bool {
    ls_dirs_deg
        .iter()
        .any(|d| (d[1] - pole_el_deg).abs() < 1e-3)
}

fn try_dirs_with_optional_dummy(
    ls_dirs_deg: &[[f32; 2]],
    omit_large_triangles: bool,
    add_neg: bool,
    add_pos: bool,
) -> Option<(Vec<[f32; 2]>, Vec<bool>)> {
    let mut dirs = ls_dirs_deg.to_vec();
    let mut is_dummy = vec![false; ls_dirs_deg.len()];

    if add_neg {
        dirs.push([0.0, -90.0]);
        is_dummy.push(true);
    }
    if add_pos {
        dirs.push([0.0, 90.0]);
        is_dummy.push(true);
    }

    valid_triplet_count(&dirs, omit_large_triangles)?;
    Some((dirs, is_dummy))
}

// ── Out-of-hull rendering mode ───────────────────────────────────────────────

/// How directions outside the speaker convex hull are rendered.
///
/// `Blend` and `VirtualPoles` deliver the full-level, energy-conserving
/// behaviour required by ITU-R BS.2127 §6.1.1 / §7.3.10; they differ in the
/// *image* at steep out-of-hull angles. `Fade` is the historical behaviour,
/// kept selectable for comparison. See docs/dsp-validation-report.md ("Full
/// level below the hull is required") for the measurements behind each.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OutOfHullMode {
    /// The original (pre-full-level-fix) behaviour: fold onto the single
    /// best-scoring boundary face and fade the gains by the cosine of the
    /// fold angle. Energy decays as cos²(angle outside hull) down to silence
    /// at an uncovered pole, and the argmax face selection steps where faces
    /// tie near a pole. Not standard-conformant — BS.2127 requires full
    /// level over the whole sphere.
    Fade,
    /// Fold onto the hull boundary, blending contributions from candidate
    /// faces by `score^power`. High `power` snaps to the closest face
    /// (Pulkki-like, localised image); low `power` widens the blend near
    /// face ties. The image below the hull stays as localised as the layout
    /// allows. Mechanism specific to this renderer — not in any reference.
    Blend {
        /// Blend sharpness exponent applied to the face score (a cosine in
        /// `(0, 1]`). Must be ≥ 1; the historical behaviour is 12.
        power: f32,
    },
    /// BS.2127-style: virtual loudspeakers close the hull at any pole the
    /// real layout leaves uncovered, and their gain is downmixed at `1/√n`
    /// over the speakers adjacent to the pole. Gives the standard's diffuse
    /// pole image (uniform over the nearest ring at the exact pole).
    VirtualPoles,
}

impl OutOfHullMode {
    /// Default blend sharpness — matches the historical `score^12` constant.
    pub const DEFAULT_BLEND_POWER: f32 = 12.0;
}

impl Default for OutOfHullMode {
    fn default() -> Self {
        Self::VirtualPoles
    }
}

/// A virtual pole speaker and the real speakers its gain downmixes onto.
///
/// Precomputed once per layout by [`compute_dummy_rings`] so `vbap3d` can
/// redistribute pole energy without walking the triangulation per source.
#[derive(Debug, Clone)]
pub struct DummyRing {
    /// Effective-speaker index of the virtual pole.
    pub dummy: usize,
    /// Real speakers sharing a triangulation face with the pole.
    pub ring: Vec<usize>,
    /// `1/√(ring.len())` — the power-preserving equal downmix weight.
    pub weight: f32,
}

/// Collect, for every flagged virtual speaker, the real speakers it shares a
/// face with.
/// The downmix over that set is what keeps the pole continuous: it does not
/// depend on which triangle matched, unlike the per-triangle fold.
pub fn compute_dummy_rings(ls_groups: &[[usize; 3]], is_dummy: &[bool]) -> Vec<DummyRing> {
    let lands_on: Vec<Vec<usize>> = (0..is_dummy.len())
        .map(|s| if is_dummy[s] { Vec::new() } else { vec![s] })
        .collect();
    downmix_rings_over(ls_groups, is_dummy, &lands_on)
}

/// [`compute_dummy_rings`] with every neighbour resolved through
/// `lands_on`: the real speakers a neighbour's gain ends up on — itself for a
/// real one, none for a pole or a centre (their gain goes nowhere a ring can
/// follow), the loudspeakers it folds onto for a listener-layer virtual one
/// ([`ListenerLayerMode::Shadow`]). A centre or a pole next to those
/// downmixes onto their loudspeakers rather than dropping their share.
fn downmix_rings_over(
    ls_groups: &[[usize; 3]],
    flagged: &[bool],
    lands_on: &[Vec<usize>],
) -> Vec<DummyRing> {
    let mut rings = Vec::new();
    for (d, flag) in flagged.iter().enumerate() {
        if !*flag {
            continue;
        }
        let mut ring: Vec<usize> = Vec::new();
        for face in ls_groups {
            if face.contains(&d) {
                for &s in face {
                    if s == d {
                        continue;
                    }
                    for &r in &lands_on[s] {
                        if !ring.contains(&r) {
                            ring.push(r);
                        }
                    }
                }
            }
        }
        if !ring.is_empty() {
            let weight = 1.0 / (ring.len() as f32).sqrt();
            rings.push(DummyRing {
                dummy: d,
                ring,
                weight,
            });
        }
    }
    rings
}

/// True when some triangulation face contains the direction (same tolerance
/// as the `vbap3d` hit test).
fn direction_in_hull(u: [f32; 3], layout_inv_mtx: &[[f32; 9]]) -> bool {
    layout_inv_mtx.iter().any(|inv| {
        let g0 = inv[0] * u[0] + inv[1] * u[1] + inv[2] * u[2];
        let g1 = inv[3] * u[0] + inv[4] * u[1] + inv[5] * u[2];
        let g2 = inv[6] * u[0] + inv[7] * u[1] + inv[8] * u[2];
        g0.min(g1).min(g2) > FACE_HIT_TOLERANCE
    })
}

/// Return speaker directions usable for VBAP triangulation: the real
/// loudspeakers, then the virtual poles. [`prepare_triangulation`] builds on
/// this and also closes the coplanar hull faces.
///
/// The real layout is tried first. If triangulation fails, virtual speakers are
/// injected at the poles only as a fallback. The accompanying `is_dummy` flags
/// match the returned effective direction list.
///
/// In [`OutOfHullMode::VirtualPoles`], a successful real-layout triangulation
/// is additionally checked for pole coverage, and a virtual speaker is
/// injected at each pole the hull leaves uncovered — that is what closes the
/// hull so no direction ever needs the fold path.
pub fn prepare_effective_speaker_dirs(
    ls_dirs_deg: &[[f32; 2]],
    omit_large_triangles: bool,
    enable_dummies: bool,
    mode: OutOfHullMode,
) -> Option<(Vec<[f32; 2]>, Vec<bool>)> {
    if let Some(result) =
        try_dirs_with_optional_dummy(ls_dirs_deg, omit_large_triangles, false, false)
    {
        if !enable_dummies || !matches!(mode, OutOfHullMode::VirtualPoles) {
            return Some(result);
        }
        // VirtualPoles: close every pole the real hull leaves uncovered.
        let (u_spkr, ls_groups) = find_ls_triplets(&result.0, omit_large_triangles)?;
        let inv_mtx = invert_ls_mtx_3d(&u_spkr, &ls_groups);
        let half_pi = std::f32::consts::FRAC_PI_2;
        let add_neg = !has_pole(ls_dirs_deg, -90.0)
            && !direction_in_hull(sph_to_cart(0.0, -half_pi), &inv_mtx);
        let add_pos =
            !has_pole(ls_dirs_deg, 90.0) && !direction_in_hull(sph_to_cart(0.0, half_pi), &inv_mtx);
        if !add_neg && !add_pos {
            return Some(result);
        }
        // If the pole-closed triangulation fails, keep the open real hull —
        // vbap3d then falls back to the fold path for out-of-hull directions.
        return try_dirs_with_optional_dummy(ls_dirs_deg, omit_large_triangles, add_neg, add_pos)
            .or(Some(result));
    }

    if !enable_dummies {
        return None;
    }

    let can_add_neg = !has_pole(ls_dirs_deg, -90.0);
    let can_add_pos = !has_pole(ls_dirs_deg, 90.0);

    if can_add_neg || can_add_pos {
        return try_dirs_with_optional_dummy(
            ls_dirs_deg,
            omit_large_triangles,
            can_add_neg,
            can_add_pos,
        );
    }

    None
}

// ── Listener layer ───────────────────────────────────────────────────────────

/// How the triangulation treats the listener layer: the loudspeakers a film
/// names at ear height (L, C, R, the surrounds, the backs, the wides),
/// wherever the room put them.
///
/// A home layout often has L and R higher than C, beside or above the
/// screen. On the real positions the hull then draws an edge from C to the
/// surround *under* L, and a film's L channel (30° to the left, on the
/// horizon) lands on that edge: C and the surround play it, L is silent — a
/// hole under the elevated speakers. See docs/dsp-validation-report.md ("The listener layer").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ListenerLayerMode {
    /// Every loudspeaker where the layout puts it: classic VBAP, the hole
    /// included.
    #[default]
    AsPlaced,
    /// Every listener-layer loudspeaker pans at elevation 0, the heights
    /// where they are. The channels land on their loudspeakers again, but
    /// the panner believes L is lower than it is, so the space between the
    /// listener layer and the heights is warped: an object a little above L
    /// already reaches the tops although L alone is closer to it.
    Flatten,
    /// Real elevations, the listener layer made a band the hull cannot
    /// cut across. Under every listener-layer loudspeaker above the
    /// horizon hangs a virtual one, its shadow, at [`SHADOW_ELEVATION_DEG`],
    /// folded 1:1 onto it (the lower-layer virtual loudspeakers of ITU-R
    /// BS.2127, where the layout needs them): no edge runs below a raised
    /// loudspeaker any more. Where the hull still skips an edge of the
    /// listener ring — two loudspeakers far apart, the top backs leaning
    /// out past their edge — a virtual loudspeaker on the ring between them
    /// closes it, folded onto both. A listener-layer loudspeaker mounted
    /// below the horizon pans at 0°: a centre under the screen keeps the
    /// dialogue off the tops. On a listener layer at 0° whose ring the hull
    /// keeps, nothing changes.
    Shadow,
}

impl ListenerLayerMode {
    /// The value the backend param stores.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AsPlaced => "as_placed",
            Self::Flatten => "flatten",
            Self::Shadow => "shadow",
        }
    }

    /// A stored value back, `None` for one this build does not know.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "as_placed" => Some(Self::AsPlaced),
            "flatten" => Some(Self::Flatten),
            "shadow" => Some(Self::Shadow),
            _ => None,
        }
    }
}

/// Elevation, degrees, of the shadow [`ListenerLayerMode::Shadow`] hangs
/// under a raised listener-layer loudspeaker: below anything a film puts at
/// ear height, as low as ITU-R BS.2051's bottom layer.
///
/// Only a raised loudspeaker gets one. One on the horizon has no edge below
/// it to hide it, and a shadow there would only lean the hull out: under
/// surrounds at ±110° on the horizon, the plane from the top backs down to
/// their shadows passes outside their edge, and a source straight behind
/// the listener on the horizon took 0.39 on each top back.
pub const SHADOW_ELEVATION_DEG: f32 = -30.0;

/// No virtual listener-layer loudspeaker is placed within this many degrees
/// of another loudspeaker, real or virtual: the region is anchored already,
/// and two directions that close would make a sliver of the triangulation
/// (two coincident ones, no hull at all). Listener-layer loudspeakers
/// stacked on one azimuth share one shadow, the lowest one's.
const SHADOW_CLEARANCE_DEG: f32 = 10.0;

/// Azimuth gaps of the listener ring narrower than this, degrees, are one
/// position (stacked loudspeakers), not an edge to keep.
const RING_MIN_GAP_DEG: f32 = 1.0;

/// The listener layer of a layout and how the triangulation treats it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ListenerLayer {
    pub mode: ListenerLayerMode,
    /// Per real loudspeaker, in the order of the directions the panner is
    /// given: whether it is on the listener layer. Missing entries are not.
    pub members: Vec<bool>,
}

/// Whether a direction is free for a virtual listener-layer loudspeaker:
/// none of `dirs` within [`SHADOW_CLEARANCE_DEG`].
fn clear_of(dirs: &[[f32; 2]], at: [f32; 2]) -> bool {
    let min_dot = SHADOW_CLEARANCE_DEG.to_radians().cos();
    let u = unit_direction_deg(at[0], at[1]);
    dirs.iter()
        .all(|d| dot3(unit_direction_deg(d[0], d[1]), u) <= min_dot)
}

impl ListenerLayer {
    fn member(&self, i: usize) -> bool {
        self.members.get(i).copied().unwrap_or(false)
    }

    /// The real loudspeakers' directions as the panner takes them: the
    /// listener layer at 0° when flattened, lifted to the horizon from below
    /// it in shadow mode, everything else as placed. What a pan without a
    /// triangulation (two loudspeakers, a layout the hull cannot close) uses
    /// in place of the shadows. Build time only.
    pub fn effective_dirs(&self, ls_dirs_deg: &[[f32; 2]]) -> Vec<[f32; 2]> {
        let mut dirs = ls_dirs_deg.to_vec();
        for (i, dir) in dirs.iter_mut().enumerate() {
            if !self.member(i) {
                continue;
            }
            match self.mode {
                ListenerLayerMode::AsPlaced => {}
                ListenerLayerMode::Flatten => dir[1] = 0.0,
                ListenerLayerMode::Shadow => dir[1] = dir[1].max(0.0),
            }
        }
        dirs
    }

    /// The directions to triangulate: the real loudspeakers, moved as the
    /// mode says ([`Self::effective_dirs`]), then the shadows. The second
    /// list holds, per direction, the real loudspeakers a shadow folds onto
    /// (empty for the real ones). Build time only.
    fn panning_dirs(&self, ls_dirs_deg: &[[f32; 2]]) -> (Vec<[f32; 2]>, Vec<Vec<usize>>) {
        let mut dirs = self.effective_dirs(ls_dirs_deg);
        let mut folds = vec![Vec::new(); dirs.len()];
        match self.mode {
            ListenerLayerMode::AsPlaced | ListenerLayerMode::Flatten => {}
            ListenerLayerMode::Shadow => {
                // Lowest first: of loudspeakers stacked on one azimuth, the
                // one nearest the shadow owns it.
                let mut owners: Vec<usize> = (0..dirs.len())
                    .filter(|&i| self.member(i) && dirs[i][1] > 0.0)
                    .collect();
                owners.sort_by(|&a, &b| dirs[a][1].total_cmp(&dirs[b][1]));
                for owner in owners {
                    let shadow = [dirs[owner][0], SHADOW_ELEVATION_DEG];
                    if clear_of(&dirs, shadow) {
                        dirs.push(shadow);
                        folds.push(vec![owner]);
                    }
                }
            }
        }
        (dirs, folds)
    }

    /// The listener ring's open edges in `tri`: pairs of listener-layer
    /// loudspeakers next to each other in azimuth, less than 180° apart,
    /// that no face joins. Each comes with where a virtual loudspeaker
    /// closes it: halfway in azimuth, at their mean elevation.
    fn open_ring_edges(&self, tri: &Triangulation) -> Vec<([usize; 2], [f32; 2])> {
        let mut ring: Vec<usize> = (0..tri.dirs.len()).filter(|&i| self.member(i)).collect();
        ring.sort_by(|&a, &b| tri.dirs[a][0].total_cmp(&tri.dirs[b][0]));
        let mut open = Vec::new();
        for (k, &a) in ring.iter().enumerate() {
            let b = ring[(k + 1) % ring.len()];
            if a == b {
                continue;
            }
            let ([az_a, el_a], [az_b, el_b]) = (tri.dirs[a], tri.dirs[b]);
            let gap = (az_b - az_a).rem_euclid(360.0);
            if !(RING_MIN_GAP_DEG..180.0).contains(&gap) {
                continue;
            }
            let joined = tri
                .ls_groups
                .iter()
                .any(|face| face.contains(&a) && face.contains(&b));
            if !joined {
                let az = az_a + gap / 2.0;
                let az = if az > 180.0 { az - 360.0 } else { az };
                open.push(([a, b], [az, (el_a + el_b) / 2.0]));
            }
        }
        open
    }
}

// ── Coplanar hull faces ──────────────────────────────────────────────────────

/// Largest distance, on the unit sphere, of a face's vertices from a
/// neighbouring face's plane for the two faces to count as one planar
/// polygon: about 0.06° of direction. An exactly planar quad — two
/// loudspeaker pairs at one elevation each, two edges parallel to the
/// left–right axis, as at the rear and on the ceiling of every symmetric
/// layout — reads as planar to within the `f32` directions' rounding, some
/// 1e-7; a real crease between two faces of a layout is orders of magnitude
/// larger.
const COPLANAR_FACE_EPS: f64 = 1e-3;

/// Smallest signed volume `det(a, b, centre)` a fan triangle may have for
/// the fan to stand: positive means the centre lies inside the boundary
/// edge `a → b`'s great circle, on the faces' outward winding. A planar quad
/// a degree across still clears this by five orders of magnitude.
const FAN_MIN_DET: f64 = 1e-9;

/// A triangulation ready for VBAP: the effective directions — the real
/// loudspeakers first (moved as the [`ListenerLayer`] says), then the
/// listener layer's virtual loudspeakers (shadows, ring closers), then the
/// virtual poles that close the hull ([`prepare_effective_speaker_dirs`]),
/// then one virtual centre per coplanar hull face — with their unit vectors
/// and the faces.
///
/// A convex hull returns triangles, so a planar face with four or more
/// vertices — the rear quad of a 7.1.4 (the backs at 0°, the top backs over
/// them at one elevation), the ceiling quad of a 5.1.4, every side of a cube
/// — comes back split along one of its diagonals, the one the hull's
/// tie-breaking jitter happened to pick. VBAP then pans a direction inside
/// the face with that one triangle: the face's fourth loudspeaker stays
/// silent, and the split is not mirror-symmetric — an object dead centre at
/// the rear of a 9.1.6 played 0.81 / 0.30 on the two backs.
/// [`prepare_triangulation`] closes each such face with a virtual
/// loudspeaker at its centre and fans the face around it; the centre's gain
/// is downmixed at `1/√n` over the face's own loudspeakers ([`DummyRing`],
/// the mechanism of the virtual poles of [`OutOfHullMode::VirtualPoles`],
/// applied to the centres in every mode). At the centre every loudspeaker
/// of the face plays at equal power, on the face's edges the pairwise VBAP
/// is what it was, and in between the field is continuous and mirror
/// symmetric. ITU-R BS.2127's point source panner (EAR's `QuadRegion`)
/// handles the same faces as quadrilateral regions with bilinear gains: the
/// same answer at the centre and on the edges, a different interpolation
/// inside.
pub struct Triangulation {
    /// Effective directions, degrees (SAF convention).
    pub dirs: Vec<[f32; 2]>,
    /// Per effective direction: a virtual pole.
    pub is_dummy: Vec<bool>,
    /// Per effective direction: the virtual centre of a coplanar face.
    pub is_centre: Vec<bool>,
    /// Per effective direction: for a listener-layer virtual loudspeaker
    /// ([`ListenerLayerMode::Shadow`]: a shadow, a ring closer), the real
    /// loudspeakers it folds onto at equal power; empty for the others.
    pub listener_folds: Vec<Vec<usize>>,
    /// Unit vectors of `dirs`.
    pub u_spkr: Vec<[f32; 3]>,
    /// Faces, wound outward.
    pub ls_groups: Vec<[usize; 3]>,
}

impl Triangulation {
    /// Per effective direction, whether it is virtual: a pole, a centre, or
    /// a listener-layer one.
    pub fn is_virtual(&self) -> Vec<bool> {
        (0..self.dirs.len())
            .map(|i| self.is_dummy[i] || self.is_centre[i] || !self.listener_folds[i].is_empty())
            .collect()
    }

    /// The virtual loudspeakers whose gain is downmixed onto real ones, with
    /// where it goes: every listener-layer one at `1/√n` onto the
    /// loudspeakers it folds onto (a shadow at full weight onto its own);
    /// every centre at `1/√n` over the real loudspeakers it shares a face
    /// with, a listener-layer neighbour counting as the loudspeakers it folds
    /// onto; and in [`OutOfHullMode::VirtualPoles`] the poles as the centres
    /// (the other modes fold a pole's gain into its matched triangle instead,
    /// see [`vbap3d`]). Every ring lands on real loudspeakers directly, so
    /// the downmix's order does not matter.
    pub fn downmix_rings(&self, mode: OutOfHullMode) -> Vec<DummyRing> {
        let poles_too = matches!(mode, OutOfHullMode::VirtualPoles);
        let spread: Vec<bool> = (0..self.dirs.len())
            .map(|i| self.is_centre[i] || (poles_too && self.is_dummy[i]))
            .collect();
        let lands_on: Vec<Vec<usize>> = (0..self.dirs.len())
            .map(|s| {
                if self.is_dummy[s] || self.is_centre[s] {
                    Vec::new()
                } else if self.listener_folds[s].is_empty() {
                    vec![s]
                } else {
                    self.listener_folds[s].clone()
                }
            })
            .collect();
        let mut rings: Vec<DummyRing> = self
            .listener_folds
            .iter()
            .enumerate()
            .filter(|(_, folds)| !folds.is_empty())
            .map(|(virt, folds)| DummyRing {
                dummy: virt,
                ring: folds.clone(),
                weight: 1.0 / (folds.len() as f32).sqrt(),
            })
            .collect();
        rings.extend(downmix_rings_over(&self.ls_groups, &spread, &lands_on));
        rings
    }

    /// Number of virtual centres.
    pub fn centres(&self) -> usize {
        self.is_centre.iter().filter(|c| **c).count()
    }

    /// Number of listener-layer virtual loudspeakers: shadows and ring
    /// closers.
    pub fn listener_virtuals(&self) -> usize {
        self.listener_folds.iter().filter(|f| !f.is_empty()).count()
    }
}

/// A flat ring with a half-turn gap has antipodal endpoints. Neither
/// pole can form an invertible triplet across that diameter. Split the
/// empty arc in two and fold its midpoint onto the two real endpoints.
/// Work in circular order so the gap can straddle the azimuth seam.
fn flat_ring_gap(dirs: &[[f32; 2]]) -> Option<([usize; 2], [f32; 2])> {
    if dirs.len() < 3 || !dirs.iter().all(|d| d[1] == 0.0) {
        return None;
    }
    let mut ring: Vec<usize> = (0..dirs.len()).collect();
    ring.sort_by(|&a, &b| dirs[a][0].total_cmp(&dirs[b][0]));
    for (i, &a) in ring.iter().enumerate() {
        let b = ring[(i + 1) % ring.len()];
        let gap = (dirs[b][0] - dirs[a][0]).rem_euclid(360.0);
        if (gap - 180.0).abs() < 1e-3 {
            let mid = (dirs[a][0] + gap / 2.0 + 180.0).rem_euclid(360.0) - 180.0;
            return Some(([a, b], [mid, 0.0]));
        }
    }
    None
}

/// [`prepare_effective_speaker_dirs`] on the directions `listener` pans with
/// ([`ListenerLayer`]: the listener layer moved, its shadows added before the
/// poles are checked), triangulated, with every coplanar hull face closed
/// around a virtual centre ([`Triangulation`]). In
/// [`ListenerLayerMode::Shadow`], an edge of the listener ring the hull
/// skips is then closed with a virtual loudspeaker between its two
/// loudspeakers, and the whole is triangulated again — once: build time
/// only.
pub fn prepare_triangulation(
    ls_dirs_deg: &[[f32; 2]],
    omit_large_triangles: bool,
    enable_dummies: bool,
    mode: OutOfHullMode,
    listener: &ListenerLayer,
) -> Option<Triangulation> {
    let (mut pan_dirs, mut folds) = listener.panning_dirs(ls_dirs_deg);
    if enable_dummies
        && matches!(mode, OutOfHullMode::VirtualPoles)
        && let Some(([a, b], mid)) = flat_ring_gap(&pan_dirs)
    {
        pan_dirs.push(mid);
        folds.push(vec![a, b]);
    }
    let tri = triangulate(
        &pan_dirs,
        &folds,
        omit_large_triangles,
        enable_dummies,
        mode,
    )?;
    if listener.mode != ListenerLayerMode::Shadow {
        return Some(tri);
    }
    let mut closed_any = false;
    for ([a, b], at) in listener.open_ring_edges(&tri) {
        if clear_of(&pan_dirs, at) {
            pan_dirs.push(at);
            folds.push(vec![a, b]);
            closed_any = true;
        }
    }
    if !closed_any {
        return Some(tri);
    }
    // A closed ring that cannot be triangulated keeps the open one.
    triangulate(
        &pan_dirs,
        &folds,
        omit_large_triangles,
        enable_dummies,
        mode,
    )
    .or(Some(tri))
}

/// [`prepare_triangulation`]'s one pass: `dirs` (the real loudspeakers, then
/// the listener layer's virtual ones, `folds` saying which), closed with the
/// virtual poles and the coplanar faces' centres.
fn triangulate(
    dirs: &[[f32; 2]],
    folds: &[Vec<usize>],
    omit_large_triangles: bool,
    enable_dummies: bool,
    mode: OutOfHullMode,
) -> Option<Triangulation> {
    let (dirs, is_dummy) =
        prepare_effective_speaker_dirs(dirs, omit_large_triangles, enable_dummies, mode)?;
    let mut listener_folds = folds.to_vec();
    listener_folds.resize(dirs.len(), Vec::new());
    let (u_spkr, ls_groups) = find_ls_triplets(&dirs, omit_large_triangles)?;
    let mut tri = Triangulation {
        is_centre: vec![false; dirs.len()],
        dirs,
        is_dummy,
        listener_folds,
        u_spkr,
        ls_groups,
    };
    close_coplanar_faces(&mut tri);
    Some(tri)
}

/// `[azimuth, elevation]` in degrees (SAF convention) of a unit vector:
/// the inverse of [`sph_to_cart`].
fn cart_to_sph_deg(v: [f32; 3]) -> [f32; 2] {
    [
        v[1].atan2(v[0]).to_degrees(),
        v[2].clamp(-1.0, 1.0).asin().to_degrees(),
    ]
}

/// Replace every group of adjacent coplanar faces by a fan around a virtual
/// centre: the group's boundary edges, each joined to the centre.
///
/// A group with a vertex inside its boundary is not a planar face but a
/// shallow dome whose apex is a loudspeaker — four loudspeakers a degree
/// apart around a fifth read as coplanar within [`COPLANAR_FACE_EPS`]. Its
/// hull faces, the fan around that apex, are the right triangulation already,
/// and a fan around a virtual centre would drop the apex from every face:
/// such a group is left as it is. So is a group whose centre does not see
/// every boundary edge from inside ([`FAN_MIN_DET`]): faces merged along a
/// chain of near-coplanar neighbours can form a concave patch, and a fan over
/// it would reverse and overlap, so that a direction matches the wrong face.
fn close_coplanar_faces(tri: &mut Triangulation) {
    let groups = coplanar_face_groups(&tri.u_spkr, &tri.ls_groups);
    if groups.is_empty() {
        return;
    }
    let mut retired = vec![false; tri.ls_groups.len()];
    let mut fans: Vec<[usize; 3]> = Vec::new();
    let mut edges: Vec<(usize, usize)> = Vec::new();
    for group in &groups {
        // The polygon's boundary: the directed edges no face of the group
        // walks the other way. The faces wind outward, so do these.
        edges.clear();
        for &f in group {
            let [a, b, c] = tri.ls_groups[f];
            edges.extend([(a, b), (b, c), (c, a)]);
        }
        let boundary: Vec<(usize, usize)> = edges
            .iter()
            .copied()
            .filter(|&(a, b)| !edges.contains(&(b, a)))
            .collect();
        let mut vertices: Vec<usize> = boundary.iter().map(|&(a, _)| a).collect();
        vertices.sort_unstable();
        vertices.dedup();
        let interior = edges
            .iter()
            .any(|&(a, _)| vertices.binary_search(&a).is_err());
        if interior {
            continue;
        }
        // The centre: the mean of the polygon's vertices, back on the sphere.
        let mut sum = [0.0f32; 3];
        for &v in &vertices {
            for (acc, x) in sum.iter_mut().zip(tri.u_spkr[v]) {
                *acc += x;
            }
        }
        // A plane through the origin (a great circle, a face `find_ls_triplets`
        // keeps only by rounding) has no centre: leave it as it is.
        let Some(centre) = try_normalize(sum, 1e-3) else {
            continue;
        };
        // The fan must keep the faces' outward winding on every boundary
        // edge, the centre strictly inside: else the patch is concave.
        let det = |a: [f32; 3], b: [f32; 3], c: [f32; 3]| -> f64 {
            let (a, b, c) = (a.map(f64::from), b.map(f64::from), c.map(f64::from));
            a[0] * (b[1] * c[2] - b[2] * c[1]) - a[1] * (b[0] * c[2] - b[2] * c[0])
                + a[2] * (b[0] * c[1] - b[1] * c[0])
        };
        if boundary
            .iter()
            .any(|&(a, b)| det(tri.u_spkr[a], tri.u_spkr[b], centre) <= FAN_MIN_DET)
        {
            continue;
        }
        let c = tri.dirs.len();
        tri.dirs.push(cart_to_sph_deg(centre));
        tri.u_spkr.push(centre);
        tri.is_dummy.push(false);
        tri.is_centre.push(true);
        tri.listener_folds.push(Vec::new());
        fans.extend(boundary.iter().map(|&(a, b)| [a, b, c]));
        for &f in group {
            retired[f] = true;
        }
    }
    let mut faces: Vec<[usize; 3]> = tri
        .ls_groups
        .iter()
        .zip(&retired)
        .filter(|(_, r)| !**r)
        .map(|(f, _)| *f)
        .collect();
    faces.extend(fans);
    tri.ls_groups = faces;
}

/// Groups of two or more faces that share edges and lie in one plane
/// ([`COPLANAR_FACE_EPS`]), as face indices, each group sorted.
fn coplanar_face_groups(u_spkr: &[[f32; 3]], ls_groups: &[[usize; 3]]) -> Vec<Vec<usize>> {
    use std::collections::HashMap;

    let point = |i: usize| -> [f64; 3] {
        let v = u_spkr[i];
        [v[0] as f64, v[1] as f64, v[2] as f64]
    };
    // Each face's plane — unit normal and offset — from the un-jittered
    // directions, in f64.
    let planes: Vec<([f64; 3], f64)> = ls_groups
        .iter()
        .map(|&[a, b, c]| {
            let (pa, pb, pc) = (point(a), point(b), point(c));
            let e1 = [pb[0] - pa[0], pb[1] - pa[1], pb[2] - pa[2]];
            let e2 = [pc[0] - pa[0], pc[1] - pa[1], pc[2] - pa[2]];
            let n = [
                e1[1] * e2[2] - e1[2] * e2[1],
                e1[2] * e2[0] - e1[0] * e2[2],
                e1[0] * e2[1] - e1[1] * e2[0],
            ];
            let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt().max(1e-300);
            let n = [n[0] / len, n[1] / len, n[2] / len];
            (n, n[0] * pa[0] + n[1] * pa[1] + n[2] * pa[2])
        })
        .collect();
    let in_plane = |face: usize, plane: usize| -> bool {
        let (n, d) = planes[plane];
        ls_groups[face].iter().all(|&v| {
            let p = point(v);
            (n[0] * p[0] + n[1] * p[1] + n[2] * p[2] - d).abs() <= COPLANAR_FACE_EPS
        })
    };

    // Union-find over the faces: two faces sharing an edge are joined when
    // each lies in the other's plane.
    let mut parent: Vec<usize> = (0..ls_groups.len()).collect();
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    let mut by_edge: HashMap<(usize, usize), usize> = HashMap::new();
    for (f, face) in ls_groups.iter().enumerate() {
        for k in 0..3 {
            let (a, b) = (face[k], face[(k + 1) % 3]);
            if let Some(g) = by_edge.insert((a.min(b), a.max(b)), f)
                && in_plane(f, g)
                && in_plane(g, f)
            {
                let (rf, rg) = (root(&mut parent, f), root(&mut parent, g));
                parent[rf] = rg;
            }
        }
    }
    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    for f in 0..ls_groups.len() {
        let r = root(&mut parent, f);
        groups.entry(r).or_default().push(f);
    }
    let mut groups: Vec<Vec<usize>> = groups.into_values().filter(|g| g.len() >= 2).collect();
    for g in &mut groups {
        g.sort_unstable();
    }
    groups.sort_unstable();
    groups
}

// ── getSpreadSrcDirs3D ────────────────────────────────────────────────────────

/// Generate a ring of spread directions around a source (MDAP helper) into
/// the caller's buffers, allocating nothing.
///
/// `spreadbase` is working memory, one entry per source of a ring (`num_src`,
/// at least one). `out` takes the `num_rings * num_src + 1` Cartesian unit
/// vectors; the last entry is the original source direction (central source).
fn spread_src_dirs_3d_into(
    az_rad: f32,
    el_rad: f32,
    spread_deg: f32,
    num_rings: usize,
    spreadbase: &mut [[f32; 3]],
    out: &mut [[f32; 3]],
) {
    let num_src = spreadbase.len();
    debug_assert_eq!(out.len(), num_rings * num_src + 1);
    let u = sph_to_cart(az_rad, el_rad);

    // Rodrigues rotation matrix R_θ around axis u, θ = 2π/num_src
    let theta = 2.0 * std::f32::consts::PI / num_src as f32;
    let sin_t = theta.sin();
    let cos_t = theta.cos();

    // u⊗u (outer product)
    let uxu = [
        [u[0] * u[0], u[0] * u[1], u[0] * u[2]],
        [u[0] * u[1], u[1] * u[1], u[1] * u[2]],
        [u[0] * u[2], u[1] * u[2], u[2] * u[2]],
    ];
    // [u]× (cross-product matrix)
    let ux = [[0.0, -u[2], u[1]], [u[2], 0.0, -u[0]], [-u[1], u[0], 0.0]];
    // R_θ[i][j] = sin_t * ux[i][j] + (1 - cos_t) * uxu[i][j] + cos_t * δ_ij
    let mut r = [[0.0f32; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            r[i][j] =
                sin_t * ux[i][j] + (1.0 - cos_t) * uxu[i][j] + if i == j { cos_t } else { 0.0 };
        }
    }

    // First spread base vector: perpendicular to u
    let first_base: [f32; 3] = if el_rad > std::f32::consts::FRAC_PI_2 - 0.01
        || el_rad < -(std::f32::consts::FRAC_PI_2 - 0.01)
    {
        [1.0, 0.0, 0.0] // near pole: use X axis
    } else {
        let u2 = [0.0f32, 0.0, 1.0];
        normalise3(cross3(u, u2))
    };

    // Build ring by repeated rotation
    spreadbase[0] = first_base;
    for ns in 1..num_src {
        let prev = spreadbase[ns - 1];
        spreadbase[ns] = [
            r[0][0] * prev[0] + r[0][1] * prev[1] + r[0][2] * prev[2],
            r[1][0] * prev[0] + r[1][1] * prev[1] + r[1][2] * prev[2],
            r[2][0] * prev[0] + r[2][1] * prev[1] + r[2][2] * prev[2],
        ];
    }

    // Squeeze ring to desired spread; build output
    let spread_rad = (spread_deg / 2.0) * std::f32::consts::PI / 180.0;
    let ring_rad = spread_rad / num_rings as f32;

    // Normalisation factor from first vector of first ring
    let tan_r = ring_rad.tan();
    let raw0 = [
        u[0] + spreadbase[0][0] * tan_r,
        u[1] + spreadbase[0][1] * tan_r,
        u[2] + spreadbase[0][2] * tan_r,
    ];
    let norm0 = (raw0[0] * raw0[0] + raw0[1] * raw0[1] + raw0[2] * raw0[2]).sqrt();
    let norm0 = if norm0 < 1e-30 { 1.0 } else { norm0 };

    for nr in 0..num_rings {
        let tan_ring = ((nr as f32 + 1.0) * ring_rad).tan();
        for ns in 0..num_src {
            let sb = spreadbase[ns];
            out[nr * num_src + ns] = [
                (u[0] + sb[0] * tan_ring) / norm0,
                (u[1] + sb[1] * tan_ring) / norm0,
                (u[2] + sb[2] * tan_ring) / norm0,
            ];
        }
    }

    // Append central source direction
    out[num_rings * num_src] = u;
}

// ── Dummy-speaker redistribution ─────────────────────────────────────────────

/// Move the gain assigned to dummy (virtual) speakers in a matched triangle
/// onto the real speakers of the same triangle, preserving total energy.
///
/// When the layout has no real speakers near ±90° elevation, dummy speakers are
/// injected at the poles so the convex-hull triangulation succeeds. Without
/// this redistribution, a source at (or near) a pole would land in a triangle
/// whose dummy vertex absorbs all of the gain, only to be silently dropped
/// when the gain matrix is trimmed back to the real-speaker count.
#[inline]
fn redistribute_dummy_in_triangle(g: [f32; 3], face: [usize; 3], is_dummy: &[bool]) -> [f32; 3] {
    let mask = [is_dummy[face[0]], is_dummy[face[1]], is_dummy[face[2]]];
    if !(mask[0] || mask[1] || mask[2]) {
        return g;
    }
    let dummy_sum: f32 = (0..3).filter(|i| mask[*i]).map(|i| g[i]).sum();
    let real_sum: f32 = (0..3).filter(|i| !mask[*i]).map(|i| g[i]).sum();
    let n_real_in_face = mask.iter().filter(|d| !**d).count();

    let mut out = [0.0_f32; 3];
    for i in 0..3 {
        if mask[i] {
            continue;
        }
        out[i] = if real_sum.abs() > 1e-30 {
            g[i] + dummy_sum * (g[i] / real_sum)
        } else if n_real_in_face > 0 {
            dummy_sum / n_real_in_face as f32
        } else {
            0.0
        };
    }
    out
}

/// Fold an out-of-hull direction onto the hull boundary: for each face, clamp
/// the raw inverse-matrix gains to ≥ 0 and score the candidate by how close the
/// direction those clamped gains actually radiate from (recovered through the
/// face's speaker matrix) lies to the requested one. The best-scoring candidate
/// wins, so content outside the speaker hull renders on the nearest boundary
/// edge/face instead of dropping to silence (issue #169).
///
/// Returns unit-energy gains over all speakers, at **full level** — there is no
/// attenuation based on how far outside the hull a direction lies. A direction
/// outside the hull cannot be reproduced *there*, but it must still be
/// reproduced at full level from the closest direction that can be. This
/// matches ITU-R BS.2127 §6.1.1, which makes full-sphere coverage a defining
/// property of a valid point-source panner, and §7.3.10, where out-of-range
/// positions clamp to the boundary at full gain ("the sum of the squares of the
/// loudspeaker gains will always be 1").
///
/// Contributions from several boundary faces are blended by `score^power`
/// rather than snapping to the single best face, which keeps the gain field
/// continuous at the poles where faces are equidistant. Note this is *not* how
/// the references get there: BS.2127 inserts a virtual loudspeaker and
/// downmixes it at 1/√n over the adjacent ring (available here as
/// [`OutOfHullMode::VirtualPoles`]), while Pulkki's own implementations snap
/// to one face (and are discontinuous below the hull as a result). Same level,
/// different image at steep angles — see docs/dsp-validation-report.md.
/// Cold path: runs only for directions no face contains — bed poses
/// behind/below sparse layouts and the out-of-hull cells of table generation.
///
/// Writes unit-energy gains into `acc` (fully overwritten; caller-provided so
/// the sweep loops allocate nothing per direction). Returns `false` when no
/// face faces the direction, in which case `acc` is all zeros.
fn fold_out_of_hull(
    u: [f32; 3],
    ls_groups: &[[usize; 3]],
    layout_inv_mtx: &[[f32; 9]],
    is_dummy: &[bool],
    power: f32,
    acc: &mut [f32],
) -> bool {
    acc.fill(0.0);
    let mut any = false;

    for (fi, face) in ls_groups.iter().enumerate() {
        if is_dummy[face[0]] || is_dummy[face[1]] || is_dummy[face[2]] {
            continue;
        }
        let inv = &layout_inv_mtx[fi];
        let c0 = (inv[0] * u[0] + inv[1] * u[1] + inv[2] * u[2]).max(0.0);
        let c1 = (inv[3] * u[0] + inv[4] * u[1] + inv[5] * u[2]).max(0.0);
        let c2 = (inv[6] * u[0] + inv[7] * u[1] + inv[8] * u[2]).max(0.0);
        let rms = (c0 * c0 + c1 * c1 + c2 * c2).sqrt();
        if rms <= 1e-20 {
            continue;
        }
        let Some(m) = inv3x3(inv) else { continue };
        let v = normalise3([
            m[0] * c0 + m[1] * c1 + m[2] * c2,
            m[3] * c0 + m[4] * c1 + m[5] * c2,
            m[6] * c0 + m[7] * c1 + m[8] * c2,
        ]);
        let score = dot3(u, v);
        if score <= 0.0 {
            continue;
        }
        // `score ∈ (0, 1]` so `powf` is well-defined for any `power ≥ 1`.
        let w = score.powf(power);
        acc[face[0]] += w * c0 / rms;
        acc[face[1]] += w * c1 / rms;
        acc[face[2]] += w * c2 / rms;
        any = true;
    }

    if !any {
        return false;
    }
    let norm: f32 = acc.iter().map(|g| g * g).sum::<f32>().sqrt();
    if norm <= 1e-20 {
        acc.fill(0.0);
        return false;
    }
    let inv_norm = 1.0 / norm;
    for g in acc.iter_mut() {
        *g *= inv_norm;
    }
    true
}

/// The original out-of-hull fold ([`OutOfHullMode::Fade`]), byte-faithful to
/// the pre-full-level-fix implementation: pick the single best-scoring
/// boundary face and return its clamped gains plus the fold-angle cosine as a
/// fade. The caller applies the fade and, on the pure-VBAP path, bypasses the
/// energy normalise so the fade survives — energy decays as cos²(fold angle).
fn fold_out_of_hull_argmax(
    u: [f32; 3],
    ls_groups: &[[usize; 3]],
    layout_inv_mtx: &[[f32; 9]],
    is_dummy: &[bool],
) -> Option<(usize, [f32; 3], f32)> {
    let mut best_score = f32::NEG_INFINITY;
    let mut best: Option<(usize, [f32; 3])> = None;
    for (fi, face) in ls_groups.iter().enumerate() {
        let inv = &layout_inv_mtx[fi];
        let c0 = (inv[0] * u[0] + inv[1] * u[1] + inv[2] * u[2]).max(0.0);
        let c1 = (inv[3] * u[0] + inv[4] * u[1] + inv[5] * u[2]).max(0.0);
        let c2 = (inv[6] * u[0] + inv[7] * u[1] + inv[8] * u[2]).max(0.0);
        let rms = (c0 * c0 + c1 * c1 + c2 * c2).sqrt();
        if rms <= 1e-30 {
            continue;
        }
        // Invert back to the face's speaker-direction matrix: the candidate's
        // radiated direction is the clamped-gain combination of the speakers.
        let Some(m) = inv3x3(inv) else { continue };
        let v = normalise3([
            m[0] * c0 + m[1] * c1 + m[2] * c2,
            m[3] * c0 + m[4] * c1 + m[5] * c2,
            m[6] * c0 + m[7] * c1 + m[8] * c2,
        ]);
        let score = dot3(u, v);
        if score > best_score {
            best_score = score;
            best = Some((
                fi,
                redistribute_dummy_in_triangle([c0 / rms, c1 / rms, c2 / rms], *face, is_dummy),
            ));
        }
    }
    if best_score <= 0.0 {
        return None;
    }
    best.map(|(fi, g)| (fi, g, best_score.min(1.0)))
}

/// Downmix any gain landed on virtual pole speakers onto their adjacent real
/// ring at `1/√n`, then silence the pole entries. Distribution is independent
/// of which triangle matched, so the field stays continuous across the pole.
#[inline]
fn downmix_dummy_rings(gains: &mut [f32], dummy_rings: &[DummyRing]) {
    for r in dummy_rings {
        let gd = gains[r.dummy];
        if gd > 0.0 {
            for &s in &r.ring {
                gains[s] += gd * r.weight;
            }
            gains[r.dummy] = 0.0;
        }
    }
}

// ── vbap3D ───────────────────────────────────────────────────────────────────

/// Spread members on each ring of the MDAP cloud, and the rings around a
/// source: the cloud `vbap3d` pans for a spread source.
const N_SPREAD_SRCS: usize = 8;
const N_RINGS: usize = 1;

/// The working memory of [`vbap3d_into`], sized once for a triangulation so
/// that panning a direction allocates nothing: one caller keeps one and hands
/// it back on every call.
pub struct Vbap3dScratch {
    /// One gain per effective speaker (the virtual poles and centres
    /// included), before the downmix and the normalise.
    gains: Vec<f32>,
    /// The out-of-hull fold's gains, as wide.
    fold_acc: Vec<f32>,
    /// The base vectors of the spread ring.
    spread_base: Vec<[f32; 3]>,
    /// The directions of the spread cloud's members, the source's last.
    spread_dirs: Vec<[f32; 3]>,
}

impl Vbap3dScratch {
    /// A scratch for a triangulation of `n_speakers` effective speakers (the
    /// length of its `is_dummy`).
    pub fn new(n_speakers: usize) -> Self {
        Self {
            gains: vec![0.0; n_speakers],
            fold_acc: vec![0.0; n_speakers],
            spread_base: vec![[0.0; 3]; N_SPREAD_SRCS],
            spread_dirs: vec![[0.0; 3]; N_RINGS * N_SPREAD_SRCS + 1],
        }
    }

    /// Resize for another triangulation. Never taken by a caller that keeps
    /// one scratch per layout; a scratch made for another layout is fitted
    /// here, once, rather than indexed out of bounds.
    #[cold]
    fn fit(&mut self, n_speakers: usize) {
        self.gains.resize(n_speakers, 0.0);
        self.fold_acc.resize(n_speakers, 0.0);
    }
}

/// Compute VBAP (or MDAP with spread) gains for one source direction into
/// `out`, on the caller's `scratch`: nothing is allocated.
///
/// `src_dir`: `[azimuth_deg, elevation_deg]`.
/// `ls_groups`: triangle indices into speakers.
/// `spread_deg`: spread in degrees; 0 = pure VBAP, >0 = MDAP.
/// `layout_inv_mtx`: per-triangle 3×3 inverse speaker matrices.
/// `is_dummy`: per-speaker flag, one per effective speaker of the
/// triangulation; when set, the speaker is a virtual pole inserted to make
/// the triangulation 3-D. In [`OutOfHullMode::Blend`] its gain is folded back
/// into the real speakers of the matched triangle; in
/// [`OutOfHullMode::VirtualPoles`] it is downmixed at `1/√n` over the pole's
/// adjacent ring (`dummy_rings`, precomputed by [`compute_dummy_rings`] — pass
/// `&[]` when `is_dummy` is all false). The virtual centres of coplanar faces
/// ([`Triangulation`]) are not flagged here: their gain always goes through
/// `dummy_rings`, in every mode.
///
/// `out` takes one gain per effective speaker, in the triangulation's order.
/// The virtual speakers come last: a caller that wants the real ones alone
/// passes a buffer as wide as the real layout. Entries of `out` past the
/// effective speakers are left untouched.
#[allow(clippy::too_many_arguments)] // C-port style signature, matches the rest of the module
pub fn vbap3d_into(
    src_dir: [f32; 2],
    ls_groups: &[[usize; 3]],
    spread_deg: f32,
    layout_inv_mtx: &[[f32; 9]],
    is_dummy: &[bool],
    mode: OutOfHullMode,
    dummy_rings: &[DummyRing],
    scratch: &mut Vbap3dScratch,
    out: &mut [f32],
) {
    let n_speakers = is_dummy.len();
    if scratch.gains.len() != n_speakers {
        scratch.fit(n_speakers);
    }
    let Vbap3dScratch {
        gains,
        fold_acc,
        spread_base,
        spread_dirs,
    } = scratch;
    let width = out.len().min(n_speakers);
    let out = &mut out[..width];
    let [az_deg, el_deg] = src_dir;

    // In VirtualPoles the pole gain is redistributed ring-wide after the face
    // pass, so the per-triangle fold must not touch it first.
    let per_triangle_fold = !matches!(mode, OutOfHullMode::VirtualPoles);
    // Legacy fade: the original argmax fold, with its cos² decay.
    let legacy_fade = matches!(mode, OutOfHullMode::Fade);
    // Out-of-hull directions cannot occur in VirtualPoles once the hull is
    // closed; the fold stays as a safety net (at the historical sharpness)
    // for the degenerate case where the pole triangulation failed.
    let fold_power = match mode {
        OutOfHullMode::Blend { power } => power.max(1.0),
        _ => OutOfHullMode::DEFAULT_BLEND_POWER,
    };

    if spread_deg > 0.1 {
        // MDAP
        let az_rad = az_deg * std::f32::consts::PI / 180.0;
        let el_rad = el_deg * std::f32::consts::PI / 180.0;

        spread_src_dirs_3d_into(
            az_rad,
            el_rad,
            spread_deg,
            N_RINGS,
            spread_base,
            spread_dirs,
        );

        gains.fill(0.0);

        for &u in spread_dirs.iter() {
            let mut hit = false;

            // Find the matching triangle and accumulate its gains. The
            // first face that holds the member is the one, as on the pure
            // path below: within the hit tolerance of a shared edge both
            // neighbours hold it, and summing both counted the member
            // twice — a step in the cloud's gains wherever a member
            // crossed an edge.
            for (fi, face) in ls_groups.iter().enumerate() {
                let inv = &layout_inv_mtx[fi];

                let g0 = inv[0] * u[0] + inv[1] * u[1] + inv[2] * u[2];
                let g1 = inv[3] * u[0] + inv[4] * u[1] + inv[5] * u[2];
                let g2 = inv[6] * u[0] + inv[7] * u[1] + inv[8] * u[2];

                let min_val = g0.min(g1).min(g2);
                if min_val > FACE_HIT_TOLERANCE {
                    let rms = (g0 * g0 + g1 * g1 + g2 * g2).sqrt();
                    if rms > 1e-30 {
                        let raw = [g0 / rms, g1 / rms, g2 / rms];
                        let gr = if per_triangle_fold {
                            redistribute_dummy_in_triangle(raw, *face, is_dummy)
                        } else {
                            raw
                        };
                        gains[face[0]] += gr[0];
                        gains[face[1]] += gr[1];
                        gains[face[2]] += gr[2];
                    }
                    hit = true;
                    break;
                }
            }

            // Out-of-hull spread source: fold onto the hull boundary so the
            // spread cloud keeps its below/behind-hull energy, at full
            // level like the non-spread path.
            //
            // Divergence worth recording: Pulkki's own spread path
            // (`additive_vbap` in his Pd external, and rvbap.c) guards its
            // accumulate with `if (gains_modified != 1)`, so an out-of-hull
            // spread member contributes *nothing*. Folding it in at full
            // weight is the opposite choice. It keeps a spread source's
            // energy constant as it crosses the hull boundary, which is
            // what the energy gate asserts, but it is not what Pulkki does.
            if !hit {
                if legacy_fade {
                    // Original behaviour: single argmax face, contribution
                    // faded by the fold angle so far-outside members
                    // contribute less to the mix.
                    if let Some((fi, gr, fade)) =
                        fold_out_of_hull_argmax(u, ls_groups, layout_inv_mtx, is_dummy)
                    {
                        let face = ls_groups[fi];
                        gains[face[0]] += gr[0] * fade;
                        gains[face[1]] += gr[1] * fade;
                        gains[face[2]] += gr[2] * fade;
                    }
                } else if fold_out_of_hull(
                    u,
                    ls_groups,
                    layout_inv_mtx,
                    is_dummy,
                    fold_power,
                    fold_acc,
                ) {
                    for (g, &add) in gains.iter_mut().zip(fold_acc.iter()) {
                        *g += add;
                    }
                }
            }
        }

        downmix_dummy_rings(gains, dummy_rings);

        // Energy-normalise and clamp to ≥ 0
        let gains_rms = gains.iter().map(|&g| g * g).sum::<f32>().sqrt();
        if gains_rms > 1e-30 {
            for (o, &g) in out.iter_mut().zip(gains.iter()) {
                *o = (g / gains_rms).max(0.0);
            }
        } else {
            out.fill(0.0);
        }
    } else {
        // Pure VBAP
        let az_rad = az_deg * std::f32::consts::PI / 180.0;
        let el_rad = el_deg * std::f32::consts::PI / 180.0;
        let u = sph_to_cart(az_rad, el_rad);

        gains.fill(0.0);
        let mut hit = false;

        'faces: for (fi, face) in ls_groups.iter().enumerate() {
            let inv = &layout_inv_mtx[fi];

            let g0 = inv[0] * u[0] + inv[1] * u[1] + inv[2] * u[2];
            let g1 = inv[3] * u[0] + inv[4] * u[1] + inv[5] * u[2];
            let g2 = inv[6] * u[0] + inv[7] * u[1] + inv[8] * u[2];

            let min_val = g0.min(g1).min(g2);
            if min_val > FACE_HIT_TOLERANCE {
                let rms = (g0 * g0 + g1 * g1 + g2 * g2).sqrt();
                if rms > 1e-30 {
                    let raw = [g0 / rms, g1 / rms, g2 / rms];
                    let gr = if per_triangle_fold {
                        redistribute_dummy_in_triangle(raw, *face, is_dummy)
                    } else {
                        raw
                    };
                    gains[face[0]] = gr[0];
                    gains[face[1]] = gr[1];
                    gains[face[2]] = gr[2];
                }
                hit = true;
                break 'faces;
            }
        }

        // Out-of-hull: no face contains the direction; fold onto the hull
        // boundary instead of leaving the source silent. In `Fade` the
        // folded gains bypass the energy normalise below so the cos fade
        // survives (the original behaviour); in `Blend` they take the
        // same normalise as every other path.
        let mut folded_faded = false;
        if !hit {
            if legacy_fade {
                if let Some((fi, gr, fade)) =
                    fold_out_of_hull_argmax(u, ls_groups, layout_inv_mtx, is_dummy)
                {
                    let face = ls_groups[fi];
                    gains[face[0]] = gr[0] * fade;
                    gains[face[1]] = gr[1] * fade;
                    gains[face[2]] = gr[2] * fade;
                    folded_faded = true;
                }
            } else if fold_out_of_hull(u, ls_groups, layout_inv_mtx, is_dummy, fold_power, fold_acc)
            {
                gains.copy_from_slice(fold_acc);
            }
        }

        if folded_faded {
            // The fade is the point here and the energy normalise below
            // is skipped for it, so the centre downmix — which adds
            // power to loudspeakers already playing — must not change
            // the power the folded gains came with. Nothing changes
            // when no centre has gain.
            let before: f32 = gains.iter().map(|g| g * g).sum();
            downmix_dummy_rings(gains, dummy_rings);
            let after: f32 = gains.iter().map(|g| g * g).sum();
            if after > 1e-30 && (after - before).abs() > 1e-12 {
                let k = (before / after).sqrt();
                for g in gains.iter_mut() {
                    *g *= k;
                }
            }
        } else {
            downmix_dummy_rings(gains, dummy_rings);
        }

        if folded_faded {
            // Preserve the fade: clamp only, no energy normalise.
            for (o, &g) in out.iter_mut().zip(gains.iter()) {
                *o = g.max(0.0);
            }
        } else {
            // Energy-normalise
            let gains_rms = gains.iter().map(|&g| g * g).sum::<f32>().sqrt();
            if gains_rms > 1e-30 {
                for (o, &g) in out.iter_mut().zip(gains.iter()) {
                    *o = (g / gains_rms).max(0.0);
                }
            } else {
                out.fill(0.0);
            }
        }
    }
}

/// Compute VBAP (or MDAP with spread) gains for a batch of source directions:
/// [`vbap3d_into`] for each, on one working memory.
///
/// `src_dirs`: `[azimuth_deg, elevation_deg]` per source direction.
/// `n_speakers`: total number of speakers (gains vector length), the length
/// of `is_dummy`.
/// The other arguments are [`vbap3d_into`]'s.
///
/// Returns a flat `[n_sources × n_speakers]` gain matrix.
#[allow(clippy::too_many_arguments)] // C-port style signature, matches the rest of the module
pub fn vbap3d(
    src_dirs: &[[f32; 2]],
    n_speakers: usize,
    ls_groups: &[[usize; 3]],
    spread_deg: f32,
    layout_inv_mtx: &[[f32; 9]],
    is_dummy: &[bool],
    mode: OutOfHullMode,
    dummy_rings: &[DummyRing],
) -> Vec<f32> {
    debug_assert_eq!(is_dummy.len(), n_speakers);
    let mut gain_mtx = vec![0.0f32; src_dirs.len() * n_speakers];
    if n_speakers == 0 {
        return gain_mtx;
    }
    // One working memory for the whole sweep: nothing is allocated per
    // direction.
    let mut scratch = Vbap3dScratch::new(n_speakers);
    for (&src_dir, out) in src_dirs.iter().zip(gain_mtx.chunks_exact_mut(n_speakers)) {
        vbap3d_into(
            src_dir,
            ls_groups,
            spread_deg,
            layout_inv_mtx,
            is_dummy,
            mode,
            dummy_rings,
            &mut scratch,
            out,
        );
    }
    gain_mtx
}

// ── generateVBAPgainTable3D ──────────────────────────────────────────────────

/// Build a complete VBAP gain table over an azimuth × elevation grid.
///
/// Returns `(gtable, n_gtable, n_triangles)` where:
/// - `gtable[dir_idx * n_speakers + spk_idx]` is the gain for that direction/speaker pair
/// - `n_gtable = N_azi × N_el`
/// - `n_triangles` is the number of valid Delaunay triangles found
///
/// `ls_dirs_deg`: speaker directions `[az, el]` in degrees.
/// `az_res_deg` / `el_res_deg`: grid resolution.
/// `omit_large_triangles`: filter faces with edge ≥ 180°.
/// `enable_dummies`: add virtual ±90° elevation speakers only if triangulation
/// of the real layout fails (or, in [`OutOfHullMode::VirtualPoles`], at any
/// uncovered pole). Coplanar hull faces are always closed around a virtual
/// centre ([`Triangulation`]).
/// `spread`: spread in degrees (0 = pure VBAP, >0 = MDAP).
/// `mode`: out-of-hull rendering mode (see [`OutOfHullMode`]).
pub fn generate_vbap_gain_table_3d(
    ls_dirs_deg: &[[f32; 2]],
    az_res_deg: i32,
    el_res_deg: i32,
    omit_large_triangles: bool,
    enable_dummies: bool,
    spread: f32,
    mode: OutOfHullMode,
) -> Option<(Vec<f32>, usize, usize)> {
    let n_az = ((360.0 / az_res_deg as f32) + 1.5) as usize;
    let n_el = ((180.0 / el_res_deg as f32) + 1.5) as usize;

    // Build source direction grid [-180:az_res:180] × [-90:el_res:90]
    let mut src_dirs: Vec<[f32; 2]> = Vec::with_capacity(n_az * n_el);
    for el_i in 0..n_el {
        let el = -90.0 + el_i as f32 * el_res_deg as f32;
        for az_i in 0..n_az {
            let az = -180.0 + az_i as f32 * az_res_deg as f32;
            src_dirs.push([az, el]);
        }
    }

    let n_real = ls_dirs_deg.len();
    let tri = prepare_triangulation(
        ls_dirs_deg,
        omit_large_triangles,
        enable_dummies,
        mode,
        &ListenerLayer::default(),
    )?;
    let layout_inv_mtx = invert_ls_mtx_3d(&tri.u_spkr, &tri.ls_groups);
    let dummy_rings = tri.downmix_rings(mode);

    let n_eff = tri.dirs.len();
    let n_triangles = tri.ls_groups.len();
    let n_points = n_az * n_el;

    // Compute gains for all grid directions (using effective speaker count)
    let mut gtable = vbap3d(
        &src_dirs,
        n_eff,
        &tri.ls_groups,
        spread,
        &layout_inv_mtx,
        &tri.is_dummy,
        mode,
        &dummy_rings,
    );

    // Strip dummy speaker columns — shrink each row from n_eff to n_real
    if n_eff > n_real {
        let mut trimmed = vec![0.0f32; n_points * n_real];
        for i in 0..n_points {
            trimmed[i * n_real..(i + 1) * n_real]
                .copy_from_slice(&gtable[i * n_eff..i * n_eff + n_real]);
        }
        gtable = trimmed;
    }

    Some((gtable, n_points, n_triangles))
}
