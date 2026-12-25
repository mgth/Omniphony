mod band_gains;
mod barycenter_backend;
mod degenerate_vbap_backend;
mod distance_attenuation;
mod distance_diffuse;
mod evaluation_artifact;
mod experimental_distance_backend;
mod gain_scratch;
mod hybrid_backend;
mod neighbour_hint;
mod room_transform;
pub mod size_to_spread;
mod vbap_backend;
mod volumetric_backend;

use crate::spatial_vbap::{DistanceModel, adm_to_spherical};
use crate::speaker_layout::SpeakerLayout;
use anyhow::Result;
use rayon::prelude::*;
use serde::Serialize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub use band_gains::BandGains;
pub use barycenter_backend::{BarycenterBackend, BarycenterLiveParams};
pub use degenerate_vbap_backend::DegenerateVbapBackend;
use distance_attenuation::DistanceAttenuatedModel;
use distance_diffuse::DistanceDiffuseModel;
pub use evaluation_artifact::{
    BackendRestoreSnapshot, SerializedEvaluationMode, build_backend_restore_snapshot,
};
pub use experimental_distance_backend::{
    ExperimentalDistanceBackend, ExperimentalDistanceLiveParams,
};
pub use gain_scratch::{GainScratch, foreign_scratch};
pub use hybrid_backend::{BlendCurve, HybridBackend};
pub use neighbour_hint::{HintSlot, NeighbourHint};
pub use room_transform::room_scaled_position;
pub use size_to_spread::{SizeToSpreadMode, reduce_size_to_spread};
pub(crate) use vbap_backend::VbapHullParams;
pub use vbap_backend::{VbapBackend, VbapSpreadParams};
pub use volumetric_backend::{
    CentralDistribution, LoudspeakerSurface, VolumetricBackend, VolumetricParams,
};

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct BackendCapabilities {
    pub supports_realtime: bool,
    pub supports_precomputed_polar: bool,
    pub supports_precomputed_cartesian: bool,
    pub supports_position_interpolation: bool,
    pub supports_distance_model: bool,
    pub supports_spread: bool,
    pub supports_spread_from_distance: bool,
    /// True when the backend consumes per-event object size (anisotropic
    /// w/d/h triplet) in addition to or instead of the global spread params.
    pub supports_event_size: bool,
    pub supports_distance_diffuse: bool,
    pub supports_table_export: bool,
}

/// Canonical id for a built-in backend, accepting the legacy aliases that older
/// configs and OSC clients may still send (`"barycentre"`, `"distance"`,
/// `"distance_based"`). Returns `None` for anything that is not a shipped
/// built-in; callers then fall back to the
/// [`BackendRegistry`](crate::backend_registry::BackendRegistry) to resolve
/// contributor-registered backend ids.
pub fn canonical_builtin_backend_id(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "vbap" => Some("vbap"),
        "volumetric" => Some("volumetric"),
        "barycenter" | "barycentre" => Some("barycenter"),
        "experimental_distance" | "distance" | "distance_based" => Some("experimental_distance"),
        "hybrid" => Some("hybrid"),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectiveEvaluationMode {
    Realtime,
    PrecomputedPolar,
    PrecomputedCartesian,
}

impl EffectiveEvaluationMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Realtime => "realtime",
            Self::PrecomputedPolar => "precomputed_polar",
            Self::PrecomputedCartesian => "precomputed_cartesian",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RenderRequest {
    pub adm_position: [f64; 3],
    /// Per-event object size (w, d, h) ∈ [0, 1]³. `[0, 0, 0]` for a point
    /// source or when no size information is available.
    ///
    /// This is the only spread-related input that stays on the request: it is
    /// genuine per-object metadata that varies frame to frame. The spread
    /// *tuning* (min/max, distance ramp, size→scalar policy) is baked into the
    /// backend at build time from the generic param bag — see
    /// [`crate::render_backend::VbapSpreadParams`]. Because object-size spread is
    /// resolved live from this field, it is honoured only in realtime evaluation;
    /// the precomputed (sampled) modes index on position alone and therefore
    /// freeze it at the build-time `event_size`.
    pub event_size: [f32; 3],
    pub room_ratio: [f32; 3],
    pub room_ratio_rear: f32,
    pub room_ratio_lower: f32,
    pub room_ratio_center_blend: f32,
    pub use_distance_diffuse: bool,
    pub distance_diffuse_threshold: f32,
    pub distance_diffuse_curve: f32,
    /// ADM axes negated to build the diffuse mirror image. See
    /// [`crate::spatial_vbap::MirrorAxes`].
    pub diffuse_mirror_axes: crate::spatial_vbap::MirrorAxes,
    pub distance_model: DistanceModel,
}

#[derive(Clone, Copy)]
pub struct CartesianEvaluationConfig {
    pub x_size: usize,
    pub y_size: usize,
    pub z_size: usize,
    pub z_neg_size: usize,
}

impl CartesianEvaluationConfig {
    /// The positions its table is sampled at, along each axis.
    pub(crate) fn cells(&self) -> [usize; 3] {
        [
            self.x_size.max(2),
            self.y_size.max(2),
            self.z_size.max(2).saturating_add(self.z_neg_size),
        ]
    }
}

#[derive(Clone, Copy)]
pub struct PolarEvaluationConfig {
    pub azimuth_values: usize,
    pub elevation_values: usize,
    pub distance_values: usize,
    pub distance_max: f32,
    pub allow_negative_z: bool,
}

impl PolarEvaluationConfig {
    /// The positions its table is sampled at, along each axis.
    pub(crate) fn cells(&self) -> [usize; 3] {
        [
            self.azimuth_values.max(2),
            self.elevation_values.max(2),
            self.distance_values.max(2),
        ]
    }
}

#[derive(Clone, Copy)]
pub struct EvaluationBuildConfig {
    pub request_template: RenderRequest,
    pub position_interpolation: bool,
    pub cartesian: CartesianEvaluationConfig,
    pub polar: PolarEvaluationConfig,
    /// Metric used to reduce a position to a scalar distance for the distance
    /// model and distance diffuse output stages (Spherical / Chebyshev).
    pub distance_model_metric: crate::spatial_vbap::DistanceMetric,
    pub distance_diffuse_metric: crate::spatial_vbap::DistanceMetric,
    /// Number of object-size *intervals* to precompute. `0` (default) bakes a
    /// single table at the build-time `event_size` (object size honoured only in
    /// realtime). `N >= 1` builds `N + 1` tables at isotropic sizes `s_i = i / N`
    /// and interpolates between them at read time, so the precomputed modes
    /// honour object size. Only meaningful for backends whose capabilities report
    /// `supports_event_size`. See [`SizeInterpolatingEvaluator`].
    pub object_size_intervals: usize,
    /// Policy used to reduce a `(w, d, h)` object-size triplet to the scalar that
    /// indexes the size tables at read time (see [`reduce_size_to_spread`]).
    pub object_size_mode: SizeToSpreadMode,
}

/// A gain model maps an object position (plus live render parameters) to a
/// per-speaker gain vector. Implement this trait to add a render backend.
///
/// # Hot-path contract for [`compute_gains`](GainModel::compute_gains)
///
/// `compute_gains` runs in the realtime audio thread, once per object per band
/// per frame. To keep that thread glitch-free, an implementation MUST:
///
/// - **not panic** — write a best-effort gain vector instead (e.g. zeros);
/// - **not allocate** on the heap, lock, or block;
/// - write every one of the [`speaker_count`](GainModel::speaker_count) gains
///   of `out`, all finite. `out` arrives holding whatever the caller last had
///   there, not zeros: a gain left unwritten is a stale one.
///
/// Do any expensive setup (triangulation, lookup tables, caches) when the model
/// is built, not here, and size any working memory in
/// [`new_scratch`](GainModel::new_scratch). As a safety net the engine
/// smoke-tests every freshly built backend on a few reference positions on the
/// build thread: a model that panics, leaves a gain unwritten or writes a
/// non-finite one is rejected at topology build time (surfaced to Studio as a
/// recompute error) rather than crashing the audio thread — but that guard only
/// catches the build-time probe, so honouring the contract above is still
/// required for correct realtime behaviour.
pub trait GainModel: Send + Sync + 'static {
    fn backend_id(&self) -> &'static str;
    fn backend_label(&self) -> &'static str;
    fn capabilities(&self) -> BackendCapabilities;
    fn speaker_count(&self) -> usize;
    /// The working memory a caller needs to evaluate this model, sized for
    /// its layout: see [`GainScratch`]. Called off the render thread, once
    /// per caller. The default is for a model that needs none.
    fn new_scratch(&self) -> GainScratch {
        GainScratch::none()
    }
    /// Write the gains for `req` into `out`, one per speaker:
    /// `out.len() == self.speaker_count()`. `scratch` is one this model made
    /// ([`new_scratch`](GainModel::new_scratch)).
    fn compute_gains(&self, req: &RenderRequest, scratch: &mut GainScratch, out: &mut [f32]);
    /// [`compute_gains`](GainModel::compute_gains) for a precomputed table
    /// build, which evaluates the cells of a row one after the other and hands
    /// in what the previous cell left in `hint` (see [`NeighbourHint`]).
    ///
    /// Optional: the default ignores the hint. A model that uses it must stay a
    /// pure function of the request and of the hint, so that a table is the
    /// same on every build. A model that wraps other models forwards the hint to
    /// them. Never called from the realtime path.
    fn compute_gains_with_hint(
        &self,
        req: &RenderRequest,
        hint: &mut NeighbourHint,
        scratch: &mut GainScratch,
        out: &mut [f32],
    ) {
        let _ = hint;
        self.compute_gains(req, scratch, out)
    }
    /// The gains for `req` in a vector of their own, computed on a scratch of
    /// their own: for tests, tools and one-off queries. It allocates both, so
    /// never on the render path.
    fn gains_at(&self, req: &RenderRequest) -> Vec<f32> {
        let mut gains = vec![0.0; self.speaker_count()];
        self.compute_gains(req, &mut self.new_scratch(), &mut gains);
        gains
    }
    fn save_to_file(&self, path: &std::path::Path, speaker_layout: &SpeakerLayout) -> Result<()>;
}

/// Scale `gains` to unit energy given `energy`, their `Σ g²` (callers usually
/// accumulate it while filling them): every gain is divided by `√energy`. A
/// set whose energy is at most `1e-12` is left untouched, so silence stays
/// silence instead of blowing up.
#[inline]
pub fn normalize_to_unit_energy(gains: &mut [f32], energy: f32) {
    if energy > 1e-12 {
        let norm = energy.sqrt();
        for gain in gains.iter_mut() {
            *gain /= norm;
        }
    }
}

/// Sample `model` over `rows × cells_per_row` positions into a flat
/// `[row][cell][speaker]` gain table.
///
/// Sampling the gain model over the whole grid dominates engine startup, and it
/// runs once per render backend. Rows are independent and `GainModel` is `Sync`,
/// so they are evaluated in parallel. Inside a row the cells are evaluated in
/// order, each handing a [`NeighbourHint`] to the next and the first starting
/// from an empty one: the table is the same for any number of threads.
///
/// The model writes each cell's gains straight into the table.
fn sample_rows(
    model: &dyn GainModel,
    template: RenderRequest,
    rows: usize,
    cells_per_row: usize,
    position: impl Fn(usize, usize) -> [f64; 3] + Sync,
) -> Vec<f32> {
    let speaker_count = model.speaker_count();
    let row_len = cells_per_row * speaker_count;
    let mut gains = vec![0.0f32; rows * row_len];
    if row_len == 0 {
        return gains;
    }
    // Give up a background time slice roughly every 128 cells,
    // always at a row boundary so the neighbour walk stays intact.
    let rows_per_yield = (128 / cells_per_row).max(1);
    crate::background_pool::install(|| {
        gains.par_chunks_mut(row_len).enumerate().for_each_init(
            // One scratch and one hint per worker, not per row.
            || (model.new_scratch(), NeighbourHint::new()),
            |(scratch, hint), (row, row_gains)| {
                if row.is_multiple_of(rows_per_yield) {
                    crate::background_pool::yield_if_background();
                }
                hint.begin_row();
                let mut request = template;
                for (cell, cell_gains) in row_gains.chunks_mut(speaker_count).enumerate() {
                    request.adm_position = position(row, cell);
                    hint.begin_cell();
                    model.compute_gains_with_hint(&request, hint, scratch, cell_gains);
                }
            },
        )
    });
    gains
}

/// Asked for the gains of an evaluation before they are sampled, with its
/// number of tables (one per object-size step) and of gains in each: `None`
/// has them sampled. Called once the evaluation is known to be within
/// [`MAX_EVALUATION_TABLE_BYTES`].
pub type StoredTables<'a> = &'a dyn Fn(usize, usize) -> Option<Vec<Vec<f32>>>;

pub trait EvaluationStrategy {
    fn effective_mode(&self) -> EffectiveEvaluationMode;
    fn prepare(
        self,
        model: Arc<dyn GainModel>,
        config: &EvaluationBuildConfig,
        stored: StoredTables<'_>,
    ) -> Result<Box<dyn PreparedEvaluator>>;
}

/// Borrowed view of a sampled cartesian evaluator's table + axes, used to merge
/// several per-band tables into one [`MultiBandCartesianTable`].
#[derive(Clone, Copy)]
pub(crate) struct CartesianParts<'a> {
    /// Flat gains grid, layout `[cell][speaker]` (band-local speakers).
    pub gains: &'a [f32],
    pub speaker_count: usize,
    pub x: &'a AxisLut,
    pub y: &'a AxisLut,
    pub z: &'a AxisLut,
    pub position_interpolation: bool,
}

/// Borrowed view of a sampled polar evaluator's table + axes, the polar
/// counterpart of [`CartesianParts`]. Flat gains layout `[dist][el][az][speaker]`
/// (cell order `az` fastest), so the unified table treats azimuth as the x axis.
#[derive(Clone, Copy)]
pub(crate) struct PolarParts<'a> {
    pub gains: &'a [f32],
    pub speaker_count: usize,
    pub azimuth: &'a AzimuthLut,
    pub elevation: &'a AxisLut,
    pub distance: &'a AxisLut,
    pub position_interpolation: bool,
}

