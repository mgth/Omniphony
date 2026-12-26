use anyhow::Result;

use super::{
    BackendCapabilities, GainModel, GainScratch, NeighbourHint, RenderRequest, foreign_scratch,
    normalize_to_unit_energy,
};
use crate::spatial_vbap::DistanceMetric;
use crate::speaker_layout::SpeakerLayout;

/// Largest distance from the cube centre under each metric, used to normalise the
/// blend curve's X axis to `[0, 1]`. Chebyshev reaches 1 on the cube surface;
/// spherical (Euclidean) reaches the cube diagonal √3 at a corner.
pub fn hybrid_max_distance(metric: DistanceMetric) -> f32 {
    match metric {
        DistanceMetric::Chebyshev => 1.0,
        DistanceMetric::Spherical => 3.0_f32.sqrt(),
    }
}

/// Backend that blends two other gain models ("external" and "internal") as a
/// function of the source's normalised distance from the centre of the cube.
///
/// For each query both inner models are evaluated, the blend ratio `r` is read
/// from [`BlendCurve`] at the normalised distance, and the per-speaker gains are
/// mixed as `gain[i] = (1 - r) * internal[i] + r * external[i]` before being
/// renormalised to unit energy. `r = 1` means 100 % external, `r = 0` means
/// 100 % internal.
pub struct HybridBackend {
    external: Box<dyn GainModel>,
    internal: Box<dyn GainModel>,
    curve: BlendCurve,
    metric: DistanceMetric,
    max_distance: f32,
}

/// What a caller of [`HybridBackend`] holds: the external model's gains while
/// they are blended into the internal model's, and the scratch of each.
struct HybridScratch {
    external_gains: Vec<f32>,
    external: GainScratch,
    internal: GainScratch,
}

impl HybridBackend {
    pub fn new(
        external: Box<dyn GainModel>,
        internal: Box<dyn GainModel>,
        curve: BlendCurve,
        metric: DistanceMetric,
    ) -> Self {
        debug_assert_eq!(
            external.speaker_count(),
            internal.speaker_count(),
            "hybrid inner backends must share the same speaker count"
        );
        Self {
            external,
            internal,
            curve,
            metric,
            max_distance: hybrid_max_distance(metric),
        }
    }

    pub fn speaker_count(&self) -> usize {
        self.internal.speaker_count()
    }

    /// The working memory of one caller: see [`HybridScratch`].
    pub fn new_scratch(&self) -> GainScratch {
        GainScratch::new(HybridScratch {
            external_gains: vec![0.0; self.external.speaker_count()],
            external: self.external.new_scratch(),
            internal: self.internal.new_scratch(),
        })
    }

    pub fn compute_gains(&self, req: &RenderRequest, scratch: &mut GainScratch, out: &mut [f32]) {
        let Some(scratch) = scratch.state::<HybridScratch>() else {
            return foreign_scratch(out);
        };
        self.external
            .compute_gains(req, &mut scratch.external, &mut scratch.external_gains);
        self.internal.compute_gains(req, &mut scratch.internal, out);
        self.blend(req, &scratch.external_gains, out);
    }

    /// Blend `external` into `gains`, which holds the internal model's.
    fn blend(&self, req: &RenderRequest, external: &[f32], gains: &mut [f32]) {
        // Distance on the raw ADM position, normalised by the metric's maximum
        // (Chebyshev: 1 on the cube surface; spherical: √3 at a corner), so the
        // blend curve's X axis stays in [0, 1] regardless of metric.
        let distance = self.metric.measure(req.adm_position.map(|v| v as f32));
        let normalized = if self.max_distance > 0.0 {
            (distance / self.max_distance).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let ratio = self.curve.eval(normalized);

        // The two inner models share the layout; were one narrower, the
        // speakers it lacks are silent, not left on the internal gains.
        let count = gains.len().min(external.len());
        gains[count..].fill(0.0);
        let mut energy = 0.0f32;
        for (gain, &external) in gains.iter_mut().zip(external) {
            let mixed = (1.0 - ratio) * *gain + ratio * external;
            *gain = mixed;
            energy += mixed * mixed;
        }

        // A weighted average of two unit-energy vectors is generally not
        // unit-energy (it dips toward the middle of the crossfade), so we
        // renormalise to keep loudness stable across the blend.
        normalize_to_unit_energy(gains, energy);
    }

    pub fn save_to_file(
        &self,
        _path: &std::path::Path,
        _speaker_layout: &SpeakerLayout,
    ) -> Result<()> {
        Err(anyhow::anyhow!(
            "the hybrid backend holds no table: `orender generate-vbap` exports them"
        ))
    }
}

impl GainModel for HybridBackend {
    fn backend_id(&self) -> &'static str {
        "hybrid"
    }

