//! Supporting value-types and free functions for the spatial render path,
//! split out of `mod.rs` to keep the core renderer file focused. These are
//! `pub(super)` (or `pub` for the renderer's public API types) so the
//! `SpatialRenderer` impl in the parent module can use them.

use super::schedule::EventSchedule;
use crate::crossover::FreqBand;
use crate::live_params::{RenderTopology, RendererControl};
use crate::ramp_strategy::ChannelRampState;
use crate::render_backend::{
    BandGains, CartesianEvaluationConfig, EvaluationBuildConfig, GainScratch,
    PolarEvaluationConfig, PreparedRenderEngine, RenderRequest,
};
use crate::spatial_vbap::VbapTableMode;
use anyhow::Result;
use std::sync::Arc;

/// Output of a single rendered frame.
pub struct RenderedFrame {
    /// Interleaved speaker audio: `[sample0_spk0, sample0_spk1, ..., sample1_spk0, ...]`.
    pub samples: Vec<f32>,
    /// Channels interleaved in [`Self::samples`] — 2 for the binaural path,
    /// the speaker count otherwise.
    ///
    /// Reported by the render itself rather than re-read from the live output
    /// mode afterwards. The mode is flipped by the OSC thread, so a second read
    /// can disagree with the branch that actually produced these samples: a
    /// switch to speakers landing after a binaural render made the caller
    /// publish "12 channels" for 2-channel data, and the host then copied
    /// `n_frames * 12` floats out of a buffer holding a sixth of that — heap
    /// read past the end, played as PCM.
    pub n_channels: usize,
    /// VBAP gains at the final sample for each rendered channel: summed over
    /// the bands for an object, one-hot on its speaker for a direct (bed)
    /// channel. `(channel_idx, gains)` — `gains[speaker_idx]` is the gain
    /// applied to that speaker. Ordered by `channel_idx`. Only filled on a
    /// metered frame (`measure_breakdown`), empty otherwise.
    ///
    /// This list and the two below are lent by the renderer: hand the frame
    /// back with [`SpatialRenderer::recycle_frame`](super::SpatialRenderer::recycle_frame)
    /// and the next metered frame refills them instead of allocating.
    pub object_gains: Vec<(usize, Vec<f32>)>,
    /// Per-band VBAP gains for crossover objects.
    /// `(channel_idx, band gains)` — one full-size set per band
    /// (`num_speakers` gains, indexed by global speaker index).
    /// Empty for non-crossover objects or when no crossover is active.
    pub object_band_gains: Vec<(usize, BandGains)>,
    /// Per-band sum of squared band samples over this frame for crossover
    /// objects: `(channel_idx, [band0_sum_sq, ...])`, band order matching
    /// [`Self::object_band_gains`]. Measured post object-gain — the energy the
    /// object actually contributes to the render, unlike the full-band input
    /// meter which is pre-gain. Feeds the per-band object meters; empty when
    /// metering is off or no crossover is active.
    pub object_band_sq: Vec<(usize, Vec<f64>)>,
    /// Where the object test's source sits, once its orbit and the room clamp
    /// are applied — `None` when no test is running.
    ///
    /// Reported because the renderer owns the orbit phase, so it is the only
    /// party that knows this. Without it a client can draw the path but not the
    /// source on it, and an interface animating its own copy would drift away
    /// from what is actually being heard.
    pub object_test_position: Option<[f32; 3]>,
    /// Peak and RMS of the object test's own signal, dBFS. Reported for the
    /// same reason as the position: it is a source Studio invented, so the
    /// renderer is the only party that can meter it.
    pub object_test_level: Option<(f32, f32)>,
    /// Smoothed cost of the crossover filter-bank stage, in milliseconds per
    /// frame of this frame's duration (a subset of the total render time).
    /// Deliberately NOT the raw per-frame timing: the FIR bank works in
    /// 1024-sample bursts, so with small host frames (a 40-sample TrueHD
    /// access unit) the raw value aliases — ~25 frames cost microseconds and
    /// one carries the whole FFT burst, and a sampled display reads the cheap
    /// ones. This is the duty-cycle EMA (~1 s of audio) times the frame
    /// duration, so it means the same thing at every frame size and is
    /// directly comparable to the frame budget. Only advances while metering
    /// collects the breakdown; holds its last value otherwise.
    pub crossover_time_ms: f32,
}