pub trait PreparedEvaluator: Send + Sync {
    fn speaker_count(&self) -> usize;
    /// The working memory a caller needs to read gains from this evaluator:
    /// that of the model it evaluates live, none for a sampled table. Same
    /// contract as [`GainModel::new_scratch`].
    fn new_scratch(&self) -> GainScratch {
        GainScratch::none()
    }
    /// Write the gains for `req` into `out`, one per speaker. Same contract
    /// as [`GainModel::compute_gains`].
    fn compute_gains(&self, req: &RenderRequest, scratch: &mut GainScratch, out: &mut [f32]);
    /// The gains for `req` in a vector of their own, computed on a scratch of
    /// their own: for tests, tools and one-off queries, never the render path.
    fn gains_at(&self, req: &RenderRequest) -> Vec<f32> {
        let mut gains = vec![0.0; self.speaker_count()];
        self.compute_gains(req, &mut self.new_scratch(), &mut gains);
        gains
    }
    /// The decorated gain model this evaluator wraps, when it holds one. Shared
    /// (`Arc`) so a geometry-unchanged recompute can reuse it and rebuild only the
    /// evaluation wrapper (no re-triangulation). Default `None` (e.g. a from-file
    /// artifact evaluator that owns a table, not a model). See
    /// `PreparedRenderEngine::decorated_model`.
    fn model_arc(&self) -> Option<Arc<dyn GainModel>> {
        None
    }
    /// Update the read-time `position_interpolation` flag (nearest cell vs
    /// trilinear). The precomputed table content is independent of this flag, so
    /// toggling it must NOT rebuild the table — only the sampled evaluators hold
    /// the flag, and they read it via interior mutability. Default: no-op
    /// (realtime evaluators recompute live and ignore it here).
    fn set_position_interpolation(&self, _interpolate: bool) {}
    fn save_to_file(&self, path: &std::path::Path, speaker_layout: &SpeakerLayout) -> Result<()>;
    /// Borrow the sampled cartesian table + axes, when this evaluator is a
    /// precomputed cartesian one. Default `None` (realtime/polar). Crate-internal
    /// view type, used only to merge bands into a `MultiBandCartesianTable`.
    #[allow(private_interfaces)]
    fn cartesian_parts(&self) -> Option<CartesianParts<'_>> {
        None
    }
    /// Borrow the sampled polar table + axes, when this evaluator is a precomputed
    /// polar one. Default `None`. Crate-internal view used to merge bands into a
    /// polar `MultiBandTable`.
    #[allow(private_interfaces)]
    fn polar_parts(&self) -> Option<PolarParts<'_>> {
        None
    }
    /// The gains this evaluator sampled, one slice per object-size step; none
    /// when it samples nothing.
    fn sampled_tables(&self) -> Vec<&[f32]> {
        Vec::new()
    }
    /// Serialize the precomputed evaluation table (gains grid + metadata) to the
    /// portable artifact byte layout, so it can be shipped to clients (chunked) and
    /// rebuilt verbatim. Default: unsupported (realtime evaluators hold no table).
    fn artifact_bytes(&self, speaker_layout: &SpeakerLayout) -> Result<Vec<u8>> {
        let _ = speaker_layout;
        anyhow::bail!("evaluator has no precomputed table to serialize")
    }
}

pub struct RealtimeEvaluator {
    model: Arc<dyn GainModel>,
}

impl RealtimeEvaluator {
    pub fn new(model: Arc<dyn GainModel>) -> Self {
        Self { model }
    }
}

impl PreparedEvaluator for RealtimeEvaluator {
    fn speaker_count(&self) -> usize {
        self.model.speaker_count()
    }

    fn model_arc(&self) -> Option<Arc<dyn GainModel>> {
        Some(Arc::clone(&self.model))
    }

    fn new_scratch(&self) -> GainScratch {
        self.model.new_scratch()
    }

    fn compute_gains(&self, req: &RenderRequest, scratch: &mut GainScratch, out: &mut [f32]) {
        self.model.compute_gains(req, scratch, out)
    }

    fn save_to_file(&self, path: &std::path::Path, speaker_layout: &SpeakerLayout) -> Result<()> {
        let _ = (path, speaker_layout);
        anyhow::bail!("only precomputed evaluators can be exported to a from-file artifact")
    }
}

/// The gains given in place of sampling, when they are as many as the
/// evaluator reads: it indexes them without a check of its own.
fn of_size(gains: Option<Vec<f32>>, size: usize) -> Option<Vec<f32>> {
    gains.filter(|gains| gains.len() == size)
}

pub struct SampledCartesianEvaluator {
    model: Arc<dyn GainModel>,
    x_positions: Vec<f32>,
    y_positions: Vec<f32>,
    z_positions: Vec<f32>,
    // Precomputed division-free lookups for the runtime table read. Kept in sync
    // with the *_positions arrays above (the source of truth for serialization).
    x_lut: AxisLut,
    y_lut: AxisLut,
    z_lut: AxisLut,
    gains: Vec<f32>,
    speaker_count: usize,
    /// Read-time only (nearest cell vs trilinear). Interior-mutable so the live
    /// toggle can update it without rebuilding the table (see `set_position_interpolation`).
    position_interpolation: AtomicBool,
    frozen_request: RenderRequest,
    backend_restore_snapshot: Option<BackendRestoreSnapshot>,
}

impl SampledCartesianEvaluator {
    /// Sample `model` over the cartesian grid.
    pub fn new(model: Arc<dyn GainModel>, config: &EvaluationBuildConfig) -> Self {
        Self::with_gains(model, config, None)
    }

    /// [`Self::new`], on the table it would sample when there is one.
    fn with_gains(
        model: Arc<dyn GainModel>,
        config: &EvaluationBuildConfig,
        gains: Option<Vec<f32>>,
    ) -> Self {
        // Intentionally sample and query the precomputed cartesian evaluator in native
        // ADM coordinates. The backend remains responsible for any room/depth transforms,
        // so the runtime can read gains directly from object positions without converting
        // into a backend-specific "effect space" first.
        let x_positions = evenly_spaced_axis(config.cartesian.x_size.max(2), -1.0, 1.0);
        let y_positions = evenly_spaced_axis(config.cartesian.y_size.max(2), -1.0, 1.0);
        let z_positions =
            cartesian_z_axis(config.cartesian.z_size.max(2), config.cartesian.z_neg_size);
        let speaker_count = model.speaker_count();
        let (nx, ny, nz) = (x_positions.len(), y_positions.len(), z_positions.len());
        let template = config.request_template;
        // Rows run along x, so the flat table keeps its z→y→x cell order, which
        // the runtime table lookup relies on.
        let gains = of_size(gains, nx * ny * nz * speaker_count).unwrap_or_else(|| {
            sample_rows(model.as_ref(), template, ny * nz, nx, |row, xi| {
                [
                    x_positions[xi] as f64,
                    y_positions[row % ny] as f64,
                    z_positions[row / ny] as f64,
                ]
            })
        });
        let backend_restore_snapshot = build_backend_restore_snapshot(
            model.backend_id(),
            model.backend_label(),
            SerializedEvaluationMode::PrecomputedCartesian,
            config,
        );
        let x_lut = AxisLut::from_values(&x_positions);
        let y_lut = AxisLut::from_values(&y_positions);
        let z_lut = AxisLut::from_values(&z_positions);
        Self {
            model,
            x_positions,
            y_positions,
            z_positions,
            x_lut,
            y_lut,
            z_lut,
            gains,
            speaker_count,
            position_interpolation: AtomicBool::new(config.position_interpolation),
            frozen_request: config.request_template,
            backend_restore_snapshot,
        }
    }
}

impl SampledCartesianEvaluator {
    /// The table and its axes, with the interpolation flag as it is now.
    fn parts(&self) -> CartesianParts<'_> {
        CartesianParts {
            gains: &self.gains,
            speaker_count: self.speaker_count,
            x: &self.x_lut,
            y: &self.y_lut,
            z: &self.z_lut,
            position_interpolation: self.position_interpolation.load(Ordering::Relaxed),
        }
    }
}

impl PreparedEvaluator for SampledCartesianEvaluator {
    fn speaker_count(&self) -> usize {
        self.speaker_count
    }

    fn model_arc(&self) -> Option<Arc<dyn GainModel>> {
        Some(Arc::clone(&self.model))
    }

    fn set_position_interpolation(&self, interpolate: bool) {
        self.position_interpolation
            .store(interpolate, Ordering::Relaxed);
    }

    #[allow(private_interfaces)]
    fn cartesian_parts(&self) -> Option<CartesianParts<'_>> {
        Some(self.parts())
    }

    fn sampled_tables(&self) -> Vec<&[f32]> {
        vec![&self.gains]
    }

    fn compute_gains(&self, req: &RenderRequest, _scratch: &mut GainScratch, out: &mut [f32]) {
        // Read the table directly from native ADM coordinates. This avoids a render-time
        // round-trip through spherical/effect-space conversions for the cartesian path.
        sample_cartesian_table(
            self.parts(),
            req.adm_position.map(|value| value as f32),
            out,
        );
    }

    fn save_to_file(&self, path: &std::path::Path, speaker_layout: &SpeakerLayout) -> Result<()> {
        std::fs::write(path, self.artifact_bytes(speaker_layout)?)?;
        Ok(())
    }

    fn artifact_bytes(&self, speaker_layout: &SpeakerLayout) -> Result<Vec<u8>> {
        evaluation_artifact::LoadedEvaluationArtifact::from_sampled_cartesian(
            self.model.backend_id(),
            self.model.backend_label(),
            speaker_layout,
            self.frozen_request,
            self.position_interpolation.load(Ordering::Relaxed),
            self.backend_restore_snapshot.as_ref(),
            &self.x_positions,
            &self.y_positions,
            &self.z_positions,
            &self.gains,
            self.speaker_count,
        )?
        .to_serialized_bytes()
    }
}

pub struct SampledPolarEvaluator {
    model: Arc<dyn GainModel>,
    azimuth_positions: Vec<f32>,
    elevation_positions: Vec<f32>,
    distance_positions: Vec<f32>,
    // Division-free lookups rebuilt from the *_positions arrays (the source of
    // truth for serialization). Kept in sync with them.
    azimuth_lut: AzimuthLut,
    elevation_lut: AxisLut,
    distance_lut: AxisLut,
    gains: Vec<f32>,
    speaker_count: usize,
    /// Read-time only (nearest cell vs trilinear); interior-mutable, see
    /// `set_position_interpolation`.
    position_interpolation: AtomicBool,
    frozen_request: RenderRequest,
    backend_restore_snapshot: Option<BackendRestoreSnapshot>,
}

fn polar_grid_positions<'a>(
    azimuth_positions: &[f32],
    elevation_positions: &[f32],
    distance_positions: &'a [f32],
) -> impl Fn(usize, usize) -> [f64; 3] + 'a {
    let elevation_count = elevation_positions.len();
    // A polar row has one elevation and one distance. Factor out
    // the repeated trigonometry, keeping the multiply order of
    // spherical_to_adm (distance * cos(el) before the azimuth).
    let angles = |values: &[f32]| {
        values
            .iter()
            .map(|angle| {
                let rad = angle.to_radians();
                (rad.sin(), rad.cos())
            })
            .collect::<Vec<_>>()
    };
    let azimuths = angles(azimuth_positions);
    let elevations = angles(elevation_positions);
    move |row, azimuth_index| {
        let (sin_az, cos_az) = azimuths[azimuth_index];
        let (sin_el, cos_el) = elevations[row % elevation_count];
        let distance = distance_positions[row / elevation_count];
        let horizontal = distance * cos_el;
        [
            (horizontal * sin_az) as f64,
            (horizontal * cos_az) as f64,
            (distance * sin_el) as f64,
        ]
    }
}

impl SampledPolarEvaluator {
    /// Sample `model` over the polar grid.
    pub fn new(model: Arc<dyn GainModel>, config: &EvaluationBuildConfig) -> Self {
        Self::with_gains(model, config, None)
    }

    /// [`Self::new`], on the table it would sample when there is one.
    fn with_gains(
        model: Arc<dyn GainModel>,
        config: &EvaluationBuildConfig,
        gains: Option<Vec<f32>>,
    ) -> Self {
        let azimuth_positions = polar_azimuth_axis(config.polar.azimuth_values.max(2));
        let elevation_positions = polar_elevation_axis(
            config.polar.elevation_values.max(2),
            config.polar.allow_negative_z,
        );
        let distance_positions = evenly_spaced_axis(
            config.polar.distance_values.max(2),
            0.0,
            config.polar.distance_max.max(0.01),
        );
        let speaker_count = model.speaker_count();
        // Rows run along the azimuth: the flat table keeps its
        // distance→elevation→azimuth cell order.
        let elevation_count = elevation_positions.len();
        let rows = distance_positions.len() * elevation_count;
        let gains =
            of_size(gains, rows * azimuth_positions.len() * speaker_count).unwrap_or_else(|| {
                sample_rows(
                    model.as_ref(),
                    config.request_template,
                    rows,
                    azimuth_positions.len(),
                    polar_grid_positions(
                        &azimuth_positions,
                        &elevation_positions,
                        &distance_positions,
                    ),
                )
            });
        let backend_restore_snapshot = build_backend_restore_snapshot(
            model.backend_id(),
            model.backend_label(),
            SerializedEvaluationMode::PrecomputedPolar,
            config,
        );
        let azimuth_lut = AzimuthLut::from_values(&azimuth_positions);
        let elevation_lut = AxisLut::from_values(&elevation_positions);
        let distance_lut = AxisLut::from_values(&distance_positions);
        Self {
            model,
            azimuth_positions,
            elevation_positions,
            distance_positions,
            azimuth_lut,
            elevation_lut,
            distance_lut,
            gains,
            speaker_count,
            position_interpolation: AtomicBool::new(config.position_interpolation),
            frozen_request: config.request_template,
            backend_restore_snapshot,
        }
    }
}

impl SampledPolarEvaluator {
    /// The table and its axes, with the interpolation flag as it is now.
    fn parts(&self) -> PolarParts<'_> {
        PolarParts {
            gains: &self.gains,
            speaker_count: self.speaker_count,
            azimuth: &self.azimuth_lut,
            elevation: &self.elevation_lut,
            distance: &self.distance_lut,
            position_interpolation: self.position_interpolation.load(Ordering::Relaxed),
        }
    }
}

impl PreparedEvaluator for SampledPolarEvaluator {
    fn speaker_count(&self) -> usize {
        self.speaker_count
    }

    fn model_arc(&self) -> Option<Arc<dyn GainModel>> {
        Some(Arc::clone(&self.model))
    }

    fn set_position_interpolation(&self, interpolate: bool) {
        self.position_interpolation
            .store(interpolate, Ordering::Relaxed);
    }

    #[allow(private_interfaces)]
    fn polar_parts(&self) -> Option<PolarParts<'_>> {
        Some(self.parts())
    }

    fn sampled_tables(&self) -> Vec<&[f32]> {
        vec![&self.gains]
    }

    fn compute_gains(&self, req: &RenderRequest, _scratch: &mut GainScratch, out: &mut [f32]) {
        let (azimuth, elevation, distance) = adm_to_spherical(
            req.adm_position[0] as f32,
            req.adm_position[1] as f32,
            req.adm_position[2] as f32,
        );
        sample_polar_table_lut(self.parts(), [azimuth, elevation, distance], out);
    }

    fn save_to_file(&self, path: &std::path::Path, speaker_layout: &SpeakerLayout) -> Result<()> {
        std::fs::write(path, self.artifact_bytes(speaker_layout)?)?;
        Ok(())
    }

    fn artifact_bytes(&self, speaker_layout: &SpeakerLayout) -> Result<Vec<u8>> {
        evaluation_artifact::LoadedEvaluationArtifact::from_sampled_polar(
            self.model.backend_id(),
            self.model.backend_label(),
            speaker_layout,
            self.frozen_request,
            self.position_interpolation.load(Ordering::Relaxed),
            self.backend_restore_snapshot.as_ref(),
            &self.azimuth_positions,
            &self.elevation_positions,
            &self.distance_positions,
            &self.gains,
            self.speaker_count,
        )?
        .to_serialized_bytes()
    }
}