    fn backend_label(&self) -> &'static str {
        "Hybrid"
    }

    fn capabilities(&self) -> BackendCapabilities {
        // The hybrid backend itself only composes two inner models; the inner
        // models consume the per-request content fields (distance model, spread,
        // …) directly, so we don't advertise those capabilities here.
        BackendCapabilities {
            supports_realtime: true,
            supports_precomputed_polar: true,
            supports_precomputed_cartesian: true,
            supports_position_interpolation: true,
            supports_distance_model: false,
            supports_spread: false,
            supports_spread_from_distance: false,
            supports_event_size: false,
            supports_distance_diffuse: false,
            supports_table_export: false,
        }
    }

    fn speaker_count(&self) -> usize {
        HybridBackend::speaker_count(self)
    }

    fn new_scratch(&self) -> GainScratch {
        HybridBackend::new_scratch(self)
    }

    fn compute_gains(&self, req: &RenderRequest, scratch: &mut GainScratch, out: &mut [f32]) {
        HybridBackend::compute_gains(self, req, scratch, out)
    }

    fn compute_gains_with_hint(
        &self,
        req: &RenderRequest,
        hint: &mut NeighbourHint,
        scratch: &mut GainScratch,
        out: &mut [f32],
    ) {
        let Some(scratch) = scratch.state::<HybridScratch>() else {
            return foreign_scratch(out);
        };
        // The external model claims its hint slots first, at every cell.
        self.external.compute_gains_with_hint(
            req,
            hint,
            &mut scratch.external,
            &mut scratch.external_gains,
        );
        self.internal
            .compute_gains_with_hint(req, hint, &mut scratch.internal, out);
        self.blend(req, &scratch.external_gains, out);
    }

    fn save_to_file(&self, path: &std::path::Path, speaker_layout: &SpeakerLayout) -> Result<()> {
        HybridBackend::save_to_file(self, path, speaker_layout)
    }
}

/// Blend curve mapping a normalised distance `x ∈ [0, 1]` to a blend ratio
/// `y ∈ [0, 1]`. Points are kept sorted by `x` and act as anchors; `smoothing`
/// (0 = piecewise-linear, 1 = full Catmull-Rom spline through the points) blends
/// the linear interpolation with a cubic spline. Evaluation clamps to the first
/// / last point outside the defined range.
#[derive(Debug, Clone)]
pub struct BlendCurve {
    points: Vec<[f32; 2]>,
    smoothing: f32,
}

impl BlendCurve {
    /// Build a curve from `(x, y)` control points and a `smoothing` amount in
    /// `[0, 1]`. Points are sorted by `x` and both axes are clamped to `[0, 1]`.
    /// An empty input falls back to the default linear ramp.
    pub fn new(mut points: Vec<[f32; 2]>, smoothing: f32) -> Self {
        for point in &mut points {
            point[0] = point[0].clamp(0.0, 1.0);
            point[1] = point[1].clamp(0.0, 1.0);
        }
        points.sort_by(|a, b| a[0].total_cmp(&b[0]));
        if points.is_empty() {
            return Self {
                smoothing: smoothing.clamp(0.0, 1.0),
                ..Self::default()
            };
        }
        Self {
            points,
            smoothing: smoothing.clamp(0.0, 1.0),
        }
    }

    /// Evaluate the curve at the given normalised distance.
    ///
    /// `smoothing` blends the piecewise-linear curve (passes through the control
    /// points) with an approximating quadratic B-spline (corner cutting): the
    /// control points become handles, the smooth curve is tangent to each
    /// segment at its midpoint. A segment adjacent to a point therefore yields a
    /// horizontal tangent there when that segment is horizontal.
    #[inline]
    pub fn eval(&self, x: f32) -> f32 {
        let points = &self.points;
        // `new()` guarantees a non-empty point set; endpoints are interpolated.
        if x <= points[0][0] {
            return points[0][1];
        }
        let last = points.len() - 1;
        if x >= points[last][0] {
            return points[last][1];
        }
        omniphony_geometry::f32::blend_curve_y(points, self.smoothing, x)
    }

    pub fn points(&self) -> &[[f32; 2]] {
        &self.points
    }
}