pub(super) fn evaluation_build_config(
    request_template: RenderRequest,
    position_interpolation: bool,
    table_mode: VbapTableMode,
    azimuth_resolution: i32,
    elevation_resolution: i32,
    distance_step: f32,
    distance_max: f32,
    allow_negative_z: bool,
) -> EvaluationBuildConfig {
    let cartesian = match table_mode {
        VbapTableMode::Cartesian {
            x_size,
            y_size,
            z_size,
            z_neg_size,
        } => CartesianEvaluationConfig {
            x_size,
            y_size,
            z_size,
            z_neg_size,
        },
        VbapTableMode::Polar => CartesianEvaluationConfig {
            x_size: 2,
            y_size: 2,
            z_size: 2,
            z_neg_size: usize::from(allow_negative_z),
        },
    };
    let azimuth_values = (360 / azimuth_resolution.max(1)).max(2) as usize;
    let elevation_span = if allow_negative_z { 180 } else { 90 };
    let elevation_values = (elevation_span / elevation_resolution.max(1)).max(2) as usize;
    let distance_values =
        ((distance_max.max(0.01) / distance_step.max(0.01)).round() as usize).max(1) + 1;
    EvaluationBuildConfig {
        request_template,
        position_interpolation,
        cartesian,
        polar: PolarEvaluationConfig {
            azimuth_values,
            elevation_values,
            distance_values,
            distance_max,
            allow_negative_z,
        },
        // Initial build uses default metrics; a configured non-default metric is
        // applied to live params post-construction, which triggers a rebuild via
        // evaluation_build_config_from_live.
        distance_model_metric: crate::spatial_vbap::DistanceMetric::default(),
        distance_diffuse_metric: crate::spatial_vbap::DistanceMetric::default(),
        // Single table on the initial build; a configured interval count is
        // applied via live params (evaluation_build_config_from_live) on rebuild.
        object_size_intervals: 0,
        object_size_mode: crate::render_backend::SizeToSpreadMode::default(),
    }
}

/// Channels an event may address. Far above any stream format (the largest
/// carry 128); it bounds the per-channel state an event from a broken or
/// hostile bridge can make the render thread allocate — an index of a billion
/// would otherwise grow it to hundreds of gigabytes.
pub const MAX_EVENT_CHANNELS: usize = 1024;

/// Event/channel gain floor: at or below this the channel is −inf dB (silent).
///
/// Inherited from the decoder side's `i8` convention where −128 is the mute
/// sentinel; sums that land below it clamp to exactly this value, so a plain
/// `<=` comparison is the whole test.
pub const GAIN_DB_NEG_INF: f32 = -128.0;

/// Linear gain for an event/channel dB value, honouring the −inf floor.
#[inline]
pub fn gain_db_to_linear(gain_db: f32) -> f32 {
    if gain_db <= GAIN_DB_NEG_INF {
        0.0
    } else {
        crate::dsp::db::db_to_linear(gain_db)
    }
}

/// Format-agnostic spatial metadata for one audio channel (bed or object).
///
/// The renderer accepts this type instead of any format-specific event type
/// (e.g. `damf::Event`), so that any spatial audio source (ADM, …)
/// can feed the renderer without a format dependency.
///
/// All fields except `channel_idx` and `is_bed` are `Option` — `None` means
/// "keep the previously cached value for this channel".
#[derive(Debug, Clone)]
pub struct SpatialChannelEvent {
    /// PCM channel index in the interleaved input buffer.
    pub channel_idx: usize,
    /// `true` → direct speaker routing (bed); `false` → VBAP spatialization (object).
    pub is_bed: bool,
    /// Channel gain in dB (`None` = unchanged). Values at or below
    /// [`GAIN_DB_NEG_INF`] mean −inf (silent); stream metadata arrives in
    /// whole dB (the decoder side is `i8`), fractional values come from the
    /// virtual bed's 0.1 dB trim.
    pub gain_db: Option<f32>,
    /// Ramp duration in audio frames (`None` = unchanged).
    pub ramp_length: Option<u32>,
    /// Object spatial extent per axis (w, d, h), each in [0.0, 1.0]
    /// (`None` = unchanged). `[0.0, 0.0, 0.0]` denotes a point source.
    pub size: Option<[f32; 3]>,
    /// Target position in ADM Cartesian coordinates [x, y, z] (`None` = unchanged).
    /// x ∈ [-1, 1] left/right · y ∈ [-1, 1] back/front · z ∈ [-1, 1] floor/ceiling.
    pub position: Option<[f64; 3]>,
    /// The sample this event takes effect on: an offset from the first sample
    /// of the block it is rendered with (`None` = 0). An offset past the block
    /// carries the event to the block holding that sample; an object's ramp
    /// starts on that sample, its gain at the start of that block (see
    /// `schedule.rs`). An offset of a second or more is taken for a broken
    /// clock and applied at once.
    pub sample_pos: Option<u64>,
    /// The stream object this event places, for an object of the stream
    /// (`None` for a bed channel or an object the engine synthesizes). What
    /// a channel's motion history belongs to: a declaration may hand a
    /// channel to another object ("mute static objects").
    pub object_id: Option<u32>,
}