/// Wraps `N + 1` position tables, each baked at a fixed isotropic object size
/// `s_i = i / N`, and interpolates between the two bracketing tables at read time
/// on the object's reduced size scalar. This is how the precomputed modes honour
/// object size: a single table freezes it, so when `object_size_intervals > 0`
/// the strategy builds several tables and wraps them here.
///
/// `cartesian_parts`/`polar_parts` return `None`, so a crossover layout with this
/// evaluator does not build the unified multi-band table and falls back to the
/// per-band `compute_gains` path (see `build_unified_table`). Table export is
/// likewise unsupported here.
pub struct SizeInterpolatingEvaluator {
    model: Arc<dyn GainModel>,
    /// Sorted ascending in `[0, 1]`; `sizes[i] = i / N`. `len() == inners.len()`,
    /// always `>= 2` (built only when `intervals >= 1`).
    sizes: Vec<f32>,
    inners: Vec<Box<dyn PreparedEvaluator>>,
    /// Policy reducing the request's `(w, d, h)` to the scalar that indexes `sizes`.
    mode: SizeToSpreadMode,
    speaker_count: usize,
}

impl SizeInterpolatingEvaluator {
    /// Build `intervals + 1` inner evaluators at isotropic sizes `s_i = i /
    /// intervals`, each via `build_inner` with a per-size config (object size
    /// frozen to `[s_i; 3]`, its own interval count reset to 0 so the inner bakes
    /// a single table).
    fn new(
        model: Arc<dyn GainModel>,
        config: &EvaluationBuildConfig,
        intervals: usize,
        mut build_inner: impl FnMut(
            Arc<dyn GainModel>,
            &EvaluationBuildConfig,
        ) -> Box<dyn PreparedEvaluator>,
    ) -> Self {
        let n = intervals.max(1);
        let speaker_count = model.speaker_count();
        let mut sizes = Vec::with_capacity(n + 1);
        let mut inners = Vec::with_capacity(n + 1);
        for i in 0..=n {
            let s = i as f32 / n as f32;
            let mut inner_config = *config;
            inner_config.object_size_intervals = 0;
            inner_config.request_template.event_size = [s, s, s];
            sizes.push(s);
            inners.push(build_inner(Arc::clone(&model), &inner_config));
        }
        Self {
            model,
            sizes,
            inners,
            mode: config.object_size_mode,
            speaker_count,
        }
    }
}

/// What a caller of [`SizeInterpolatingEvaluator`] holds: the gains of the
/// upper bracketing table while they are blended into those of the lower one,
/// and the scratch of every inner evaluator.
struct SizeInterpolatingScratch {
    upper: Vec<f32>,
    inners: Vec<GainScratch>,
}

impl PreparedEvaluator for SizeInterpolatingEvaluator {
    fn speaker_count(&self) -> usize {
        self.speaker_count
    }

    fn model_arc(&self) -> Option<Arc<dyn GainModel>> {
        Some(Arc::clone(&self.model))
    }

    fn set_position_interpolation(&self, interpolate: bool) {
        for inner in &self.inners {
            inner.set_position_interpolation(interpolate);
        }
    }

    fn sampled_tables(&self) -> Vec<&[f32]> {
        self.inners
            .iter()
            .flat_map(|inner| inner.sampled_tables())
            .collect()
    }

    fn new_scratch(&self) -> GainScratch {
        GainScratch::new(SizeInterpolatingScratch {
            upper: vec![0.0; self.speaker_count],
            inners: self
                .inners
                .iter()
                .map(|inner| inner.new_scratch())
                .collect(),
        })
    }

    fn compute_gains(&self, req: &RenderRequest, scratch: &mut GainScratch, out: &mut [f32]) {
        let Some(SizeInterpolatingScratch { upper, inners }) = scratch.state() else {
            return foreign_scratch(out);
        };
        if upper.len() != out.len() || inners.len() != self.inners.len() {
            return foreign_scratch(out);
        }
        let pos = req.adm_position.map(|value| value as f32);
        let query = reduce_size_to_spread(req.event_size, pos, self.mode).clamp(0.0, 1.0);
        // Bracket the query size. `sizes` is sorted ascending and has >= 2 entries.
        let last = self.sizes.len() - 1;
        let mut hi = 1;
        while hi < last && self.sizes[hi] < query {
            hi += 1;
        }
        let lo = hi - 1;
        let span = (self.sizes[hi] - self.sizes[lo]).max(1e-6);
        let fraction = ((query - self.sizes[lo]) / span).clamp(0.0, 1.0);
        self.inners[lo].compute_gains(req, &mut inners[lo], out);
        self.inners[hi].compute_gains(req, &mut inners[hi], upper);
        for (gain, &upper) in out.iter_mut().zip(upper.iter()) {
            *gain = *gain * (1.0 - fraction) + upper * fraction;
        }
    }

    fn save_to_file(&self, path: &std::path::Path, speaker_layout: &SpeakerLayout) -> Result<()> {
        std::fs::write(path, self.artifact_bytes(speaker_layout)?)?;
        Ok(())
    }

    fn artifact_bytes(&self, _speaker_layout: &SpeakerLayout) -> Result<Vec<u8>> {
        anyhow::bail!("object-size interval tables are not serializable yet")
    }
}

pub struct RealtimeStrategy;

impl EvaluationStrategy for RealtimeStrategy {
    fn effective_mode(&self) -> EffectiveEvaluationMode {
        EffectiveEvaluationMode::Realtime
    }

    fn prepare(
        self,
        model: Arc<dyn GainModel>,
        _config: &EvaluationBuildConfig,
        _stored: StoredTables<'_>,
    ) -> Result<Box<dyn PreparedEvaluator>> {
        Ok(Box::new(RealtimeEvaluator::new(model)))
    }
}

/// Largest set of precomputed gain tables one evaluation may build, in bytes.
///
/// The default grid (62 × 62 × 15, plus 15 below the horizon) samples about
/// 11 MB of gains on 24 speakers; this leaves room for grids twenty times
/// finer, and stops a grid size typed into config.yaml or sent over OSC from
/// allocating gigabytes at the next rebuild — inside the media player, for
/// liborender. A build past it fails, and the caller keeps the topology it
/// has (the recompute reports the error to Studio).
pub const MAX_EVALUATION_TABLE_BYTES: usize = 256 << 20;

/// Refuse a precomputed build whose `tables` tables of `cells` cells, each
/// holding `speakers` gains, would exceed [`MAX_EVALUATION_TABLE_BYTES`].
/// Checked before anything is allocated: the axes alone are as long as the
/// sizes asked for.
pub(crate) fn check_table_budget(
    grid: &str,
    cells: &[usize],
    speakers: usize,
    tables: usize,
) -> Result<()> {
    let bytes = cells
        .iter()
        .try_fold(1usize, |acc, &n| acc.checked_mul(n))
        .and_then(|n| n.checked_mul(speakers.max(1)))
        .and_then(|n| n.checked_mul(tables.max(1)))
        .and_then(|n| n.checked_mul(std::mem::size_of::<f32>()));
    match bytes {
        Some(bytes) if bytes <= MAX_EVALUATION_TABLE_BYTES => Ok(()),
        _ => anyhow::bail!(
            "the {grid} evaluation grid {cells:?} × {speakers} speakers × {tables} table(s) \
             would need {} of gains, over the {} MiB budget; use a coarser grid",
            bytes.map_or_else(
                || "more than the address space".to_string(),
                |b| format!("{} MiB", b >> 20)
            ),
            MAX_EVALUATION_TABLE_BYTES >> 20
        ),
    }
}

/// How many tables a precomputed strategy builds for `config`: one per
/// object-size step when the model honours object size, else one.
fn table_count(model: &dyn GainModel, config: &EvaluationBuildConfig) -> usize {
    if config.object_size_intervals > 0 && model.capabilities().supports_event_size {
        config.object_size_intervals.saturating_add(1)
    } else {
        1
    }
}

pub struct PrecomputedCartesianStrategy;

impl EvaluationStrategy for PrecomputedCartesianStrategy {
    fn effective_mode(&self) -> EffectiveEvaluationMode {
        EffectiveEvaluationMode::PrecomputedCartesian
    }

    fn prepare(
        self,
        model: Arc<dyn GainModel>,
        config: &EvaluationBuildConfig,
        stored: StoredTables<'_>,
    ) -> Result<Box<dyn PreparedEvaluator>> {
        let cells = config.cartesian.cells();
        let tables = table_count(model.as_ref(), config);
        check_table_budget("cartesian", &cells, model.speaker_count(), tables)?;
        let gains = cells.iter().product::<usize>() * model.speaker_count();
        let mut stored = stored(tables, gains).unwrap_or_default().into_iter();
        if config.object_size_intervals > 0 && model.capabilities().supports_event_size {
            Ok(Box::new(SizeInterpolatingEvaluator::new(
                model,
                config,
                config.object_size_intervals,
                |inner_model, inner_config| {
                    let gains = stored.next();
                    Box::new(SampledCartesianEvaluator::with_gains(
                        inner_model,
                        inner_config,
                        gains,
                    ))
                },
            )))
        } else {
            let gains = stored.next();
            Ok(Box::new(SampledCartesianEvaluator::with_gains(
                model, config, gains,
            )))
        }
    }
}

pub struct PrecomputedPolarStrategy;

impl EvaluationStrategy for PrecomputedPolarStrategy {
    fn effective_mode(&self) -> EffectiveEvaluationMode {
        EffectiveEvaluationMode::PrecomputedPolar
    }

    fn prepare(
        self,
        model: Arc<dyn GainModel>,
        config: &EvaluationBuildConfig,
        stored: StoredTables<'_>,
    ) -> Result<Box<dyn PreparedEvaluator>> {
        let cells = config.polar.cells();
        let tables = table_count(model.as_ref(), config);
        check_table_budget("polar", &cells, model.speaker_count(), tables)?;
        let gains = cells.iter().product::<usize>() * model.speaker_count();
        let mut stored = stored(tables, gains).unwrap_or_default().into_iter();
        if config.object_size_intervals > 0 && model.capabilities().supports_event_size {
            Ok(Box::new(SizeInterpolatingEvaluator::new(
                model,
                config,
                config.object_size_intervals,
                |inner_model, inner_config| {
                    let gains = stored.next();
                    Box::new(SampledPolarEvaluator::with_gains(
                        inner_model,
                        inner_config,
                        gains,
                    ))
                },
            )))
        } else {
            let gains = stored.next();
            Ok(Box::new(SampledPolarEvaluator::with_gains(
                model, config, gains,
            )))
        }
    }
}

pub struct PreparedRenderEngine {
    backend_id: &'static str,
    backend_label: &'static str,
    capabilities: BackendCapabilities,
    evaluation_mode: EffectiveEvaluationMode,
    backend_restore_snapshot: Option<BackendRestoreSnapshot>,
    evaluator: Box<dyn PreparedEvaluator>,
    /// Whether `evaluator` reads a sampled table. `false` for a realtime
    /// engine, and for one built by [`wrap_unsampled_engine`], which reports a
    /// precomputed `evaluation_mode` without sampling anything.
    sampled: bool,
}

impl PreparedRenderEngine {
    pub fn new(
        backend_id: &'static str,
        backend_label: &'static str,
        capabilities: BackendCapabilities,
        evaluation_mode: EffectiveEvaluationMode,
        backend_restore_snapshot: Option<BackendRestoreSnapshot>,
        evaluator: Box<dyn PreparedEvaluator>,
    ) -> Self {
        Self {
            backend_id,
            backend_label,
            capabilities,
            evaluation_mode,
            backend_restore_snapshot,
            evaluator,
            sampled: evaluation_mode != EffectiveEvaluationMode::Realtime,
        }
    }

    pub fn backend_id(&self) -> &'static str {
        self.backend_id
    }

    pub fn backend_label(&self) -> &'static str {
        self.backend_label
    }

    pub fn capabilities(&self) -> BackendCapabilities {
        self.capabilities
    }

    pub fn evaluation_mode(&self) -> EffectiveEvaluationMode {
        self.evaluation_mode
    }

    /// Whether this engine's gains are read from a table sampled when it was
    /// built. `false` for a realtime engine and for a published topology's
    /// engine ([`wrap_unsampled_engine`]), whose `evaluation_mode` is the one
    /// the speaker stage's band engines sample in.
    pub fn has_sampled_table(&self) -> bool {
        self.sampled
    }

    pub fn has_backend_restore_snapshot(&self) -> bool {
        self.backend_restore_snapshot.is_some()
    }

    pub fn backend_restore_snapshot(&self) -> Option<&BackendRestoreSnapshot> {
        self.backend_restore_snapshot.as_ref()
    }

    pub fn speaker_count(&self) -> usize {
        self.evaluator.speaker_count()
    }

    /// The working memory a caller needs to read gains from this engine,
    /// made once per caller and off the render thread: see [`GainScratch`].
    pub fn new_scratch(&self) -> GainScratch {
        self.evaluator.new_scratch()
    }

    /// Write the gains for `req` into `out`, one per speaker
    /// (`out.len() == self.speaker_count()`), on a scratch this engine made.
    pub fn compute_gains(&self, req: &RenderRequest, scratch: &mut GainScratch, out: &mut [f32]) {
        self.evaluator.compute_gains(req, scratch, out)
    }

    /// The gains for `req` in a vector of their own, computed on a scratch of
    /// their own: for tests, tools and one-off queries, never the render path.
    pub fn gains_at(&self, req: &RenderRequest) -> Vec<f32> {
        let mut gains = vec![0.0; self.speaker_count()];
        self.compute_gains(req, &mut self.new_scratch(), &mut gains);
        gains
    }

    /// Update the read-time `position_interpolation` flag on the underlying
    /// evaluator. Cheap and lock-free; does NOT rebuild the precomputed table.
    pub fn set_position_interpolation(&self, interpolate: bool) {
        self.evaluator.set_position_interpolation(interpolate);
    }

    /// The decorated gain model (geometry + output-stage decorators) this engine
    /// wraps. Shared (`Arc`) so a geometry-unchanged recompute can rebuild only the
    /// evaluation wrapper via [`wrap_prepared_engine`] instead of re-triangulating.
    pub(crate) fn decorated_model(&self) -> Option<Arc<dyn GainModel>> {
        self.evaluator.model_arc()
    }

    pub(crate) fn cartesian_parts(&self) -> Option<CartesianParts<'_>> {
        self.evaluator.cartesian_parts()
    }

    pub(crate) fn polar_parts(&self) -> Option<PolarParts<'_>> {
        self.evaluator.polar_parts()
    }

    /// See [`PreparedEvaluator::sampled_tables`].
    pub(crate) fn sampled_tables(&self) -> Vec<&[f32]> {
        self.evaluator.sampled_tables()
    }

    pub fn save_to_file(
        &self,
        path: &std::path::Path,
        speaker_layout: &SpeakerLayout,
    ) -> Result<()> {
        self.evaluator.save_to_file(path, speaker_layout)
    }

    /// Serialize the precomputed evaluation table (gains grid) to portable artifact
    /// bytes for shipping to clients. Errors on non-precomputed (realtime) backends.
    pub fn artifact_bytes(&self, speaker_layout: &SpeakerLayout) -> Result<Vec<u8>> {
        self.evaluator.artifact_bytes(speaker_layout)
    }
}