impl Default for BlendCurve {
    fn default() -> Self {
        Self {
            points: vec![[0.0, 0.0], [1.0, 1.0]],
            smoothing: 0.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render_backend::{BarycenterBackend, ExperimentalDistanceBackend};

    fn request(position: [f64; 3]) -> RenderRequest {
        RenderRequest {
            adm_position: position,
            event_size: [0.0, 0.0, 0.0],
            room_ratio: [1.0, 1.0, 1.0],
            room_ratio_rear: 1.0,
            room_ratio_lower: 1.0,
            room_ratio_center_blend: 0.0,
            use_distance_diffuse: false,
            diffuse_mirror_axes: crate::spatial_vbap::MirrorAxes::default(),
            distance_diffuse_threshold: 1.0,
            distance_diffuse_curve: 1.0,
            distance_model: crate::spatial_vbap::DistanceModel::None,
        }
    }

    fn speakers() -> Vec<[f32; 3]> {
        vec![
            [-1.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, -1.0, 0.0],
        ]
    }

    fn hybrid(curve: BlendCurve) -> HybridBackend {
        HybridBackend::new(
            Box::new(ExperimentalDistanceBackend::new(
                speakers(),
                crate::live_params::ExperimentalDistanceLiveParams::default(),
            )),
            Box::new(BarycenterBackend::new(speakers(), 0.0)),
            curve,
            crate::spatial_vbap::DistanceMetric::Chebyshev,
        )
    }

    #[test]
    fn curve_eval_clamps_and_interpolates() {
        let curve = BlendCurve::new(vec![[0.0, 0.2], [0.5, 0.8], [1.0, 0.4]], 0.0);
        assert!((curve.eval(-1.0) - 0.2).abs() < 1e-6);
        assert!((curve.eval(0.0) - 0.2).abs() < 1e-6);
        assert!((curve.eval(0.25) - 0.5).abs() < 1e-6);
        assert!((curve.eval(0.5) - 0.8).abs() < 1e-6);
        assert!((curve.eval(2.0) - 0.4).abs() < 1e-6);
    }

    #[test]
    fn curve_smoothing_cuts_corners_and_keeps_endpoints() {
        let points = vec![[0.0, 0.2], [0.5, 0.8], [1.0, 0.4]];
        let smooth = BlendCurve::new(points, 1.0);
        // Endpoints are still interpolated.
        assert!((smooth.eval(0.0) - 0.2).abs() < 1e-6);
        assert!((smooth.eval(1.0) - 0.4).abs() < 1e-6);
        // The interior point is now a handle: the corner-cutting curve does NOT
        // pass through it (it is pulled toward, but short of, 0.8).
        let mid = smooth.eval(0.5);
        assert!(mid < 0.8 - 1e-2 && mid > 0.5, "mid={mid}");
        // Output stays within [0, 1] across the whole range.
        for i in 0..=100 {
            let y = smooth.eval(i as f32 / 100.0);
            assert!((0.0..=1.0).contains(&y), "y={y} out of range");
        }
    }

    #[test]
    fn horizontal_segment_yields_horizontal_tangent_when_smoothed() {
        // Flat then ramp: at full smoothing the midpoint of the flat segment
        // stays flat (≈ its endpoints' height) rather than bending early.
        let smooth = BlendCurve::new(vec![[0.0, 0.0], [0.5, 0.0], [1.0, 1.0]], 1.0);
        // Quarter of the way along the horizontal segment the curve is still ~0.
        assert!(smooth.eval(0.125).abs() < 1e-3, "{}", smooth.eval(0.125));
    }

    #[test]
    fn constant_zero_curve_matches_internal() {
        let position = [0.3, 0.1, 0.2];
        let blended =
            hybrid(BlendCurve::new(vec![[0.0, 0.0], [1.0, 0.0]], 0.0)).gains_at(&request(position));
        let internal = BarycenterBackend::new(speakers(), 0.0).gains_at(&request(position));
        for (a, b) in blended.iter().zip(internal.iter()) {
            assert!((a - b).abs() < 1e-5, "{a} vs {b}");
        }
    }

    #[test]
    fn constant_one_curve_matches_external() {
        let position = [0.3, 0.1, 0.2];
        let blended =
            hybrid(BlendCurve::new(vec![[0.0, 1.0], [1.0, 1.0]], 0.0)).gains_at(&request(position));
        let external = ExperimentalDistanceBackend::new(
            speakers(),
            crate::live_params::ExperimentalDistanceLiveParams::default(),
        )
        .gains_at(&request(position));
        for (a, b) in blended.iter().zip(external.iter()) {
            assert!((a - b).abs() < 1e-5, "{a} vs {b}");
        }
    }

    #[test]
    fn hint_reaches_each_inner_model_separately() {
        let inner = |localize| Box::new(BarycenterBackend::new(speakers(), localize));
        let hybrid = HybridBackend::new(
            inner(0.5),
            inner(0.0),
            BlendCurve::new(vec![[0.0, 0.5], [1.0, 0.5]], 0.0),
            crate::spatial_vbap::DistanceMetric::Chebyshev,
        );
        let (external, internal) = (inner(0.5), inner(0.0));

        let mut hint = NeighbourHint::new();
        let mut external_hint = NeighbourHint::new();
        let mut internal_hint = NeighbourHint::new();
        for step in 0..10 {
            let req = request([-0.6 + 0.13 * step as f64, 0.2, 0.0]);
            for hint in [&mut hint, &mut external_hint, &mut internal_hint] {
                hint.begin_cell();
            }
            let count = hybrid.speaker_count();
            let mut blended = vec![0.0f32; count];
            GainModel::compute_gains_with_hint(
                &hybrid,
                &req,
                &mut hint,
                &mut hybrid.new_scratch(),
                &mut blended,
            );
            let mut external_gains = vec![0.0f32; count];
            external.compute_gains_with_hint(
                &req,
                &mut external_hint,
                &mut external.new_scratch(),
                &mut external_gains,
            );
            let mut expected = vec![0.0f32; count];
            internal.compute_gains_with_hint(
                &req,
                &mut internal_hint,
                &mut internal.new_scratch(),
                &mut expected,
            );
            hybrid.blend(&req, &external_gains, &mut expected);
            for (a, b) in blended.iter().zip(expected.iter()) {
                assert!(a.to_bits() == b.to_bits(), "step {step}: {a} vs {b}");
            }
        }
    }

    #[test]
    fn build_precomputed_cartesian_with_vbap_inner_completes() {
        use crate::render_backend::{
            EffectiveEvaluationMode, EvaluationBuildConfig, VbapBackend,
            build_prepared_render_engine,
        };
        use crate::spatial_vbap::VbapPanner;

        let positions = [[-30.0, 0.0], [30.0, 0.0], [-110.0, 0.0], [110.0, 0.0]];
        let panner = VbapPanner::new(&positions, 5, 5, 0.0, Default::default())
            .expect("vbap panner")
            .with_negative_z(true);
        let external: Box<dyn GainModel> = Box::new(VbapBackend::new(
            panner,
            crate::render_backend::VbapSpreadParams::default(),
        ));
        let internal: Box<dyn GainModel> = Box::new(BarycenterBackend::new(speakers(), 0.0));
        let model: Box<dyn GainModel> = Box::new(HybridBackend::new(
            external,
            internal,
            BlendCurve::default(),
            crate::spatial_vbap::DistanceMetric::Chebyshev,
        ));

        let config = EvaluationBuildConfig {
            request_template: request([0.0, 0.0, 0.0]),
            position_interpolation: true,
            cartesian: crate::render_backend::CartesianEvaluationConfig {
                x_size: 9,
                y_size: 9,
                z_size: 5,
                z_neg_size: 0,
            },
            polar: crate::render_backend::PolarEvaluationConfig {
                azimuth_values: 8,
                elevation_values: 5,
                distance_values: 4,
                distance_max: 1.0,
                allow_negative_z: false,
            },
            distance_model_metric: crate::spatial_vbap::DistanceMetric::default(),
            distance_diffuse_metric: crate::spatial_vbap::DistanceMetric::default(),
            object_size_intervals: 0,
            object_size_mode: crate::render_backend::SizeToSpreadMode::default(),
        };

        let engine = build_prepared_render_engine(
            model,
            EffectiveEvaluationMode::PrecomputedCartesian,
            &config,
        )
        .expect("build hybrid engine");
        assert_eq!(engine.speaker_count(), 4);
    }

    #[test]
    fn blend_renormalises_energy() {
        // Halfway blend between two distinct backends still yields unit energy.
        let blended = hybrid(BlendCurve::new(vec![[0.0, 0.5], [1.0, 0.5]], 0.0))
            .gains_at(&request([0.3, 0.1, 0.2]));
        let energy: f32 = blended.iter().map(|gain| gain * gain).sum();
        assert!((energy - 1.0).abs() < 1e-4, "energy={energy}");
    }
}