/// Per-channel state for movement detection and gain ramping
#[derive(Clone)]
pub(super) struct ChannelState {
    /// Has this channel ever received metadata?
    ///
    /// The state used to live in a `HashMap`, where *absence* carried this
    /// meaning — a missing entry read as −128 dB (silent) while a
    /// default-constructed one reads as 0 dB (unity). Moving to a
    /// preallocated `Vec` makes every channel present, so the distinction
    /// has to be explicit or every stream would start at unity instead of
    /// silent.
    pub(super) initialized: bool,

    /// Gain in dB. At or below [`GAIN_DB_NEG_INF`] the channel is silent.
    pub(super) gain_db: f32,

    /// Linear gain actually applied at the end of the last rendered block.
    /// Every gain step (metadata jump, mute toggle, plan transition, stream
    /// start) is slewed toward its target at a constant rate — full scale in
    /// [`GAIN_SLEW_SECS`](super::GAIN_SLEW_SECS) — so routing/plan changes
    /// never click. Starts silent: streams fade in over the slew time.
    pub(super) slewed_gain: f32,

    pub(super) ramp: ChannelRampState,

    /// Object events dated after the first sample of the block they came
    /// with, waiting for their own sample.
    pub(super) schedule: EventSchedule,

    /// The band gains this channel's last block ended on (its last sample's),
    /// kept in every ramp mode: `Frame` and `Interp` start the next block's
    /// interpolation from them, so neither a block boundary nor a switch from
    /// another mode steps the gains. Empty until the first block for this
    /// channel.
    pub(super) last_block_gains: BandGains,

    /// Where the channel's object events last placed it, and when it last
    /// moved: what "mute static objects" reads.
    pub(super) motion: Motion,
}

/// How far an object event must move a channel, on one axis of the
/// normalised cube, to count as motion: well below the finest step a stream
/// codes a position in (1/127, IAMF's 8-bit cartesian coding), well above a
/// restatement's float noise.
pub(super) const MOTION_EPSILON: f64 = 1e-3;

/// What the positions a channel's object events state say about its motion.
/// A reset (a stream start, a seek) clears it with the rest of the state.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Motion {
    /// The stream object whose motion this is: a channel a declaration hands
    /// to another object starts over, so the new occupant's first placement
    /// is no move and it inherits no hold. `None` for a channel no stream
    /// object names (a synthesized object).
    owner: Option<u32>,
    /// The position the last event stated, in stream order; `None` until an
    /// event places the channel (a bed channel routed to its speaker never
    /// is). A restatement within [`MOTION_EPSILON`] of it is no move, and
    /// neither is the first placement: being put somewhere is not moving.
    position: Option<[f64; 3]>,
    /// The sample, on the renderer's clock, the last move that has become due
    /// ends on: its event's own sample plus its ramp. `None` until the
    /// channel moves.
    moved_until: Option<u64>,
}

impl Motion {
    /// Take in the object an event names: another one than the channel's
    /// owner takes the channel over with no history. Whether it did: the
    /// moves the previous owner still has scheduled are then no longer the
    /// channel's ([`EventSchedule::forget_moves`]).
    ///
    /// [`EventSchedule::forget_moves`]: super::schedule::EventSchedule::forget_moves
    #[inline]
    pub(super) fn claim(&mut self, owner: Option<u32>) -> bool {
        let taken_over = owner.is_some() && owner != self.owner;
        if taken_over {
            *self = Self {
                owner,
                ..Self::default()
            };
        }
        taken_over
    }

    /// The channel is no object's any more (a declaration dropped it): it
    /// keeps no history, so an object placed on it later starts at rest.
    #[inline]
    pub(super) fn release(&mut self) {
        *self = Self::default();
    }

    /// Take in a position an event states, in stream order: whether it moves
    /// the channel. The move counts only once it is due ([`Self::moved`]).
    #[inline]
    pub(super) fn restate(&mut self, position: [f64; 3]) -> bool {
        let Some(last) = self.position.replace(position) else {
            return false;
        };
        let moves = (0..3).any(|axis| (position[axis] - last[axis]).abs() > MOTION_EPSILON);
        if !moves {
            // A restatement keeps the reference, so a drift below the
            // threshold on every step never adds up to a move unseen.
            self.position = Some(last);
        }
        moves
    }