/// Apply the shared output-stage decorators to a raw backend gain model and
/// return it as a shareable `Arc`. The result is geometry/output-stage state
/// only (no evaluation table), so it can be reused across an evaluation-mode
/// change (see [`wrap_prepared_engine`]).
///
/// Order matters: distance diffuse blends + renormalizes, so distance attenuation
/// must wrap it (be applied last) or the renorm would cancel the attenuation.
/// Identity/metadata still delegate to the inner backend; capabilities gain
/// `supports_distance_diffuse` / `_model`.
pub fn build_decorated_model(
    model: Box<dyn GainModel>,
    config: &EvaluationBuildConfig,
) -> Arc<dyn GainModel> {
    let model: Box<dyn GainModel> = Box::new(DistanceDiffuseModel::new(
        model,
        config.distance_diffuse_metric,
    ));
    let model: Box<dyn GainModel> = Box::new(DistanceAttenuatedModel::new(
        model,
        config.distance_model_metric,
    ));
    Arc::from(model)
}

/// Wrap an already-decorated gain model in the evaluation strategy for the given
/// mode. The model is shared (`Arc`): realtime just re-wraps it (no work);
/// precomputed samples it into a table. Reused on a geometry-unchanged recompute.
pub fn wrap_prepared_engine(
    model: Arc<dyn GainModel>,
    evaluation_mode: EffectiveEvaluationMode,
    config: &EvaluationBuildConfig,
) -> Result<PreparedRenderEngine> {
    wrap_prepared_engine_with(model, evaluation_mode, config, &|_, _| None)
}

/// [`wrap_prepared_engine`], asking `stored` for the tables before it samples
/// them.
pub(crate) fn wrap_prepared_engine_with(
    model: Arc<dyn GainModel>,
    evaluation_mode: EffectiveEvaluationMode,
    config: &EvaluationBuildConfig,
    stored: StoredTables<'_>,
) -> Result<PreparedRenderEngine> {
    let backend_id = model.backend_id();
    let backend_label = model.backend_label();
    let capabilities = model.capabilities();
    let evaluator = match evaluation_mode {
        EffectiveEvaluationMode::Realtime => RealtimeStrategy.prepare(model, config, stored)?,
        EffectiveEvaluationMode::PrecomputedCartesian => {
            PrecomputedCartesianStrategy.prepare(model, config, stored)?
        }
        EffectiveEvaluationMode::PrecomputedPolar => {
            PrecomputedPolarStrategy.prepare(model, config, stored)?
        }
    };
    Ok(PreparedRenderEngine::new(
        backend_id,
        backend_label,
        capabilities,
        evaluation_mode,
        None,
        evaluator,
    ))
}

/// Wrap an already-decorated gain model for a published topology: the
/// backend's identity, capabilities and decorated model, tagged with
/// `evaluation_mode`, but no table sampled whatever that mode is.
///
/// Nothing renders audio through a published topology's engine: every
/// crossover band of the speaker stage, including the single band of a layout
/// without crossover, builds and samples its own engine from the topology's
/// layout. The topology's engine only names the backend and the effective mode
/// (the state snapshot), carries the model a geometry-unchanged recompute
/// reuses, and runs the build's smoke test, which here queries the model
/// directly. Sampling a table for it cost a whole extra table build (on a
/// hybrid layout, as much as a band) at every start-up and recompute.
pub fn wrap_unsampled_engine(
    model: Arc<dyn GainModel>,
    evaluation_mode: EffectiveEvaluationMode,
) -> PreparedRenderEngine {
    let mut engine = PreparedRenderEngine::new(
        model.backend_id(),
        model.backend_label(),
        model.capabilities(),
        evaluation_mode,
        None,
        Box::new(RealtimeEvaluator::new(model)),
    );
    engine.sampled = false;
    engine
}

pub fn build_prepared_render_engine(
    model: Box<dyn GainModel>,
    evaluation_mode: EffectiveEvaluationMode,
    config: &EvaluationBuildConfig,
) -> Result<PreparedRenderEngine> {
    wrap_prepared_engine(
        build_decorated_model(model, config),
        evaluation_mode,
        config,
    )
}

#[derive(Clone, Copy, Debug)]
struct AxisSample {
    lower: usize,
    upper: usize,
    fraction: f32,
}

// The cartesian table's axis geometry lives in `omniphony_geometry`, shared
// with the Studio: its snap-to-grid has to land on the same nodes the table is
// sampled at, and re-deriving them from the published interval counts is what
// made that fragile.
pub(crate) use omniphony_geometry::f32::{cartesian_z_axis, evenly_spaced_axis};

fn polar_azimuth_axis(count: usize) -> Vec<f32> {
    let count = count.max(2);
    let step = 360.0 / count as f32;
    (0..count)
        .map(|index| -180.0 + step * index as f32)
        .collect()
}

fn polar_elevation_axis(count: usize, allow_negative_z: bool) -> Vec<f32> {
    if allow_negative_z {
        evenly_spaced_axis(count.max(2), -90.0, 90.0)
    } else {
        evenly_spaced_axis(count.max(2), 0.0, 90.0)
    }
}

/// Precomputed per-axis lookup: turns a position into the `(lower, upper,
/// fraction)` bracket without a per-call division or binary search. Built once
/// when the table is created (`inv_step` = `1.0 / grid_step`), so the runtime
/// lookup is a multiply instead of the `partition_point` search + step/fraction
/// divisions that dominated the cartesian `compute_gains` cost.
#[derive(Clone)]
pub(crate) enum AxisLut {
    /// Evenly spaced grid: `values[k] == min + k / inv_step`.
    Uniform { min: f32, inv_step: f32, len: usize },
    /// Two evenly spaced regions joined at the value `0.0` (the cartesian z
    /// axis): indices `0..=split` span `[-1, 0]`, `split..len` span `[0, 1]`.
    SplitZero {
        split: usize,
        neg_inv_step: f32,
        pos_inv_step: f32,
        len: usize,
    },
    /// Arbitrary ascending values — falls back to the binary-search path.
    Irregular(Vec<f32>),
}

impl AxisLut {
    /// Classify an axis grid. Detects an evenly-spaced axis (x/y) or the two
    /// uniform-region cartesian z axis; anything else keeps the search path, so
    /// the result is always correct regardless of grid shape.
    pub(crate) fn from_values(values: &[f32]) -> Self {
        let n = values.len();
        if n < 2 {
            return Self::Irregular(values.to_vec());
        }
        // Returns inv_step iff values[lo..=hi] are evenly spaced.
        let uniform_inv_step = |lo: usize, hi: usize| -> Option<f32> {
            let step = (values[hi] - values[lo]) / (hi - lo) as f32;
            if step <= 0.0 {
                return None;
            }
            let tol = 1e-5 * step.max(1.0);
            for k in lo..=hi {
                let expected = values[lo] + (k - lo) as f32 * step;
                if (values[k] - expected).abs() > tol {
                    return None;
                }
            }
            Some(1.0 / step)
        };
        if let Some(inv_step) = uniform_inv_step(0, n - 1) {
            return Self::Uniform {
                min: values[0],
                inv_step,
                len: n,
            };
        }
        if let Some(split) = values.iter().position(|&v| v == 0.0) {
            if split > 0 && split < n - 1 {
                if let (Some(neg), Some(pos)) =
                    (uniform_inv_step(0, split), uniform_inv_step(split, n - 1))
                {
                    return Self::SplitZero {
                        split,
                        neg_inv_step: neg,
                        pos_inv_step: pos,
                        len: n,
                    };
                }
            }
        }
        Self::Irregular(values.to_vec())
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Uniform { len, .. } | Self::SplitZero { len, .. } => *len,
            Self::Irregular(values) => values.len(),
        }
    }

    /// Bracket within an evenly-spaced region of `len` points, given the
    /// position already expressed in cell units (`f = (pos - min) * inv_step`).
    #[inline]
    fn bracket_uniform(f: f32, len: usize, interpolate: bool) -> AxisSample {
        let f = f.clamp(0.0, (len - 1) as f32);
        if !interpolate {
            let nearest = ((f + 0.5) as usize).min(len - 1);
            return AxisSample {
                lower: nearest,
                upper: nearest,
                fraction: 0.0,
            };
        }
        let lower = (f as usize).min(len - 2);
        AxisSample {
            lower,
            upper: lower + 1,
            fraction: f - lower as f32,
        }
    }

    // Inlined into the table lookups: the bracket then stays in registers
    // instead of being returned through memory and reloaded.
    #[inline(always)]
    fn sample(&self, position: f32, interpolate: bool) -> AxisSample {
        match self {
            Self::Uniform { min, inv_step, len } => {
                Self::bracket_uniform((position - min) * inv_step, *len, interpolate)
            }
            Self::SplitZero {
                split,
                neg_inv_step,
                pos_inv_step,
                len,
            } => {
                if position < 0.0 {
                    // Region [-1, 0] occupies indices 0..=split (split+1 points).
                    Self::bracket_uniform((position + 1.0) * neg_inv_step, split + 1, interpolate)
                } else {
                    // Region [0, 1] occupies indices split..len; offset back.
                    let mut s =
                        Self::bracket_uniform(position * pos_inv_step, len - split, interpolate);
                    s.lower += split;
                    s.upper += split;
                    s
                }
            }
            Self::Irregular(values) => sample_axis(values, position, interpolate),
        }
    }
}

/// Wrapped (circular) azimuth axis lookup — the polar counterpart of [`AxisLut`].
/// Azimuth grids are evenly spaced and periodic in degrees, so the bracket is
/// O(1): `f = (wrap_degrees(pos) - min) * inv_step`, with the `len-1 → 0` seam
/// handled by indexing modulo `len`. Replaces the per-lookup O(n) linear scan in
/// [`sample_wrapped_axis`]. A non-uniform restored grid falls back to that scan.
#[derive(Clone)]
pub(crate) enum AzimuthLut {
    /// Evenly spaced periodic grid: `values[k] == min + k / inv_step`, wrapping
    /// at `len` back to index 0 (which sits `360°` above `values[len-1]`).
    WrappedUniform { min: f32, inv_step: f32, len: usize },
    /// Arbitrary ascending grid — defers to the wrapped scan path.
    Irregular(Vec<f32>),
}

impl AzimuthLut {
    pub(crate) fn from_values(values: &[f32]) -> Self {
        let n = values.len();
        if n < 2 {
            return Self::Irregular(values.to_vec());
        }
        let step = (values[n - 1] - values[0]) / (n - 1) as f32;
        if step > 0.0 {
            let tol = 1e-5 * step.max(1.0);
            let uniform = (0..n).all(|k| (values[k] - (values[0] + k as f32 * step)).abs() <= tol);
            if uniform {
                return Self::WrappedUniform {
                    min: values[0],
                    inv_step: 1.0 / step,
                    len: n,
                };
            }
        }
        Self::Irregular(values.to_vec())
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Self::WrappedUniform { len, .. } => *len,
            Self::Irregular(values) => values.len(),
        }
    }

    #[inline(always)]
    fn sample(&self, position: f32, interpolate: bool) -> AxisSample {
        match self {
            Self::WrappedUniform { min, inv_step, len } => {
                let len = *len;
                // wrap_degrees maps into (-180, 180]; with min == values[0] the
                // cell coordinate f lands in (0, len], len being the seam point
                // that reads back into index 0 (== min + 360°).
                // Preserve both roundings in wrap_degrees, even when atan2
                // already returned an angle in range. Only the remainder is
                // redundant in the interior of a turn.
                let shifted = position + 180.0;
                let wrapped = if shifted > 0.0 && shifted < 360.0 {
                    let degrees = shifted - 180.0;
                    if degrees == -180.0 { 180.0 } else { degrees }
                } else {
                    wrap_degrees(position)
                };
                let f = (wrapped - min) * inv_step;
                if !interpolate {
                    let nearest = (f + 0.5).floor() as usize % len;
                    return AxisSample {
                        lower: nearest,
                        upper: nearest,
                        fraction: 0.0,
                    };
                }
                let base = f.floor();
                let index = base as usize;
                let lower = if index < len { index } else { index % len };
                let upper = if lower + 1 == len { 0 } else { lower + 1 };
                AxisSample {
                    lower,
                    upper,
                    fraction: f - base,
                }
            }
            Self::Irregular(values) => {
                sample_wrapped_axis(values, wrap_degrees(position), interpolate)
            }
        }
    }
}

/// Trilinear weights of the eight corners of a cell, in the order the blend
/// visits them: `z` (or distance) slowest, `x` (or azimuth) fastest, the lower
/// index first on every axis.
///
/// A corner the position does not reach weighs exactly zero: its row is still
/// read by [`blend_corner_rows`], and adds a zero to a sum that started at
/// `+0.0` — the same bits as leaving it out, for any finite table value.
#[inline(always)]
fn corner_weights(x: &AxisSample, y: &AxisSample, z: &AxisSample) -> [f32; 8] {
    let mut weights = [0.0f32; 8];
    let mut corner = 0;
    for wz in [1.0 - z.fraction, z.fraction] {
        for wy in [1.0 - y.fraction, y.fraction] {
            for wx in [1.0 - x.fraction, x.fraction] {
                let weight = wx * wy * wz;
                // Not `max(0.0)`: that would turn a NaN weight into zero.
                weights[corner] = if weight <= 0.0 { 0.0 } else { weight };
                corner += 1;
            }
        }
    }
    weights
}

/// Flat cell indices of the eight corners, in [`corner_weights`] order.
#[inline(always)]
fn corner_cells(
    x: &AxisSample,
    y: &AxisSample,
    z: &AxisSample,
    x_len: usize,
    y_len: usize,
) -> [usize; 8] {
    let mut cells = [0usize; 8];
    let mut corner = 0;
    for iz in [z.lower, z.upper] {
        for iy in [y.lower, y.upper] {
            for ix in [x.lower, x.upper] {
                cells[corner] = ((iz * y_len) + iy) * x_len + ix;
                corner += 1;
            }
        }
    }
    cells
}

/// Blend eight corner rows into `out` in one pass:
/// `out[i] = 0 + rows[0][i]·w[0] + … + rows[7][i]·w[7]`, added in that order.
///
/// One pass rather than one per corner: every element is summed in a register
/// and stored once, instead of being loaded and stored eight times. The order
/// of the additions per element is the per-corner order, so the result is the
/// same bits. Rows shorter than `out` silence it: `out` is the caller's
/// buffer, and what it held is not this position's gains.
#[inline(always)]
fn blend_corner_rows(rows: [&[f32]; 8], weights: [f32; 8], out: &mut [f32]) {
    let n = out.len();
    let [r0, r1, r2, r3, r4, r5, r6, r7] = rows;
    let (Some(r0), Some(r1), Some(r2), Some(r3)) =
        (r0.get(..n), r1.get(..n), r2.get(..n), r3.get(..n))
    else {
        return out.fill(0.0);
    };
    let (Some(r4), Some(r5), Some(r6), Some(r7)) =
        (r4.get(..n), r5.get(..n), r6.get(..n), r7.get(..n))
    else {
        return out.fill(0.0);
    };
    // A constant width lets the compiler vectorize the whole 7.1.4 row.
    if n == 12 {
        blend_rows([r0, r1, r2, r3, r4, r5, r6, r7], weights, out, 12);
    } else {
        blend_rows([r0, r1, r2, r3, r4, r5, r6, r7], weights, out, n);
    }
}

#[inline(always)]
fn blend_rows(rows: [&[f32]; 8], weights: [f32; 8], out: &mut [f32], n: usize) {
    let [r0, r1, r2, r3, r4, r5, r6, r7] = rows;
    let [w0, w1, w2, w3, w4, w5, w6, w7] = weights;
    for i in 0..n {
        let mut acc = 0.0f32;
        acc += r0[i] * w0;
        acc += r1[i] * w1;
        acc += r2[i] * w2;
        acc += r3[i] * w3;
        acc += r4[i] * w4;
        acc += r5[i] * w5;
        acc += r6[i] * w6;
        acc += r7[i] * w7;
        out[i] = acc;
    }
}