    /// A move has become due: the channel moves until `until` (the sample its
    /// ramp ends on). Moves come due in schedule order, and the latest one is
    /// the object's motion: one that interrupts a longer ramp ends it.
    #[inline]
    pub(super) fn moved(&mut self, until: u64) {
        self.moved_until = Some(until);
    }

    /// Moving on sample `now`: along a move's ramp, or less than `hold`
    /// samples after the end of its last move — a movement coded in steps
    /// rests between two of them.
    #[inline]
    pub(super) fn is_moving(self, now: u64, hold: u64) -> bool {
        self.moved_until
            .is_some_and(|until| now < until.saturating_add(hold))
    }
}

impl ChannelState {
    /// Advance the gain slew by one block toward `target`; returns the
    /// block's `(start, per_sample_step)` so mix loops can interpolate
    /// `start + step * sample_idx`.
    pub(super) fn slew_gain(
        &mut self,
        target: f32,
        sample_length: usize,
        ramp_samples: f32,
    ) -> (f32, f32) {
        let start = self.slewed_gain;
        let max_step = if ramp_samples > 0.0 {
            sample_length as f32 / ramp_samples
        } else {
            f32::INFINITY
        };
        let delta = (target - start).clamp(-max_step, max_step);
        self.slewed_gain = start + delta;
        let step = if sample_length > 0 {
            delta / sample_length as f32
        } else {
            0.0
        };
        (start, step)
    }
}

impl Default for ChannelState {
    fn default() -> Self {
        Self {
            initialized: false,
            gain_db: GAIN_DB_NEG_INF, // -inf dB (muted)
            slewed_gain: 0.0,
            ramp: ChannelRampState::default(),
            schedule: EventSchedule::default(),
            last_block_gains: BandGains::new(),
            motion: Motion::default(),
        }
    }
}

/// What the speaker stage holds to read gains from one [`BandRenderer`]: the
/// scratch of its engine, and room for the band's own gains before they are
/// scattered to the layout's speakers. Made with the band, off the render
/// thread ([`BandRenderer::new_scratch`]).
pub(super) struct BandScratch {
    engine: GainScratch,
    /// One gain per speaker of the band; empty when the band covers the
    /// layout in order, whose gains are written in place.
    local: Vec<f32>,
}

/// VBAP engine for one frequency band.
///
/// Built with the same parameters as the main renderer (`table_mode`, `allow_negative_z`,
/// `position_interpolation`).  `compute_gains` always writes full-size gains
/// (`num_speakers` entries) with zeros for speakers outside this band, enabling
/// uniform SIMD-friendly accumulation in the render loop.
/// Cloning is cheap: the engine is shared, so a clone is a handle the band
/// worker keeps to reuse the gain model.
#[derive(Clone)]
pub(super) struct BandRenderer {
    /// Global speaker indices for the speakers in this band.
    pub(super) speaker_indices: Vec<usize>,
    /// Full speaker count — the number of gains written.
    pub(super) num_speakers: usize,
    /// Band-restricted render topology (its `backend` is the prepared engine).
    /// Stored (rather than just the engine) so a geometry-unchanged refresh can
    /// reuse its gain model via `build_topology_reusing`. Always `Some` for a band
    /// with ≥1 speaker — 1–2 speakers use the degenerate-VBAP `DegenerateVbapBackend`,
    /// ≥3 the full panner, falling back to `DegenerateVbapBackend` when that set
    /// still can't be triangulated. `None` only for an empty (coverage-gap) band,
    /// which renders silence.
    topology: Option<Arc<RenderTopology>>,
    /// `true` when this band covers every speaker in identity order
    /// (`speaker_indices == 0..num_speakers`) — the no-crossover case. Then the
    /// band-local gains are already full-size and the scatter is skipped.
    is_identity: bool,
}