/// Trilinear read of a flat `[cell][speaker]` table whose cell order has the
/// `x` axis fastest: the eight corner rows of the bracketed cell, blended in one
/// pass.
#[inline(always)]
fn blend_flat_sample(
    table: &[f32],
    speaker_count: usize,
    x_len: usize,
    y_len: usize,
    x: &AxisSample,
    y: &AxisSample,
    z: &AxisSample,
    gains: &mut [f32],
) {
    let rows = corner_cells(x, y, z, x_len, y_len).map(|cell| {
        let offset = cell * speaker_count;
        table.get(offset..offset + speaker_count).unwrap_or(&[])
    });
    blend_corner_rows(rows, corner_weights(x, y, z), &mut gains[..speaker_count]);
}

/// Division-free twin of [`sample_polar_table`]: same flat `[dist][el][az]` table
/// and trilinear/nearest accumulation, but the per-axis brackets come from the
/// precomputed [`AzimuthLut`]/[`AxisLut`] instead of per-call scans/divisions.
pub(crate) fn sample_polar_table_lut(table: PolarParts<'_>, position: [f32; 3], gains: &mut [f32]) {
    let PolarParts {
        gains: table,
        speaker_count,
        azimuth,
        elevation,
        distance,
        position_interpolation: interpolate,
    } = table;
    let a = azimuth.sample(position[0], interpolate);
    let e = elevation.sample(position[1], interpolate);
    let d = distance.sample(position[2], interpolate);
    let az_len = azimuth.len();
    let el_len = elevation.len();
    if !interpolate {
        write_flat_sample(
            table,
            speaker_count,
            az_len,
            el_len,
            a.lower,
            e.lower,
            d.lower,
            gains,
        );
        return;
    }
    blend_flat_sample(table, speaker_count, az_len, el_len, &a, &e, &d, gains);
}

pub(crate) fn sample_cartesian_table(
    table: CartesianParts<'_>,
    position: [f32; 3],
    gains: &mut [f32],
) {
    let CartesianParts {
        gains: table,
        speaker_count,
        x: x_axis,
        y: y_axis,
        z: z_axis,
        position_interpolation: interpolate,
    } = table;
    let x = x_axis.sample(position[0].clamp(-1.0, 1.0), interpolate);
    let y = y_axis.sample(position[1].clamp(-1.0, 1.0), interpolate);
    let z = z_axis.sample(position[2].clamp(-1.0, 1.0), interpolate);
    let x_len = x_axis.len();
    let y_len = y_axis.len();
    if !interpolate {
        write_flat_sample(
            table,
            speaker_count,
            x_len,
            y_len,
            x.lower,
            y.lower,
            z.lower,
            gains,
        );
        return;
    }
    blend_flat_sample(table, speaker_count, x_len, y_len, &x, &y, &z, gains);
}

/// One grid axis of a [`MultiBandTable`], dispatching to the right precomputed
/// lookup so the trilinear core is coordinate-agnostic.
#[derive(Clone)]
pub(crate) enum GridAxis {
    Linear(AxisLut),
    Azimuth(AzimuthLut),
}

impl GridAxis {
    #[inline]
    fn sample(&self, position: f32, interpolate: bool) -> AxisSample {
        match self {
            Self::Linear(lut) => lut.sample(position, interpolate),
            Self::Azimuth(lut) => lut.sample(position, interpolate),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Linear(lut) => lut.len(),
            Self::Azimuth(lut) => lut.len(),
        }
    }
}

/// Coordinate space of a [`MultiBandTable`]: how an ADM position is turned into
/// grid coordinates before the per-axis lookups. Cartesian clamps the ADM cube;
/// polar converts to spherical (axes then self-clamp / wrap).
#[derive(Clone, Copy)]
pub(crate) enum CoordSpace {
    Cartesian,
    Polar,
}

impl CoordSpace {
    #[inline]
    fn to_grid(self, p: [f32; 3]) -> [f32; 3] {
        match self {
            Self::Cartesian => [
                p[0].clamp(-1.0, 1.0),
                p[1].clamp(-1.0, 1.0),
                p[2].clamp(-1.0, 1.0),
            ],
            Self::Polar => {
                let (az, el, dist) = adm_to_spherical(p[0], p[1], p[2]);
                [az, el, dist]
            }
        }
    }
}

/// One table covering several crossover bands at once, in either coordinate
/// space. The per-band gains for each grid cell are stored contiguously
/// (`[cell][band][speaker]`, each band full-size with the speaker scatter baked
/// in), so a lookup localises the cell ONCE and accumulates every band's gains in
/// a single pass — instead of one full lookup (localise + accumulate + scatter)
/// per band. The cost no longer scales with the band count beyond the
/// accumulation itself. Cell order is `axes[2]` (z/distance) slowest, `axes[0]`
/// (x/azimuth) fastest.
pub(crate) struct MultiBandTable {
    axes: [GridAxis; 3],
    coord: CoordSpace,
    /// `[cell][band][num_speakers]`, row-major.
    gains: Vec<f32>,
    n_bands: usize,
    num_speakers: usize,
    /// Read-time only (nearest cell vs trilinear); interior-mutable so the live
    /// toggle updates it without rebuilding the merged table.
    position_interpolation: AtomicBool,
    /// Unique per built table, never zero: what a [`CornerCache`] checks before
    /// trusting the rows it holds, so no rebuild can leave a stale one valid.
    id: u64,
    /// Whether [`Self::sample_cached`] takes its AVX2 build, resolved once
    /// here so the per-sample read never queries the CPU.
    #[cfg(target_arch = "x86_64")]
    blend_avx2: bool,
}

/// Source of [`MultiBandTable::id`]. Starts at 1: zero marks an empty cache.
static NEXT_MULTI_BAND_TABLE_ID: AtomicU64 = AtomicU64::new(1);

/// One object's eight corner rows and one final gain row. A new
/// position or cell is read directly first. Save the result only when
/// it repeats, so a fast sweep never copies rows it won't reuse.
#[derive(Default)]
pub(crate) struct CornerCache {
    table_id: u64,
    position: [u32; 3],
    gains_valid: bool,
    // Lowest and highest corners identify the whole cell, including
    // degenerate brackets where an axis has lower == upper.
    cell: Option<(usize, usize)>,
    corners_valid: bool,
    rows: Vec<f32>,
}

impl CornerCache {
    pub(crate) fn invalidate(&mut self) {
        self.table_id = 0;
    }
}