impl BandRenderer {
    /// The engine for `band` of `topology`'s layout, built from that
    /// topology: its gain model is recorded as built for its geometry
    /// generation, not for whatever generation the control has reached by
    /// the time this runs; the band's speakers are placed in its room, the
    /// one its objects pan in; and the band is built with its distance
    /// settings, which every request on these bands carries, not with the
    /// live params as they stand when the worker gets to it.
    pub(super) fn from_band(
        band: &FreqBand,
        topology: &RenderTopology,
        num_speakers: usize,
        control: &Arc<RendererControl>,
        prev: Option<&BandRenderer>,
    ) -> Result<Self> {
        let layout = &topology.speaker_layout;
        let speaker_indices = band.speaker_indices.clone();
        // Log which speakers fall into this crossover band and its frequency range.
        // A speaker is in band [lo, hi) when its usable range overlaps it, so the
        // sub band [0, lo) holds every *full-range* spatializable speaker (those
        // without a `freq_low` cutoff); band-limited speakers join higher bands.
        // (LFE / non-spatializable speakers are excluded from every band.)
        let band_high = if band.high_hz.is_finite() {
            format!("{:.0}", band.high_hz)
        } else {
            "inf".to_string()
        };
        let band_speaker_names: Vec<&str> = speaker_indices
            .iter()
            .map(|&idx| layout.speakers[idx].name.as_str())
            .collect();
        if speaker_indices.is_empty() {
            log::warn!(
                "Crossover band [{:.0}, {}) Hz has no speakers — a coverage gap, content in \
                 this range is dropped",
                band.low_hz,
                band_high,
            );
        } else {
            log::info!(
                "Crossover band [{:.0}, {}) Hz: {} speakers {:?}",
                band.low_hz,
                band_high,
                speaker_indices.len(),
                band_speaker_names,
            );
        }
        let topology = if !speaker_indices.is_empty() {
            let band_layout = crate::speaker_layout::SpeakerLayout {
                radius_m: layout.radius_m,
                speakers: speaker_indices
                    .iter()
                    .map(|&idx| layout.speakers[idx].clone())
                    .collect(),
            };
            let mut plan = control
                .prepare_topology_rebuild_for_layout(band_layout, topology.room)
                .ok_or_else(|| anyhow::anyhow!("failed to prepare band topology rebuild"))?;
            // The plan carries the control's generation as of now, which an
            // edit made since `layout` was published has already moved on:
            // a model of this layout recorded under it would be reused, at
            // the same generation, for the layout of that edit. Bands are
            // built on the stage's worker, so "since" can be a whole build.
            plan.geometry_generation = topology.geometry_generation;
            topology.distance.pin(&mut plan.evaluation_build_config);
            // Reuse the previous band's geometry when it covers the same speakers
            // and the geometry generation is unchanged: `build_topology_reusing`
            // then re-wraps the model (no re-triangulation).
            let prev_topology = prev
                .filter(|p| p.speaker_indices == speaker_indices)
                .and_then(|p| p.topology.as_deref());
            Some(Arc::new(plan.build_band_topology_reusing(prev_topology)?))
        } else {
            None
        };

        let is_identity = speaker_indices.len() == num_speakers
            && speaker_indices.iter().enumerate().all(|(i, &idx)| i == idx);

        Ok(Self {
            speaker_indices,
            num_speakers,
            topology,
            is_identity,
        })
    }

    /// The prepared engine for this band, when it has one (any speaker).
    pub(super) fn engine(&self) -> Option<&Arc<PreparedRenderEngine>> {
        self.topology.as_ref().map(|t| &t.backend)
    }

    /// The working memory the stage needs to read this band's gains, sized
    /// for it. Allocates: called where the band is built, never in a block.
    pub(super) fn new_scratch(&self) -> BandScratch {
        BandScratch {
            engine: match self.engine() {
                Some(engine) => engine.new_scratch(),
                None => GainScratch::none(),
            },
            local: if self.is_identity {
                Vec::new()
            } else {
                vec![0.0; self.speaker_indices.len()]
            },
        }
    }

    /// Compute VBAP gains for this band at `position`.
    ///
    /// Writes full-size gains into `out` (length = `num_speakers`): band
    /// speakers get their VBAP gain, all other speakers get 0. `scratch` is
    /// one this band made.
    pub(super) fn compute_gains(
        &self,
        render_params: crate::ramp_strategy::RampRenderParams,
        position: [f64; 3],
        event_size: [f32; 3],
        scratch: &mut BandScratch,
        out: &mut [f32],
    ) {
        // Only an empty (coverage-gap) band has no engine; it renders silence.
        // Bands with 1–2 (or degenerate ≥3) speakers carry a
        // `DegenerateVbapBackend` engine.
        let Some(engine) = self.engine() else {
            return out.fill(0.0);
        };
        let req = render_params.render_request_for_event(position, event_size);
        // No crossover: band gains are already full-size and in speaker order, so
        // the engine writes them in place instead of through a scatter.
        if self.is_identity {
            return engine.compute_gains(&req, &mut scratch.engine, out);
        }
        // Scatter band-local gains into the full-size vector.
        engine.compute_gains(&req, &mut scratch.engine, &mut scratch.local);
        out.fill(0.0);
        for (&speaker, &gain) in self.speaker_indices.iter().zip(&scratch.local) {
            if let Some(out) = out.get_mut(speaker) {
                *out = gain;
            }
        }
    }
}