impl MultiBandTable {
    /// Merge per-band cartesian tables into the unified layout.
    pub(crate) fn build_cartesian(
        bands: &[(CartesianParts<'_>, &[usize])],
        num_speakers: usize,
    ) -> Option<Self> {
        let (first, _) = bands.first()?;
        let axes = [
            GridAxis::Linear(first.x.clone()),
            GridAxis::Linear(first.y.clone()),
            GridAxis::Linear(first.z.clone()),
        ];
        let position_interpolation = first.position_interpolation;
        let cells: Vec<(&[f32], usize, &[usize])> = bands
            .iter()
            .map(|(p, idx)| (p.gains, p.speaker_count, *idx))
            .collect();
        Self::build_inner(
            axes,
            CoordSpace::Cartesian,
            &cells,
            num_speakers,
            position_interpolation,
        )
    }

    /// Merge per-band polar tables into the unified layout. Azimuth is `axes[0]`
    /// (x), elevation `axes[1]` (y), distance `axes[2]` (z), matching the polar
    /// evaluator's `[dist][el][az]` flat cell order.
    pub(crate) fn build_polar(
        bands: &[(PolarParts<'_>, &[usize])],
        num_speakers: usize,
    ) -> Option<Self> {
        let (first, _) = bands.first()?;
        let axes = [
            GridAxis::Azimuth(first.azimuth.clone()),
            GridAxis::Linear(first.elevation.clone()),
            GridAxis::Linear(first.distance.clone()),
        ];
        let position_interpolation = first.position_interpolation;
        let cells: Vec<(&[f32], usize, &[usize])> = bands
            .iter()
            .map(|(p, idx)| (p.gains, p.speaker_count, *idx))
            .collect();
        Self::build_inner(
            axes,
            CoordSpace::Polar,
            &cells,
            num_speakers,
            position_interpolation,
        )
    }

    /// Coordinate-agnostic merge: copies each band's per-cell gains into the
    /// `[cell][band][num_speakers]` grid, scattering band-local speakers to global
    /// indices. All bands must share the grid; returns `None` otherwise.
    fn build_inner(
        axes: [GridAxis; 3],
        coord: CoordSpace,
        bands: &[(&[f32], usize, &[usize])],
        num_speakers: usize,
        position_interpolation: bool,
    ) -> Option<Self> {
        let n_cells = axes[0].len() * axes[1].len() * axes[2].len();
        let n_bands = bands.len();
        for &(src, count, indices) in bands {
            if src.len() != n_cells * count
                || indices.len() != count
                || indices.iter().any(|&i| i >= num_speakers)
            {
                return None;
            }
        }
        let stride = n_bands * num_speakers;
        let mut gains = vec![0.0f32; n_cells * stride];
        // Finish a small group of cells while its output rows are hot
        // instead of streaming through the full table once per band.
        const GROUP: usize = 32;
        for first in (0..n_cells).step_by(GROUP) {
            if first.is_multiple_of(256) {
                crate::background_pool::yield_if_background();
            }
            let end = (first + GROUP).min(n_cells);
            for (b, &(src, count, indices)) in bands.iter().enumerate() {
                if count == 0 {
                    continue;
                }
                let rows = src[first * count..end * count].chunks_exact(count);
                for (i, row) in rows.enumerate() {
                    let offset = (first + i) * stride + b * num_speakers;
                    let dest = &mut gains[offset..offset + num_speakers];
                    for (&value, &idx) in row.iter().zip(indices) {
                        dest[idx] = value;
                    }
                }
            }
        }
        Some(Self {
            axes,
            coord,
            gains,
            n_bands,
            num_speakers,
            position_interpolation: AtomicBool::new(position_interpolation),
            id: NEXT_MULTI_BAND_TABLE_ID.fetch_add(1, Ordering::Relaxed),
            #[cfg(target_arch = "x86_64")]
            blend_avx2: std::arch::is_x86_feature_detected!("avx2"),
        })
    }

    /// Update the read-time interpolation flag without rebuilding the table.
    pub(crate) fn set_position_interpolation(&self, interpolate: bool) {
        self.position_interpolation
            .store(interpolate, Ordering::Relaxed);
    }

    /// Bracket `position` on the three grid axes.
    #[inline(always)]
    fn locate(&self, position: [f32; 3], interpolate: bool) -> [AxisSample; 3] {
        let p = self.coord.to_grid(position);
        [
            self.axes[0].sample(p[0], interpolate),
            self.axes[1].sample(p[1], interpolate),
            self.axes[2].sample(p[2], interpolate),
        ]
    }

    /// Nearest-cell lookup: the cell's row, one band after the other.
    fn copy_nearest(&self, cell: usize, out: &mut BandGains) {
        let cell_stride = self.n_bands * self.num_speakers;
        let base = cell * cell_stride;
        let (Some(src), Some(dst)) = (
            self.gains.get(base..base + cell_stride),
            out.as_mut_slice().get_mut(..cell_stride),
        ) else {
            return;
        };
        for (d, &s) in dst.iter_mut().zip(src) {
            // `0.0 +` reads a `-0.0` table value back as `+0.0`, as the
            // trilinear blend does.
            *d = 0.0 + s;
        }
    }

    /// Trilinear lookup for all bands at `position`. Shapes `out` to `n_bands`
    /// full-size gain sets and fills them (one localisation, the eight corner
    /// rows blended in one pass straight from the table). The lookup for a
    /// caller with no per-object state; an object read every sample goes
    /// through [`Self::sample_cached`].
    pub(crate) fn sample_into(&self, position: [f32; 3], out: &mut BandGains) {
        let interp = self.position_interpolation.load(Ordering::Relaxed);
        let [x, y, z] = self.locate(position, interp);
        let x_len = self.axes[0].len();
        let y_len = self.axes[1].len();
        out.shape(self.n_bands, self.num_speakers);
        if !interp {
            self.copy_nearest(((z.lower * y_len) + y.lower) * x_len + x.lower, out);
            return;
        }
        let band_stride = self.num_speakers;
        let cell_stride = self.n_bands * band_stride;
        let cells = corner_cells(&x, &y, &z, x_len, y_len);
        let weights = corner_weights(&x, &y, &z);
        for (b, g) in out.bands_mut().enumerate() {
            let rows = cells.map(|cell| {
                let base = cell * cell_stride + b * band_stride;
                self.gains.get(base..base + band_stride).unwrap_or(&[])
            });
            blend_corner_rows(rows, weights, g);
        }
    }

    /// Reuse interpolated gains only when the table and all position
    /// bits agree, including the sign of zero. Nearest reads bypass the cache.
    pub(crate) fn sample_cached(
        &self,
        cache: &mut CornerCache,
        position: [f32; 3],
        out: &mut BandGains,
    ) {
        #[cfg(target_arch = "x86_64")]
        if self.blend_avx2 {
            // SAFETY: `blend_avx2` is only set after the running CPU reported
            // AVX2, the one feature `sample_cached_avx2` is compiled with
            // beyond the baseline.
            unsafe { self.sample_cached_avx2(cache, position, out) };
            return;
        }
        self.sample_cached_body(cache, position, out);
    }

    /// Compute eight gain entries at a time, in the portable summation order.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn sample_cached_avx2(&self, cache: &mut CornerCache, position: [f32; 3], out: &mut BandGains) {
        self.sample_cached_body(cache, position, out);
    }

    /// The read, inlined into each of its builds.
    #[inline(always)]
    fn sample_cached_body(&self, cache: &mut CornerCache, position: [f32; 3], out: &mut BandGains) {
        let interp = self.position_interpolation.load(Ordering::Relaxed);
        out.shape(self.n_bands, self.num_speakers);
        let stride = out.as_slice().len();
        if stride == 0 {
            return;
        }
        let x_len = self.axes[0].len();
        let y_len = self.axes[1].len();
        if !interp {
            let [x, y, z] = self.locate(position, false);
            self.copy_nearest(((z.lower * y_len) + y.lower) * x_len + x.lower, out);
            return;
        }
        let bits = position.map(f32::to_bits);
        let repeat = cache.table_id == self.id && cache.position == bits;
        if cache.table_id != self.id {
            cache.cell = None;
            cache.rows.resize(9 * stride, 0.0);
            cache.table_id = self.id;
        }
        let (gains, corners) = cache.rows.split_at_mut(stride);
        if repeat && cache.gains_valid {
            out.as_mut_slice().copy_from_slice(gains);
            return;
        }
        let [x, y, z] = self.locate(position, true);
        let low = ((z.lower * y_len) + y.lower) * x_len + x.lower;
        let high = ((z.upper * y_len) + y.upper) * x_len + x.upper;
        let key = (low, high);
        if cache.cell != Some(key) {
            cache.cell = Some(key);
            cache.corners_valid = false;
            blend_flat_sample(
                &self.gains,
                stride,
                x_len,
                y_len,
                &x,
                &y,
                &z,
                out.as_mut_slice(),
            );
        } else {
            if !cache.corners_valid {
                let cells = corner_cells(&x, &y, &z, x_len, y_len);
                for (row, cell) in corners.chunks_exact_mut(stride).zip(cells) {
                    let base = cell * stride;
                    match self.gains.get(base..base + stride) {
                        Some(src) => row.copy_from_slice(src),
                        None => row.fill(0.0),
                    }
                }
                cache.corners_valid = true;
            }
            let mut corner_rows = corners.chunks_exact(stride);
            let rows = std::array::from_fn(|_| corner_rows.next().unwrap_or(&[]));
            blend_corner_rows(rows, corner_weights(&x, &y, &z), out.as_mut_slice());
        }
        cache.gains_valid = repeat;
        if repeat {
            gains.copy_from_slice(out.as_slice());
        }
        cache.position = bits;
    }
}

/// [`sample_polar_table_lut`] into gains of its own, for the tests.
#[cfg(test)]
fn polar_table_gains(
    table: &[f32],
    speaker_count: usize,
    azimuth: &AzimuthLut,
    elevation: &AxisLut,
    distance: &AxisLut,
    position: [f32; 3],
    interpolate: bool,
) -> Vec<f32> {
    let mut gains = vec![0.0; speaker_count];
    let table = PolarParts {
        gains: table,
        speaker_count,
        azimuth,
        elevation,
        distance,
        position_interpolation: interpolate,
    };
    sample_polar_table_lut(table, position, &mut gains);
    gains
}

/// [`sample_cartesian_table`] into gains of its own, for the tests.
#[cfg(test)]
fn cartesian_table_gains(
    table: &[f32],
    speaker_count: usize,
    x_axis: &AxisLut,
    y_axis: &AxisLut,
    z_axis: &AxisLut,
    position: [f32; 3],
    interpolate: bool,
) -> Vec<f32> {
    let mut gains = vec![0.0; speaker_count];
    let table = CartesianParts {
        gains: table,
        speaker_count,
        x: x_axis,
        y: y_axis,
        z: z_axis,
        position_interpolation: interpolate,
    };
    sample_cartesian_table(table, position, &mut gains);
    gains
}

/// Reference polar lookup over the raw `*_positions` arrays (per-call wrapped
/// scan / binary search). Superseded at runtime by [`sample_polar_table_lut`];
/// retained as the parity oracle for the LUT path's tests.
#[cfg(test)]
pub(crate) fn sample_polar_table(
    table: &[f32],
    speaker_count: usize,
    azimuth_positions: &[f32],
    elevation_positions: &[f32],
    distance_positions: &[f32],
    position: [f32; 3],
    interpolate: bool,
) -> Vec<f32> {
    let azimuth = sample_wrapped_axis(azimuth_positions, wrap_degrees(position[0]), interpolate);
    let elevation = sample_axis(
        elevation_positions,
        position[1].clamp(
            *elevation_positions.first().unwrap_or(&-90.0),
            *elevation_positions.last().unwrap_or(&90.0),
        ),
        interpolate,
    );
    let distance = sample_axis(
        distance_positions,
        position[2].clamp(0.0, *distance_positions.last().unwrap_or(&0.0)),
        interpolate,
    );
    let mut gains = vec![0.0f32; speaker_count];
    if !interpolate {
        write_flat_sample(
            table,
            speaker_count,
            azimuth_positions.len(),
            elevation_positions.len(),
            azimuth.lower,
            elevation.lower,
            distance.lower,
            &mut gains,
        );
        return gains;
    }

    for (id, wd) in [
        (distance.lower, 1.0 - distance.fraction),
        (distance.upper, distance.fraction),
    ] {
        for (ie, we) in [
            (elevation.lower, 1.0 - elevation.fraction),
            (elevation.upper, elevation.fraction),
        ] {
            for (ia, wa) in [
                (azimuth.lower, 1.0 - azimuth.fraction),
                (azimuth.upper, azimuth.fraction),
            ] {
                let weight = wa * we * wd;
                if weight <= 0.0 {
                    continue;
                }
                accumulate_flat_sample(
                    table,
                    speaker_count,
                    azimuth_positions.len(),
                    elevation_positions.len(),
                    ia,
                    ie,
                    id,
                    weight,
                    &mut gains,
                );
            }
        }
    }
    gains
}

fn write_flat_sample(
    table: &[f32],
    speaker_count: usize,
    x_len: usize,
    y_len: usize,
    x_index: usize,
    y_index: usize,
    z_index: usize,
    gains: &mut [f32],
) {
    let offset = flat_sample_offset(speaker_count, x_len, y_len, x_index, y_index, z_index);
    // Slice both sides up front so the copy is bounds-check-free and vectorizable.
    gains[..speaker_count].copy_from_slice(&table[offset..offset + speaker_count]);
}

/// The per-corner accumulation the one-pass blend replaced, kept as the
/// reference the tests compare it against.
#[cfg(test)]
fn accumulate_flat_sample(
    table: &[f32],
    speaker_count: usize,
    x_len: usize,
    y_len: usize,
    x_index: usize,
    y_index: usize,
    z_index: usize,
    weight: f32,
    gains: &mut [f32],
) {
    let offset = flat_sample_offset(speaker_count, x_len, y_len, x_index, y_index, z_index);
    // Slice both sides so the weighted accumulation is bounds-check-free and the
    // compiler can vectorize the multiply-add over speakers.
    let row = &table[offset..offset + speaker_count];
    for (g, &t) in gains[..speaker_count].iter_mut().zip(row) {
        *g += t * weight;
    }
}

fn flat_sample_offset(
    speaker_count: usize,
    x_len: usize,
    y_len: usize,
    x_index: usize,
    y_index: usize,
    z_index: usize,
) -> usize {
    (((z_index * y_len) + y_index) * x_len + x_index) * speaker_count
}

fn sample_axis(values: &[f32], position: f32, interpolate: bool) -> AxisSample {
    if values.len() <= 1 {
        return AxisSample {
            lower: 0,
            upper: 0,
            fraction: 0.0,
        };
    }
    if !interpolate {
        let nearest = values
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| ((*a - position).abs()).total_cmp(&((*b - position).abs())))
            .map(|(index, _)| index)
            .unwrap_or(0);
        return AxisSample {
            lower: nearest,
            upper: nearest,
            fraction: 0.0,
        };
    }
    if position <= values[0] {
        return AxisSample {
            lower: 0,
            upper: 0,
            fraction: 0.0,
        };
    }
    // Fast path: assume an evenly-spaced axis (true for the cartesian x/y axes
    // and the polar elevation/distance axes) and jump straight to the bracket in
    // O(1). Verify the guess against its neighbours so a non-uniform axis (e.g.
    // the two-region cartesian z) correctly falls through to the binary search.
    // The fraction is computed from the stored grid values either way, so the
    // result is bit-identical to the search path.
    let last = values.len() - 1;
    let step = (values[last] - values[0]) / last as f32;
    if step > 0.0 {
        let guess = (((position - values[0]) / step) as usize).min(last - 1);
        if position >= values[guess] && position <= values[guess + 1] {
            let span = (values[guess + 1] - values[guess]).max(1e-6);
            return AxisSample {
                lower: guess,
                upper: guess + 1,
                fraction: ((position - values[guess]) / span).clamp(0.0, 1.0),
            };
        }
    }
    let upper = values.partition_point(|value| *value < position);
    if upper >= values.len() {
        let last = values.len() - 1;
        return AxisSample {
            lower: last,
            upper: last,
            fraction: 0.0,
        };
    }
    let lower = upper.saturating_sub(1);
    let span = (values[upper] - values[lower]).max(1e-6);
    AxisSample {
        lower,
        upper,
        fraction: ((position - values[lower]) / span).clamp(0.0, 1.0),
    }
}

fn sample_wrapped_axis(values: &[f32], position: f32, interpolate: bool) -> AxisSample {
    if values.len() <= 1 {
        return AxisSample {
            lower: 0,
            upper: 0,
            fraction: 0.0,
        };
    }
    if !interpolate {
        let nearest = values
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                wrapped_angle_distance(**a, position)
                    .total_cmp(&wrapped_angle_distance(**b, position))
            })
            .map(|(index, _)| index)
            .unwrap_or(0);
        return AxisSample {
            lower: nearest,
            upper: nearest,
            fraction: 0.0,
        };
    }
    let mut best = AxisSample {
        lower: 0,
        upper: 0,
        fraction: 0.0,
    };
    let mut best_distance = f32::MAX;
    for index in 0..values.len() {
        let next = (index + 1) % values.len();
        let start = values[index];
        let end = if next == 0 {
            values[0] + 360.0
        } else {
            values[next]
        };
        let value = if position < start {
            position + 360.0
        } else {
            position
        };
        if value < start || value > end {
            continue;
        }
        let span = (end - start).max(1e-6);
        return AxisSample {
            lower: index,
            upper: next,
            fraction: ((value - start) / span).clamp(0.0, 1.0),
        };
    }
    for (index, axis) in values.iter().enumerate() {
        let distance = wrapped_angle_distance(*axis, position);
        if distance < best_distance {
            best_distance = distance;
            best = AxisSample {
                lower: index,
                upper: index,
                fraction: 0.0,
            };
        }
    }
    best
}

use omniphony_geometry::f32::wrap_deg as wrap_degrees;

// The local version took `(a - b).abs()` before `rem_euclid`; the crate's does
// not. `rem_euclid` is already non-negative, and for a negative delta it yields
// `360 - |delta| mod 360`, which the following `min` folds back to the same
// answer — so the two agree for every input.
use omniphony_geometry::f32::wrapped_distance_deg as wrapped_angle_distance;

#[cfg(test)]
mod cartesian_lookup_bench {
    //! Microbench of the cartesian table lookup, contrasting the production
    //! `AxisLut` (division-free `inv_step` index for x/y + split z) against the
    //! generic binary-search path (`AxisLut::Irregular`, the pre-optimisation
    //! behaviour). Both go through `sample_cartesian_table`, so this isolates the
    //! lookup-localisation cost the `inv_step` precompute removed.
    //!
    //! Run: cargo test -p renderer --release cartesian_lookup_bench -- --ignored --nocapture
    use super::*;
    use std::hint::black_box;
    use std::time::Instant;

    #[test]
    #[ignore = "microbenchmark, run explicitly: cargo test -p renderer --release \
                cartesian_lookup_bench -- --ignored --nocapture"]
    fn inv_step_vs_search() {
        let sc = 12usize;
        let xs = evenly_spaced_axis(31, -1.0, 1.0);
        let ys = evenly_spaced_axis(31, -1.0, 1.0);
        let zs = cartesian_z_axis(15, 15);
        let (nx, ny, nz) = (xs.len(), ys.len(), zs.len());
        let mut table = vec![0.0f32; nx * ny * nz * sc];
        for (i, v) in table.iter_mut().enumerate() {
            *v = ((i * 2654435761) % 1000) as f32 / 1000.0;
        }

        // Production luts (uniform x/y, split z) vs forced binary-search luts.
        let (fx, fy, fz) = (
            AxisLut::from_values(&xs),
            AxisLut::from_values(&ys),
            AxisLut::from_values(&zs),
        );
        let (sx, sy, sz) = (
            AxisLut::Irregular(xs.clone()),
            AxisLut::Irregular(ys.clone()),
            AxisLut::Irregular(zs.clone()),
        );

        let n = 40;
        let positions: Vec<[f32; 3]> = (0..n)
            .map(|s| {
                let t = s as f32 / (n - 1) as f32;
                [-0.3 + 0.6 * t, -0.2 + 0.4 * t, -0.1 + 0.3 * t]
            })
            .collect();

        let reps = 300_000;
        let run = |x: &AxisLut, y: &AxisLut, z: &AxisLut| {
            for p in &positions {
                black_box(cartesian_table_gains(&table, sc, x, y, z, *p, true));
            }
        };
        run(&fx, &fy, &fz); // warm up

        let t0 = Instant::now();
        for _ in 0..reps {
            run(&fx, &fy, &fz);
        }
        let inv = t0.elapsed();

        let t1 = Instant::now();
        for _ in 0..reps {
            run(&sx, &sy, &sz);
        }
        let search = t1.elapsed();

        let calls = (reps * n) as f64;
        let inv_ns = inv.as_secs_f64() * 1e9 / calls;
        let search_ns = search.as_secs_f64() * 1e9 / calls;
        eprintln!(
            "cartesian lookup: inv_step {inv_ns:.1} ns/call | binary-search {search_ns:.1} ns/call \
             | inv_step is {:.0}% faster",
            (search_ns - inv_ns) / search_ns * 100.0,
        );
    }
}

#[cfg(test)]
mod polar_lut_tests {
    //! Bit-equivalence guards for the division-free polar lookup
    //! (`sample_polar_table_lut` + `AzimuthLut`) against the reference scan path
    //! (`sample_polar_table`), which is the production behaviour it replaces.
    use super::*;

    /// Deterministic, reproducible "table" value for a flat index.
    fn synth(i: usize) -> f32 {
        let x = (i as u32).wrapping_mul(2_654_435_761);
        ((x >> 8) & 0xffff) as f32 / 65535.0 - 0.5
    }

    /// Sweep azimuth / elevation / distance over in-cell offsets (avoiding exact
    /// midpoints, where nearest-mode tie-breaking is allowed to differ) plus a few
    /// out-of-range values (to exercise clamping), and require the LUT lookup to
    /// match the reference within f32 rounding, in both interpolate and nearest
    /// modes.
    #[test]
    fn polar_lut_matches_reference() {
        let azimuth_positions = polar_azimuth_axis(24);
        let elevation_positions = polar_elevation_axis(9, true);
        let distance_positions = evenly_spaced_axis(6, 0.0, 2.0);
        let speaker_count = 7;
        let n = azimuth_positions.len() * elevation_positions.len() * distance_positions.len();
        let table: Vec<f32> = (0..n * speaker_count).map(synth).collect();

        let az_lut = AzimuthLut::from_values(&azimuth_positions);
        let el_lut = AxisLut::from_values(&elevation_positions);
        let dist_lut = AxisLut::from_values(&distance_positions);

        // Build sweep points: each grid point plus 0.3 / 0.7 of a step, plus a few
        // out-of-range probes.
        let sweep = |grid: &[f32], lo: f32, hi: f32| -> Vec<f32> {
            let step = (grid[grid.len() - 1] - grid[0]) / (grid.len() - 1) as f32;
            let mut v = Vec::new();
            for &g in grid {
                v.push(g);
                v.push(g + 0.3 * step);
                v.push(g + 0.7 * step);
            }
            v.push(lo - 5.0);
            v.push(hi + 5.0);
            v
        };
        let az_sweep = sweep(&azimuth_positions, -180.0, 180.0);
        let el_sweep = sweep(&elevation_positions, -90.0, 90.0);
        let dist_sweep = sweep(&distance_positions, 0.0, 2.0);

        for &interpolate in &[true, false] {
            let mut max_diff = 0.0f32;
            for &az in &az_sweep {
                for &el in &el_sweep {
                    for &dist in &dist_sweep {
                        let reference = sample_polar_table(
                            &table,
                            speaker_count,
                            &azimuth_positions,
                            &elevation_positions,
                            &distance_positions,
                            [az, el, dist],
                            interpolate,
                        );
                        let lut = polar_table_gains(
                            &table,
                            speaker_count,
                            &az_lut,
                            &el_lut,
                            &dist_lut,
                            [az, el, dist],
                            interpolate,
                        );
                        for (a, b) in reference.iter().zip(lut.iter()) {
                            max_diff = max_diff.max((a - b).abs());
                        }
                    }
                }
            }
            assert!(
                max_diff < 1e-5,
                "polar LUT vs reference mismatch (interpolate={interpolate}): max diff {max_diff}"
            );
        }
    }

    #[test]
    fn factored_polar_grid_keeps_the_exact_adm_coordinates() {
        let az = polar_azimuth_axis(73);
        let el = polar_elevation_axis(37, true);
        let distances = [0.0, 0.125, 0.81, 1.0, 1.48];
        let position = polar_grid_positions(&az, &el, &distances);
        for (di, &d) in distances.iter().enumerate() {
            for (ei, &e) in el.iter().enumerate() {
                for (ai, &a) in az.iter().enumerate() {
                    let (x, y, z) = crate::spatial_vbap::spherical_to_adm(a, e, d);
                    let expected = [x as f64, y as f64, z as f64];
                    assert_eq!(
                        position(di * el.len() + ei, ai).map(f64::to_bits),
                        expected.map(f64::to_bits)
                    );
                }
            }
        }
    }

    #[test]
    fn uniform_azimuth_matches_wrapping_and_modulo_bit_for_bit() {
        for len in [2, 16, 72, 360] {
            let lut = AzimuthLut::from_values(&polar_azimuth_axis(len));
            let AzimuthLut::WrappedUniform { min, inv_step, .. } = lut else {
                panic!("expected a uniform axis")
            };
            let angles = (-4096..=4096).map(|i| i as f32 * 0.173).chain([
                -180.0,
                -0.0,
                0.0,
                180.0,
                540.0,
                f32::from_bits(180f32.to_bits() - 1),
                f32::from_bits(180f32.to_bits() + 1),
            ]);
            for angle in angles {
                let f = (wrap_degrees(angle) - min) * inv_step;
                let lower = (f.floor() as usize) % len;
                let a = lut.sample(angle, true);
                assert_eq!(
                    (a.lower, a.upper, a.fraction.to_bits()),
                    (lower, (lower + 1) % len, (f - f.floor()).to_bits())
                );
                let b = lut.sample(angle, false);
                assert_eq!(b.lower, ((f + 0.5).floor() as usize) % len);
            }
        }
    }

    /// The wrapped azimuth seam must read the same physical cell as the reference.
    /// At the `±180°` boundary index `len-1` and index `0` are `360°` apart; the
    /// two paths may name the bracket differently (e.g. `{15,0,1.0}` vs
    /// `{0,1,0.0}`) yet must yield the same interpolated value. Compare the actual
    /// weighted read, which is the invariant that matters.
    #[test]
    fn azimuth_seam_wraps_like_reference() {
        let values = polar_azimuth_axis(16);
        let lut = AzimuthLut::from_values(&values);
        assert!(matches!(lut, AzimuthLut::WrappedUniform { .. }));
        let tbl: Vec<f32> = (0..values.len()).map(synth).collect();
        let read = |s: AxisSample| tbl[s.lower] * (1.0 - s.fraction) + tbl[s.upper] * s.fraction;
        let step = 360.0 / values.len() as f32;
        for &pos in &[
            180.0 - 0.25 * step,
            180.0,
            -180.0,
            -180.0 + 0.25 * step,
            540.0,
        ] {
            let want = read(sample_wrapped_axis(&values, wrap_degrees(pos), true));
            let got = read(lut.sample(pos, true));
            assert!(
                (want - got).abs() < 1e-5,
                "azimuth seam mismatch at {pos}: want {want} got {got}"
            );
        }
    }
}

#[cfg(test)]
mod one_pass_blend_tests {
    //! Bit-identity guards for the one-pass corner blend and the per-object
    //! [`CornerCache`]: every lookup must return exactly the gains of the
    //! per-corner accumulation it replaced — one pass over the output per
    //! corner, a zero-weight corner skipped — which is kept here as the
    //! reference.
    use super::*;

    /// Deterministic table value: mostly gains in `[0, 1)`, with exact zeros
    /// (speakers a band does not feed), negative values and a few `-0.0`, so
    /// the sign-of-zero cases of the blend are on the table too.
    fn synth(i: usize) -> f32 {
        let x = (i as u32).wrapping_mul(2_654_435_761);
        match (x >> 4) % 11 {
            0 | 1 | 2 => 0.0,
            3 => -0.0,
            4 => -(((x >> 8) & 0xffff) as f32 / 65535.0),
            _ => ((x >> 8) & 0xffff) as f32 / 65535.0,
        }
    }

    fn bits<G: std::ops::Deref<Target = [f32]>>(gains: &[G]) -> Vec<Vec<u32>> {
        gains
            .iter()
            .map(|g| g.iter().map(|v| v.to_bits()).collect())
            .collect()
    }

    /// [`bits`] of the sets of a [`BandGains`].
    fn band_bits(gains: &BandGains) -> Vec<Vec<u32>> {
        bits(&gains.bands().collect::<Vec<_>>())
    }

    /// The multi-band lookup as one accumulation pass per corner, into one
    /// vector per band.
    fn reference_sample_into(table: &MultiBandTable, position: [f32; 3], out: &mut Vec<Vec<f32>>) {
        let interp = table.position_interpolation.load(Ordering::Relaxed);
        let p = table.coord.to_grid(position);
        let x = table.axes[0].sample(p[0], interp);
        let y = table.axes[1].sample(p[1], interp);
        let z = table.axes[2].sample(p[2], interp);
        let x_len = table.axes[0].len();
        let y_len = table.axes[1].len();
        let band_stride = table.num_speakers;
        let cell_stride = table.n_bands * table.num_speakers;

        out.clear();
        out.resize(table.n_bands, vec![0.0; table.num_speakers]);

        let gains = &table.gains;
        let mut accumulate = |ix: usize, iy: usize, iz: usize, weight: f32| {
            let cell_base = (((iz * y_len) + iy) * x_len + ix) * cell_stride;
            for (b, g) in out.iter_mut().enumerate() {
                let base = cell_base + b * band_stride;
                let src = &gains[base..base + band_stride];
                for (d, &s) in g[..band_stride].iter_mut().zip(src) {
                    *d += s * weight;
                }
            }
        };

        if !interp {
            accumulate(x.lower, y.lower, z.lower, 1.0);
            return;
        }
        for (iz, wz) in [(z.lower, 1.0 - z.fraction), (z.upper, z.fraction)] {
            for (iy, wy) in [(y.lower, 1.0 - y.fraction), (y.upper, y.fraction)] {
                for (ix, wx) in [(x.lower, 1.0 - x.fraction), (x.upper, x.fraction)] {
                    let weight = wx * wy * wz;
                    if weight <= 0.0 {
                        continue;
                    }
                    accumulate(ix, iy, iz, weight);
                }
            }
        }
    }

    /// The single-band trilinear read as one accumulation pass per corner.
    fn reference_flat_sample(
        table: &[f32],
        speaker_count: usize,
        x_len: usize,
        y_len: usize,
        [x, y, z]: [AxisSample; 3],
        interpolate: bool,
    ) -> Vec<f32> {
        let mut gains = vec![0.0; speaker_count];
        if !interpolate {
            write_flat_sample(
                table,
                speaker_count,
                x_len,
                y_len,
                x.lower,
                y.lower,
                z.lower,
                &mut gains,
            );
            return gains;
        }
        for (iz, wz) in [(z.lower, 1.0 - z.fraction), (z.upper, z.fraction)] {
            for (iy, wy) in [(y.lower, 1.0 - y.fraction), (y.upper, y.fraction)] {
                for (ix, wx) in [(x.lower, 1.0 - x.fraction), (x.upper, x.fraction)] {
                    let weight = wx * wy * wz;
                    if weight <= 0.0 {
                        continue;
                    }
                    accumulate_flat_sample(
                        table,
                        speaker_count,
                        x_len,
                        y_len,
                        ix,
                        iy,
                        iz,
                        weight,
                        &mut gains,
                    );
                }
            }
        }
        gains
    }

    /// Band-local speaker sets of a three-band, 14-speaker layout.
    const BANDS: [&[usize]; 3] = [
        &[0, 1, 2, 5, 12, 13],
        &[0, 1, 2, 3, 5, 7, 11, 12, 13],
        &[0, 1, 2, 3, 5, 7, 9, 10, 12, 13],
    ];
    const NUM_SPEAKERS: usize = 14;

    fn cartesian_table(seed: usize, irregular: bool) -> MultiBandTable {
        let xs = evenly_spaced_axis(9, -1.0, 1.0);
        let ys = evenly_spaced_axis(7, -1.0, 1.0);
        let zs = cartesian_z_axis(5, 2);
        let cells = xs.len() * ys.len() * zs.len();
        let lut = |values: &[f32]| {
            if irregular {
                AxisLut::Irregular(values.to_vec())
            } else {
                AxisLut::from_values(values)
            }
        };
        let (x, y, z) = (lut(&xs), lut(&ys), lut(&zs));
        let band_tables: Vec<Vec<f32>> = BANDS
            .iter()
            .enumerate()
            .map(|(b, idx)| {
                (0..cells * idx.len())
                    .map(|i| synth(seed + b * 1_000_003 + i))
                    .collect()
            })
            .collect();
        let parts: Vec<(CartesianParts<'_>, &[usize])> = band_tables
            .iter()
            .zip(BANDS)
            .map(|(gains, idx)| {
                (
                    CartesianParts {
                        gains,
                        speaker_count: idx.len(),
                        x: &x,
                        y: &y,
                        z: &z,
                        position_interpolation: true,
                    },
                    idx,
                )
            })
            .collect();
        MultiBandTable::build_cartesian(&parts, NUM_SPEAKERS).expect("cartesian table")
    }

    fn polar_table(seed: usize) -> MultiBandTable {
        let az = polar_azimuth_axis(16);
        let el = polar_elevation_axis(7, true);
        let dist = evenly_spaced_axis(4, 0.0, 2.0);
        let cells = az.len() * el.len() * dist.len();
        let (az_lut, el_lut, dist_lut) = (
            AzimuthLut::from_values(&az),
            AxisLut::from_values(&el),
            AxisLut::from_values(&dist),
        );
        let band_tables: Vec<Vec<f32>> = BANDS
            .iter()
            .enumerate()
            .map(|(b, idx)| {
                (0..cells * idx.len())
                    .map(|i| synth(seed + b * 1_000_003 + i))
                    .collect()
            })
            .collect();
        let parts: Vec<(PolarParts<'_>, &[usize])> = band_tables
            .iter()
            .zip(BANDS)
            .map(|(gains, idx)| {
                (
                    PolarParts {
                        gains,
                        speaker_count: idx.len(),
                        azimuth: &az_lut,
                        elevation: &el_lut,
                        distance: &dist_lut,
                        position_interpolation: true,
                    },
                    idx,
                )
            })
            .collect();
        MultiBandTable::build_polar(&parts, NUM_SPEAKERS).expect("polar table")
    }

    /// ADM positions that land on grid nodes (zero-weight corners), inside
    /// cells, on the cube faces and outside the cube (clamped), in an order
    /// that both dwells in a cell and jumps between cells.
    fn sweep() -> Vec<[f32; 3]> {
        let mut positions = Vec::new();
        let steps = [
            -1.3f32, -1.0, -0.75, -0.5, -0.31, 0.0, 0.2, 0.25, 0.5, 0.77, 1.0, 1.2,
        ];
        for &z in &[-1.0f32, -0.5, -0.2, 0.0, 0.25, 0.4, 1.0, 1.4] {
            for &y in &steps {
                for &x in &steps {
                    positions.push([x, y, z]);
                }
            }
        }
        // A slow drift: hundreds of consecutive reads in the same cell, then
        // the next one, as a moving object does.
        for i in 0..4000 {
            let t = i as f32 / 4000.0;
            positions.push([-0.9 + 1.7 * t, 0.8 - 1.5 * t, -0.4 + 1.1 * t]);
        }
        // Back and forth across one cell boundary.
        for i in 0..64 {
            let x = if i % 2 == 0 { 0.249 } else { 0.251 };
            positions.push([x, 0.1, 0.3]);
        }
        positions
    }

    fn assert_lookups_match_reference(table: &MultiBandTable, label: &str) {
        let mut reference = Vec::new();
        let mut direct = BandGains::new();
        let mut cached = BandGains::new();
        let mut cache = CornerCache::default();
        for interpolate in [true, false, true] {
            table.set_position_interpolation(interpolate);
            for position in sweep() {
                reference_sample_into(table, position, &mut reference);
                table.sample_into(position, &mut direct);
                table.sample_cached(&mut cache, position, &mut cached);
                assert_eq!(
                    band_bits(&direct),
                    bits(&reference),
                    "{label}: direct lookup at {position:?} (interpolate={interpolate})"
                );
                assert_eq!(
                    band_bits(&cached),
                    bits(&reference),
                    "{label}: cached lookup at {position:?} (interpolate={interpolate})"
                );
            }
        }
    }

    #[test]
    fn multi_band_cartesian_lookup_is_bit_identical_to_per_corner_accumulation() {
        assert_lookups_match_reference(&cartesian_table(1, false), "cartesian");
    }

    /// Irregular axes bracket a position at or below the first node with
    /// `lower == upper`: the degenerate cells the cache key has to tell apart.
    #[test]
    fn multi_band_irregular_axes_lookup_is_bit_identical() {
        assert_lookups_match_reference(&cartesian_table(2, true), "irregular");
    }

    #[test]
    fn multi_band_polar_lookup_is_bit_identical_to_per_corner_accumulation() {
        assert_lookups_match_reference(&polar_table(3), "polar");
    }

    #[test]
    fn repeated_gains_track_the_exact_position_table_and_interpolation_mode() {
        let mut cache = CornerCache::default();
        let mut out = BandGains::new();
        let mut reference = Vec::new();
        for table in [
            cartesian_table(1, false),
            cartesian_table(2, false),
            polar_table(3),
        ] {
            let pos = [0.31, -0.2, 0.4];
            for p in [
                pos,
                [0.310001, -0.2, 0.4],
                [0.0, -0.2, 0.4],
                [-0.0, -0.2, 0.4],
                pos,
            ] {
                for interpolate in [true, true, true, false, true] {
                    table.set_position_interpolation(interpolate);
                    reference_sample_into(&table, p, &mut reference);
                    out.as_mut_slice().fill(f32::NAN);
                    table.sample_cached(&mut cache, p, &mut out);
                    assert_eq!(band_bits(&out), bits(&reference));
                }
            }
            cache.invalidate();
            table.sample_cached(&mut cache, pos, &mut out);
            assert_eq!(band_bits(&out), bits(&reference));
            for _ in 0..2 {
                table.sample_cached(&mut cache, pos, &mut out);
            }
        }
    }

    /// One cache read against several tables in turn — same grid and other
    /// values, another coordinate space, another shape — must never hand back
    /// the rows of the table it was last filled from.
    #[test]
    fn corner_cache_never_serves_another_table() {
        let tables = [
            cartesian_table(10, false),
            cartesian_table(11, false),
            polar_table(12),
            cartesian_table(10, true),
        ];
        let position = [0.3, -0.2, 0.4];
        let mut cache = CornerCache::default();
        let mut reference = Vec::new();
        let mut cached = BandGains::new();
        for round in 0..3 {
            for (t, table) in tables.iter().enumerate() {
                reference_sample_into(table, position, &mut reference);
                table.sample_cached(&mut cache, position, &mut cached);
                assert_eq!(
                    band_bits(&cached),
                    bits(&reference),
                    "round {round}, table {t}: cache served a stale cell"
                );
            }
        }
        // The same grid with a different band count and width.
        let xs = AxisLut::from_values(&evenly_spaced_axis(9, -1.0, 1.0));
        let ys = AxisLut::from_values(&evenly_spaced_axis(7, -1.0, 1.0));
        let zs = AxisLut::from_values(&cartesian_z_axis(5, 2));
        let cells = xs.len() * ys.len() * zs.len();
        let narrow: Vec<f32> = (0..cells * 3).map(|i| synth(77 + i)).collect();
        let part = CartesianParts {
            gains: &narrow,
            speaker_count: 3,
            x: &xs,
            y: &ys,
            z: &zs,
            position_interpolation: true,
        };
        let indices: [&[usize]; 2] = [&[0, 1, 2], &[2, 3, 4]];
        let small =
            MultiBandTable::build_cartesian(&[(part, indices[0]), (part, indices[1])], 5).unwrap();
        reference_sample_into(&small, position, &mut reference);
        small.sample_cached(&mut cache, position, &mut cached);
        assert_eq!(band_bits(&cached), bits(&reference), "narrower table");
        assert_eq!((cached.n_bands(), cached.num_speakers()), (2, 5));

        // An emptied cache refills.
        cache.invalidate();
        tables[0].sample_cached(&mut cache, position, &mut cached);
        reference_sample_into(&tables[0], position, &mut reference);
        assert_eq!(band_bits(&cached), bits(&reference), "after invalidate");
    }

    #[test]
    fn single_band_cartesian_lookup_is_bit_identical_to_per_corner_accumulation() {
        let xs = evenly_spaced_axis(9, -1.0, 1.0);
        let ys = evenly_spaced_axis(7, -1.0, 1.0);
        let zs = cartesian_z_axis(5, 2);
        let speaker_count = 11;
        let table: Vec<f32> = (0..xs.len() * ys.len() * zs.len() * speaker_count)
            .map(|i| synth(500 + i))
            .collect();
        for irregular in [false, true] {
            let lut = |values: &[f32]| {
                if irregular {
                    AxisLut::Irregular(values.to_vec())
                } else {
                    AxisLut::from_values(values)
                }
            };
            let (x, y, z) = (lut(&xs), lut(&ys), lut(&zs));
            for interpolate in [true, false] {
                for position in sweep() {
                    let got = cartesian_table_gains(
                        &table,
                        speaker_count,
                        &x,
                        &y,
                        &z,
                        position,
                        interpolate,
                    );
                    let brackets = [
                        x.sample(position[0].clamp(-1.0, 1.0), interpolate),
                        y.sample(position[1].clamp(-1.0, 1.0), interpolate),
                        z.sample(position[2].clamp(-1.0, 1.0), interpolate),
                    ];
                    let want = reference_flat_sample(
                        &table,
                        speaker_count,
                        x.len(),
                        y.len(),
                        brackets,
                        interpolate,
                    );
                    assert_eq!(
                        bits(&[got]),
                        bits(&[want]),
                        "cartesian at {position:?} (interpolate={interpolate}, irregular={irregular})"
                    );
                }
            }
        }
    }

    #[test]
    fn single_band_polar_lookup_is_bit_identical_to_per_corner_accumulation() {
        let az = polar_azimuth_axis(16);
        let el = polar_elevation_axis(7, true);
        let dist = evenly_spaced_axis(4, 0.0, 2.0);
        let speaker_count = 11;
        let table: Vec<f32> = (0..az.len() * el.len() * dist.len() * speaker_count)
            .map(|i| synth(900 + i))
            .collect();
        let (az_lut, el_lut, dist_lut) = (
            AzimuthLut::from_values(&az),
            AxisLut::from_values(&el),
            AxisLut::from_values(&dist),
        );
        for interpolate in [true, false] {
            for position in sweep() {
                let (a, e, d) = adm_to_spherical(position[0], position[1], position[2]);
                let got = polar_table_gains(
                    &table,
                    speaker_count,
                    &az_lut,
                    &el_lut,
                    &dist_lut,
                    [a, e, d],
                    interpolate,
                );
                let brackets = [
                    az_lut.sample(a, interpolate),
                    el_lut.sample(e, interpolate),
                    dist_lut.sample(d, interpolate),
                ];
                let want = reference_flat_sample(
                    &table,
                    speaker_count,
                    az_lut.len(),
                    el_lut.len(),
                    brackets,
                    interpolate,
                );
                assert_eq!(
                    bits(&[got]),
                    bits(&[want]),
                    "polar at {position:?} (interpolate={interpolate})"
                );
            }
        }
    }

    /// The premise the blend rests on, checked rather than assumed: adding a
    /// zero-weight corner leaves a running sum that started at `+0.0` with the
    /// bits it had, whatever the sign of the table value or of the sum.
    #[test]
    fn a_zero_weight_corner_adds_nothing() {
        let sums = [
            0.0f32,
            1.0e-30,
            -1.0e-30,
            0.37,
            -0.37,
            f32::MAX,
            f32::MIN_POSITIVE,
        ];
        let values = [
            0.0f32,
            -0.0,
            0.5,
            -0.5,
            1.0e-38,
            -1.0e-38,
            f32::MAX,
            f32::MIN,
        ];
        for &sum in &sums {
            for &value in &values {
                assert_eq!(
                    (sum + value * 0.0).to_bits(),
                    sum.to_bits(),
                    "{sum:e} + {value:e} * 0"
                );
            }
        }
    }
}

#[cfg(test)]
mod size_interval_tests {
    //! Object-size interval precompute: a `SizeInterpolatingEvaluator` built with
    //! `object_size_intervals = N` bakes `N + 1` position tables at isotropic
    //! sizes and interpolates between them at read time, so the precomputed modes
    //! honour object size (a single table freezes it).
    use super::*;
    use crate::spatial_vbap::{DistanceMetric, DistanceModel, VbapPanner};

    /// 4-speaker horizontal VBAP backend. `supports_event_size` is true and the
    /// default spread range is [0, 1], so a non-zero `event_size` widens the pan.
    fn make_model() -> Box<dyn GainModel> {
        let positions = [[-30.0, 0.0], [30.0, 0.0], [-110.0, 0.0], [110.0, 0.0]];
        let panner = VbapPanner::new(&positions, 5, 5, 0.0, Default::default())
            .expect("panner")
            .with_negative_z(true);
        Box::new(VbapBackend::new(panner, VbapSpreadParams::default()))
    }

    fn config(intervals: usize, event_size: [f32; 3]) -> EvaluationBuildConfig {
        EvaluationBuildConfig {
            request_template: RenderRequest {
                adm_position: [0.0, 0.0, 0.0],
                event_size,
                room_ratio: [1.0, 1.0, 1.0],
                room_ratio_rear: 1.0,
                room_ratio_lower: 1.0,
                room_ratio_center_blend: 0.0,
                use_distance_diffuse: false,
                diffuse_mirror_axes: crate::spatial_vbap::MirrorAxes::default(),
                distance_diffuse_threshold: 1.0,
                distance_diffuse_curve: 1.0,
                distance_model: DistanceModel::None,
            },
            position_interpolation: true,
            cartesian: CartesianEvaluationConfig {
                x_size: 9,
                y_size: 9,
                z_size: 5,
                z_neg_size: 0,
            },
            polar: PolarEvaluationConfig {
                azimuth_values: 16,
                elevation_values: 7,
                distance_values: 4,
                distance_max: 1.0,
                allow_negative_z: false,
            },
            distance_model_metric: DistanceMetric::default(),
            distance_diffuse_metric: DistanceMetric::default(),
            object_size_intervals: intervals,
            object_size_mode: SizeToSpreadMode::Max,
        }
    }

    fn request(pos: [f64; 3], size: [f32; 3]) -> RenderRequest {
        let mut req = config(0, [0.0; 3]).request_template;
        req.adm_position = pos;
        req.event_size = size;
        req
    }

    fn engine(
        mode: EffectiveEvaluationMode,
        intervals: usize,
        frozen_size: [f32; 3],
    ) -> PreparedRenderEngine {
        build_prepared_render_engine(make_model(), mode, &config(intervals, frozen_size))
            .expect("engine builds")
    }

    fn assert_close(a: &[f32], b: &[f32], eps: f32) {
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(b.iter()) {
            assert!((x - y).abs() < eps, "{x} vs {y}");
        }
    }

    /// A bridge that advertises `allow_negative_z` does not imply the cartesian
    /// grid has negative-z cells (`z_neg_size` defaults to 0). Below-horizon
    /// requests against such a table must clamp onto the `z = 0` plane — finite
    /// gains, identical to the same position at `z = 0` — never an
    /// out-of-bounds lookup or an extrapolation. The realtime path has no grid
    /// and reaches the panner's out-of-hull handling directly.
    #[test]
    fn cartesian_without_neg_cells_clamps_below_horizon_requests() {
        let table = engine(EffectiveEvaluationMode::PrecomputedCartesian, 0, [0.0; 3]);
        for (below, at_plane) in [
            ([0.3, 0.1, -0.4], [0.3, 0.1, 0.0]),
            ([-0.6, 0.2, -1.0], [-0.6, 0.2, 0.0]),
            ([0.0, 0.0, -1.0], [0.0, 0.0, 0.0]),
        ] {
            let below_gains = table.gains_at(&request(below, [0.0; 3]));
            let plane_gains = table.gains_at(&request(at_plane, [0.0; 3]));
            for g in below_gains.iter() {
                assert!(g.is_finite(), "non-finite gain for {below:?}");
            }
            assert_close(&below_gains, &plane_gains, 1e-6);
        }

        let realtime = engine(EffectiveEvaluationMode::Realtime, 0, [0.0; 3]);
        let gains = realtime.gains_at(&request([0.3, 0.1, -0.4], [0.0; 3]));
        let energy: f32 = gains.iter().map(|g| g * g).sum::<f32>().sqrt();
        for g in gains.iter() {
            assert!(g.is_finite(), "non-finite realtime gain below the horizon");
        }
        assert!(
            energy > 0.5,
            "below-horizon realtime request should render at level, got rms {energy}"
        );
    }

    /// At the sampled endpoints (size 0 and size 1) the interval engine reproduces
    /// the single tables frozen at those sizes, and object size visibly matters.
    fn endpoints_match_frozen_tables(mode: EffectiveEvaluationMode) {
        let pos = [0.3, 0.1, 0.2];
        let intervals = engine(mode, 1, [0.0; 3]);
        let small = engine(mode, 0, [0.0; 3]);
        let large = engine(mode, 0, [1.0; 3]);

        let at_small = intervals.gains_at(&request(pos, [0.0; 3]));
        let at_large = intervals.gains_at(&request(pos, [1.0; 3]));
        assert_close(&at_small, &small.gains_at(&request(pos, [0.0; 3])), 1e-6);
        assert_close(&at_large, &large.gains_at(&request(pos, [1.0; 3])), 1e-6);

        let max_diff = at_small
            .iter()
            .zip(at_large.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(max_diff > 1e-3, "object size had no effect: {max_diff}");
    }

    #[test]
    fn cartesian_endpoints_match_frozen_tables() {
        endpoints_match_frozen_tables(EffectiveEvaluationMode::PrecomputedCartesian);
    }

    #[test]
    fn polar_endpoints_match_frozen_tables() {
        endpoints_match_frozen_tables(EffectiveEvaluationMode::PrecomputedPolar);
    }

    /// At a size between two sampled sizes the result is their linear blend
    /// (N = 1 ⇒ sizes {0, 1}, query 0.5 ⇒ equal weights).
    #[test]
    fn cartesian_midpoint_is_blend_of_endpoints() {
        let pos = [0.3, 0.1, 0.2];
        let intervals = engine(EffectiveEvaluationMode::PrecomputedCartesian, 1, [0.0; 3]);
        let small = engine(EffectiveEvaluationMode::PrecomputedCartesian, 0, [0.0; 3]);
        let large = engine(EffectiveEvaluationMode::PrecomputedCartesian, 0, [1.0; 3]);

        let mid = intervals.gains_at(&request(pos, [0.5; 3]));
        let s = small.gains_at(&request(pos, [0.0; 3]));
        let l = large.gains_at(&request(pos, [1.0; 3]));
        for i in 0..mid.len() {
            let expected = 0.5 * s[i] + 0.5 * l[i];
            assert!(
                (mid[i] - expected).abs() < 1e-6,
                "i={i}: {} vs {expected}",
                mid[i]
            );
        }
    }

    /// With intervals = 0 (the default) the single table freezes object size: the
    /// request's `event_size` is ignored, matching the pre-feature behaviour.
    #[test]
    fn intervals_zero_freezes_object_size() {
        let pos = [0.3, 0.1, 0.2];
        let engine = engine(EffectiveEvaluationMode::PrecomputedCartesian, 0, [0.0; 3]);
        let g0 = engine.gains_at(&request(pos, [0.0; 3]));
        let g1 = engine.gains_at(&request(pos, [1.0; 3]));
        assert_close(&g0, &g1, 1e-9);
    }

    /// The table budget: the default grid fits with room to spare, a grid size
    /// typed by hand is refused before anything is allocated, and the object
    /// size steps multiply the tables they need.
    #[test]
    fn an_oversized_grid_is_refused_before_it_is_allocated() {
        let model: Arc<dyn GainModel> = Arc::from(make_model());
        // Every table counts: a grid that fits once is refused four times over.
        let cells = [128, 128, 128];
        let one = 128 * 128 * 128 * 12 * 4;
        assert!(one < MAX_EVALUATION_TABLE_BYTES && 4 * one > MAX_EVALUATION_TABLE_BYTES);
        check_table_budget("cartesian", &cells, 12, 1).expect("one band fits");
        assert!(
            check_table_budget("cartesian", &cells, 12, 4).is_err(),
            "four do not"
        );
        // The default grid on 24 speakers, eight size steps: well inside.
        check_table_budget("cartesian", &[62, 62, 30], 24, 9).expect("the default grid fits");

        let mut huge = config(0, [0.0; 3]);
        huge.cartesian.x_size = 1_000_000_000;
        let err = PrecomputedCartesianStrategy
            .prepare(Arc::clone(&model), &huge, &|_, _| None)
            .err()
            .expect("refused")
            .to_string();
        assert!(err.contains("budget") && err.contains("cartesian"), "{err}");

        let mut huge = config(0, [0.0; 3]);
        huge.polar.distance_values = usize::MAX;
        let err = PrecomputedPolarStrategy
            .prepare(Arc::clone(&model), &huge, &|_, _| None)
            .err()
            .expect("refused")
            .to_string();
        assert!(
            err.contains("address space"),
            "a size that overflows: {err}"
        );

        // A grid that fits as one table, not as a million size steps.
        let steps = config(1_000_000, [0.0; 3]);
        assert!(
            PrecomputedCartesianStrategy
                .prepare(Arc::clone(&model), &steps, &|_, _| None)
                .is_err()
        );
        // And the grids of this module's tests still build.
        PrecomputedCartesianStrategy
            .prepare(Arc::clone(&model), &config(4, [0.0; 3]), &|_, _| None)
            .expect("a small grid");
    }
}
