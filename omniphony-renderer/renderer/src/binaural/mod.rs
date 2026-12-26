//! Independent binaural (headphone) output stage.
//!
//! This is a **parallel render path**, not a [`GainModel`] backend: a backend
//! only emits per-speaker gains and cannot carry the per-ear delay (ITD) or the
//! stateful HRTF convolution a binaural renderer needs. When
//! [`OutputMode::Binaural`](crate::live_params::OutputMode::Binaural) is selected, `SpatialRenderer::render_frame` skips
//! the whole VBAP / crossover / speaker chain and calls [`BinauralRenderer`]
//! instead, producing a 2-channel (L/R) interleaved frame.
//!
//! Pipeline per input channel, per frame:
//! `pos_adm → rotate(head_pose) → (az, el, dist)`
//!   → per-ear ITD delay → per-ear HRIR convolution
//!   → (+ shoebox early reflections, see [`reflections`])
//!   → sum into `[L, R]`.
//!
//! The position is the one the source is heard at: the direction straight
//! off it, the distance as [`CueDistance`] measures it. The caller decides
//! what that position is: the source's own, read in the room cube with the
//! distance against the cube's surface, or the one the sphere reading
//! returns for it ([`omniphony_geometry::f32::sphere_reading`], the
//! `sphere_coordinates` option), which sits in the direction a layout's
//! speaker standing there is heard at, with the distance to the room's
//! surface as its radius.
//!
//! Space scaling is a single **isotropic** `unit_scale_m` (metres per ADM unit);
//! the anisotropic `room_ratio` is deliberately *not* reused here because it
//! would distort directions and corrupt HRTF localisation.
//!
//! [`GainModel`]: crate::render_backend::GainModel
//! [`OutputMode`]: crate::live_params::OutputMode

pub mod brir;
pub mod brir_stage;
pub mod convolver;
pub mod diffuse_field;
pub mod head_pose;
pub mod hrir;
pub mod itd;
pub mod itd_delay;
pub mod lfe;
pub mod measured;
pub mod prtf;
pub mod reflections;
pub mod reverb;
pub mod tracking;

#[cfg(test)]
mod validation;

pub use brir_stage::{BrirStage, BrirStatus, BrirSummary};
pub use head_pose::HeadPose;
pub use tracking::{
    CalibrationStep, DEFAULT_SONY_PORT, HeadTrackerReport, HeadTrackerStatus, HeadTracking,
    HeadTrackingFormat, HeadTrackingSource, HelperSpec, HelperState,
};

use std::sync::Arc;

use crate::delay_line::IntegerDelay;
use itd_delay::ItdDelay;

/// Gain of a dry direct feed into each ear: constant power, the binaural
/// stage's standing policy for a non-spatialized channel that is not the
/// LFE (issue #156). Shared by the direct and the BRIR paths.
const DIRECT_EAR_GAIN: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// How an input channel, or a virtual speaker's bus, reaches the ears.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChannelFeed {
    /// Placed: HRIR, interaural delay and the distance cues.
    #[default]
    Spatialized,
    /// Both ears alike, dry and full band, at constant power
    /// ([`DIRECT_EAR_GAIN`]): a bed channel kept on a `spatialize: false`
    /// speaker that is not the LFE's — a "fixed bed" speaker (issue #156).
    Dry,
    /// The LFE: both ears alike, dry, low-passed to its band and at its
    /// level over the mains' bass (issue #891, see [`lfe`]).
    Lfe,
}

impl ChannelFeed {
    /// Fed to both ears alike rather than placed.
    #[inline]
    pub fn is_direct(self) -> bool {
        self != Self::Spatialized
    }

    /// The feed of what plays on a speaker: placed when the speaker is
    /// spatialized, otherwise the LFE's when `lfe` (the speaker the LFE
    /// labels map to, or the LFE label itself), dry when not.
    #[inline]
    pub fn for_speaker(spatialize: bool, lfe: bool) -> Self {
        match (spatialize, lfe) {
            (true, _) => Self::Spatialized,
            (false, true) => Self::Lfe,
            (false, false) => Self::Dry,
        }
    }
}

use crate::live_params::{BinauralReflections, BinauralReverb};
use crate::managed_files::StoreRoot;
use crate::stage_worker::{StageBuilder, StageWorker};
use convolver::EarConvolver;
use hrir::{DirectionKey, HRIR_LEN, HrirPair, HrirSet, ParametricPinnaHrir};
use measured::MeasuredHrirData;
use prtf::SpagnolPrtfHrir;
use reflections::ReflectionBank;
use reverb::Fdn;

/// Per-listener `D_n` preset for the parametric pinna model (Brown & Duda 1998,
/// Table I). `D_n` is the only parameter the paper individualizes per subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PinnaPreset {
    /// Subjects PB & NH: D = [1, 0.5, 0.5, 0.5, 0.5].
    #[default]
    PbNh,
    /// Subject RD: D = [0.85, 0.35, 0.35, 0.35, 0.35].
    Rd,
}

impl PinnaPreset {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PbNh => "pbnh",
            Self::Rd => "rd",
        }
    }
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "rd" => Self::Rd,
            _ => Self::PbNh,
        }
    }
    /// The published `D_n` column for this preset.
    fn d_base(&self) -> [f32; 5] {
        match self {
            Self::PbNh => ParametricPinnaHrir::D_PB_NH,
            Self::Rd => ParametricPinnaHrir::D_RD,
        }
    }
}

/// Which HRIR data set the binaural stage convolves with.
///
/// The files are shared strings: the audio thread copies the source with
/// every build it asks for, without touching the heap.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HrirSource {
    /// Built-in analytic head-shadow model (no measured data, lightest).
    Synthetic,
    /// Embedded SAF KEMAR measured set (ISC). Default — real measured HRTF.
    #[default]
    SafKemar,
    /// A SOFA file loaded from disk (requires the `sofa` build feature).
    Sofa(Arc<str>),
    /// A binaural room impulse response set from a SOFA file
    /// (`MultiSpeakerBRIR`, or a per-direction set carrying room-length
    /// responses). Rendered by the cascaded virtual-speaker path
    /// ([`brir_stage`]); the direct path has no use for a room response, so
    /// its grid is the embedded KEMAR set while this source is selected.
    Brir(Arc<str>),
    /// Parametric structural model: analytic head shadow + the Brown-Duda pinna
    /// echo train (exact Table I coefficients). `preset` picks a published `D_n`
    /// column (the only per-listener parameter), `d_scale_pct` fine-tunes it,
    /// `depth_pct` is the echo strength (0 ≈ synthetic, 100 = full). No measured
    /// data — the "tune a few knobs" alternative to `saf`/`sofa`.
    Pinna {
        preset: PinnaPreset,
        d_scale_pct: u16,
        depth_pct: u16,
    },
    /// Structural PRTF model (Spagnol/Geronazzo/Avanzini): head shadow + two
    /// concha resonances + three elevation-dependent notches, population-average
    /// preset. `depth_pct` is the pinna-coloration amount (0 ≈ synthetic), and
    /// `freq_scale_pct` shifts all notch/resonance frequencies (individualization).
    Prtf { freq_scale_pct: u16, depth_pct: u16 },
}

impl HrirSource {
    /// Whether the grid built from this source depends on the head radius:
    /// the analytic head-shadow stage of the parametric models does, a
    /// measured set does not (its head is the one it was measured on).
    pub fn uses_head_radius(&self) -> bool {
        matches!(
            self,
            Self::Synthetic | Self::Pinna { .. } | Self::Prtf { .. }
        )
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Synthetic => "synthetic",
            Self::SafKemar => "saf",
            Self::Sofa(_) => "sofa",
            Self::Brir(_) => "brir",
            Self::Pinna { .. } => "pinna",
            Self::Prtf { .. } => "prtf",
        }
    }

    /// Parse a source selector. `"sofa:<path>"` carries the file path; a bare
    /// `"sofa"` yields `Sofa("")` (path to be set separately).
    pub fn from_str(s: &str) -> Option<Self> {
        let s = s.trim();
        if let Some(path) = s.strip_prefix("sofa:") {
            return Some(Self::Sofa(path.into()));
        }
        if let Some(path) = s.strip_prefix("brir:") {
            return Some(Self::Brir(path.into()));
        }
        let lower = s.to_ascii_lowercase();
        // "pinna" | "pinna:<preset>:<dscale>:<depth>" (preset = pbnh|rd,
        // dscale/depth percent integers).
        if let Some(rest) = lower.strip_prefix("pinna:") {
            let mut it = rest.split(':');
            let preset = PinnaPreset::from_str(it.next().unwrap_or("pbnh"));
            let d_scale = it
                .next()
                .and_then(|v| v.trim().parse::<u16>().ok())
                .unwrap_or(100);
            let depth = it
                .next()
                .and_then(|v| v.trim().parse::<u16>().ok())
                .unwrap_or(100);
            return Some(Self::Pinna {
                preset,
                d_scale_pct: d_scale.clamp(50, 150),
                depth_pct: depth.clamp(0, 100),
            });
        }
        // "prtf" | "prtf:<freq_scale>:<depth>" (percent integers).
        if let Some(rest) = lower.strip_prefix("prtf:") {
            let mut it = rest.split(':');
            let freq = it
                .next()
                .and_then(|v| v.trim().parse::<u16>().ok())
                .unwrap_or(100);
            let depth = it
                .next()
                .and_then(|v| v.trim().parse::<u16>().ok())
                .unwrap_or(100);
            return Some(Self::Prtf {
                freq_scale_pct: freq.clamp(50, 150),
                depth_pct: depth.clamp(0, 100),
            });
        }
        match lower.as_str() {
            "synthetic" | "synth" => Some(Self::Synthetic),
            "saf" | "kemar" | "saf_kemar" => Some(Self::SafKemar),
            "sofa" => Some(Self::Sofa("".into())),
            "brir" => Some(Self::Brir("".into())),
            "pinna" | "parametric" => Some(Self::Pinna {
                preset: PinnaPreset::PbNh,
                d_scale_pct: 100,
                depth_pct: 100,
            }),
            "prtf" | "spagnol" => Some(Self::Prtf {
                freq_scale_pct: 100,
                depth_pct: 100,
            }),
            _ => None,
        }
    }
}

/// Closest distance (m) the reflection and reverb laws see, for the source
/// and for its images alike: bounds the near-field ratios below.
const MIN_DISTANCE_M: f32 = 0.25;
/// Maximum reflection gain relative to the direct sound (`d_src / d_img`,
/// which nears 1 for a source against a wall), so an image can't blow up.
const MAX_DISTANCE_GAIN: f32 = 4.0;
/// Source distance (m) at which the reverb send is unity. The direct sound
/// keeps its authored level whatever the distance, so the send has to grow
/// with it to move the direct/reverberant ratio the way a room does: send
/// ∝ distance, unity at this reference.
const REVERB_REF_DISTANCE_M: f32 = 1.5;
/// Cap on the distance-driven reverb send (reached at 6 m), so a far object
/// cannot flood the tail.
const MAX_REVERB_SEND: f32 = 4.0;
/// Delay-line capacity for the ITD (s) — comfortably above the ~0.7 ms max.
const ITD_MAX_S: f32 = 0.003;

/// How the distance cues (air absorption, reverb send, early reflections)
/// measure the distance (in ADM units) of a source at a heard position.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CueDistance {
    /// The Chebyshev norm: the distance relative to the room cube's surface
    /// in the source's direction. Every point of the surface is at 1, so the
    /// speakers of a layout, which sit on that surface, read as equidistant,
    /// as they are in a real room (#753).
    #[default]
    Cube,
    /// The Euclidean radius, for positions the sphere reading returns
    /// ([`omniphony_geometry::f64::sphere_reading`]): it hears the room's
    /// surface on the unit sphere, so the radius already is the distance to
    /// that surface. Measuring it with the cube norm would pull a source at
    /// a 45° bearing to 0.71 of its distance (#892).
    Sphere,
}

impl CueDistance {
    /// The cue distance of `pos`. One norm per source per block, outside the
    /// sample loop.
    #[inline]
    pub fn of(self, pos: [f64; 3]) -> f32 {
        match self {
            Self::Cube => pos[0].abs().max(pos[1].abs()).max(pos[2].abs()) as f32,
            Self::Sphere => (pos[0] * pos[0] + pos[1] * pos[1] + pos[2] * pos[2]).sqrt() as f32,
        }
    }
}

/// Cutoff (Hz) of the air-absorption low-pass for a path of `dist_m`, or
/// `None` within the 3 m bypass: ~14 kHz at 10 m, ~5 kHz at 30 m, floored at
/// 2 kHz. One law for the direct path and for each reflection's own image
/// path, which is longer and so duller.
fn air_cutoff_hz(dist_m: f32) -> Option<f32> {
    (dist_m > 3.0).then(|| (20_000.0 * (-0.05 * (dist_m - 3.0)).exp()).max(2_000.0))
}
/// Input channels whose DSP state is built at construction, so that the
/// first block of any stream up to this width — and every enable of the
/// reflections or the reverb — allocates nothing on the audio thread. Wider
/// streams fall back to allocating the extra slots on first use.
const PREALLOC_CHANNELS: usize = 64;
/// Reverb send bus capacity reserved at construction (samples per block).
const REVERB_BUS_CAPACITY: usize = 8192;
/// Samples a channel hands its ear convolvers at a time. Sizes the stack
/// scratch of the sample loop (three runs of this length); a block longer
/// than this goes through in several runs, with the same result.
const EAR_RUN: usize = 128;

/// Exact inputs to the two direction-dependent targets. Match the bits
/// seen by atan2 (including signed zeros) before doing any trigonometry.
#[derive(PartialEq, Eq)]
struct DirectionInputs {
    head_relative: [u32; 3],
    radius: u32,
    lattice: crate::live_params::HrirUpdateLattice,
    generation: u32,
}

/// Per-input-channel binaural DSP state, lazily created on first use.
struct ChannelDsp {
    delay_l: ItdDelay,
    delay_r: ItdDelay,
    /// The dry direct feed's own delay of [`itd_delay::LOOKAHEAD`] samples,
    /// so it stays aligned with the spatialized channels, which the ITD
    /// lines delay that much. The LFE's feed has none: its low-pass is what
    /// the others wait for (see [`lfe`]).
    direct_ring: [f32; itd_delay::LOOKAHEAD],
    direct_pos: usize,
    /// Samples still in `direct_ring` that the output has not had yet: the
    /// whole ring after a dry direct block. When the channel leaves that
    /// feed they are played out on schedule ([`Self::play_out_direct`]),
    /// so the ring holds nothing to replay if it comes back.
    direct_pending: usize,
    /// The LFE feed's low-pass (see [`lfe`]).
    lfe_lp: lfe::LfeFilter,
    /// The spatialized path has run on this state since it last entered
    /// direct routing: its ITD, convolver and reflection histories may hold
    /// a tail, which the direct path does not advance.
    spatial_live: bool,
    conv_l: EarConvolver,
    conv_r: EarConvolver,
    /// Early-reflection bank. Allocated with the state (the ring is the big
    /// allocation here, and it used to come and go with the reflections
    /// toggle — on the audio thread). While reflections are off the ring is
    /// still written, so enabling them reads real recent audio.
    refl: ReflectionBank,
    /// Whether the bank has been read from since the state last drained:
    /// decides how much silence a drain has to run (its ring, or just the
    /// ITD line).
    refl_live: bool,
    /// Air-absorption one-pole low-pass state (direct path).
    air_state: f32,
    /// Air-absorption smoothing coefficient for the current block
    /// (0 = bypass, →1 = heavy low-pass). Updated per block from distance.
    air_coeff: f32,
    /// Lattice direction the loaded kernels were built from, tagged with the
    /// HRIR grid generation they came out of — a live source switch replaces
    /// the grid under us, and a key alone would then match across two
    /// different datasets and freeze the stale kernels in place.
    last_dir: Option<(u32, DirectionKey)>,
    last_inputs: Option<DirectionInputs>,
    /// Samples of silence still to run through this state once the channel
    /// has gone silent. Every block that carries signal rearms it; a silent
    /// block runs the DSP on zeros and counts it down; at zero the channel
    /// is skipped outright. Without it a muted channel froze its histories
    /// — the ITD lines, the convolver window, and the reflection ring with
    /// up to a quarter second of audio in it — and replayed them the moment
    /// its gain came back.
    flush: u32,
}

impl ChannelDsp {
    fn new(sample_rate: u32) -> Self {
        let max_delay = (ITD_MAX_S * sample_rate as f32).ceil() as usize;
        Self {
            delay_l: ItdDelay::new(max_delay),
            delay_r: ItdDelay::new(max_delay),
            direct_ring: [0.0; itd_delay::LOOKAHEAD],
            direct_pos: 0,
            direct_pending: 0,
            lfe_lp: lfe::LfeFilter::new(sample_rate),
            spatial_live: false,
            conv_l: EarConvolver::new(),
            conv_r: EarConvolver::new(),
            refl: ReflectionBank::new(sample_rate),
            refl_live: false,
            air_state: 0.0,
            air_coeff: 0.0,
            last_dir: None,
            last_inputs: None,
            flush: 0,
        }
    }

    /// Zero every history this state holds in place (ITD lines, convolver
    /// windows, reflection ring, air filter), keeping its kernels: nothing
    /// is left to drain.
    fn clear_history(&mut self) {
        self.direct_ring = [0.0; itd_delay::LOOKAHEAD];
        self.direct_pos = 0;
        self.direct_pending = 0;
        self.lfe_lp.reset();
        self.clear_spatial_history();
    }

    /// The channel has left the dry direct feed: play into `out`
    /// (interleaved stereo, `span` frames) what its lookahead ring still
    /// holds, at the times it was due, oldest first, and leave the ring
    /// silent.
    fn play_out_direct(&mut self, span: usize, out: &mut [f32]) {
        let n = self.direct_pending.min(span);
        for s in 0..n {
            let v = std::mem::take(&mut self.direct_ring[self.direct_pos]);
            self.direct_pos += 1;
            if self.direct_pos == itd_delay::LOOKAHEAD {
                self.direct_pos = 0;
            }
            out[s * 2] += v;
            out[s * 2 + 1] += v;
        }
        self.direct_pending -= n;
    }

    /// Zero the spatialized path's histories (ITD lines, convolver windows,
    /// reflection ring, air filter) in place, keeping its kernels.
    fn clear_spatial_history(&mut self) {
        self.spatial_live = false;
        self.delay_l.clear();
        self.delay_r.clear();
        self.conv_l.clear_history();
        self.conv_r.clear_history();
        self.refl.clear_history();
        self.refl_live = false;
        self.air_state = 0.0;
        self.flush = 0;
    }

    /// Silence needed to drain every history this state holds: the longest
    /// ring in it (the reflection bank's, when present, otherwise the ITD
    /// line's) plus the convolver window.
    fn flush_len(&self, sample_rate: u32) -> u32 {
        let ring_s = if self.refl_live {
            reflections::RING_CAPACITY_S
        } else {
            ITD_MAX_S
        };
        (ring_s * sample_rate as f32).ceil() as u32 + HRIR_LEN as u32 + 2
    }
}

/// One input channel's gain over a block: `start + step · sample_index`.
///
/// The gain is slewed upstream (20 ms toward the authored value); handing
/// the ramp down as a start and a per-sample step lets the block apply it
/// per sample, as the speaker path does. Applying the block-end value as a
/// constant instead stepped a 40 dB change in 24 stairs of 1.7 dB on
/// 40-sample blocks — zipper noise on every fast object fade.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChannelGain {
    /// Linear gain at the first sample of the block.
    pub start: f32,
    /// Change per sample across the block.
    pub step: f32,
}

impl ChannelGain {
    /// A gain that holds `gain` for the whole block.
    pub const fn flat(gain: f32) -> Self {
        Self {
            start: gain,
            step: 0.0,
        }
    }

    /// Whether the block is silent throughout: nothing in, and no ramp
    /// bringing anything in.
    #[inline]
    fn is_silent(&self) -> bool {
        self.start == 0.0 && self.step == 0.0
    }
}

/// A source rendered alongside the input channels, from its own mono block.
///
/// Exists for the object test, which has no input channel to ride on: it is a
/// source the renderer invents, so it needs a way in that does not disturb the
/// channel numbering everything else depends on. Giving it a slot past the end
/// of the channels means it picks up the full spatialization path — HRIR, ITD,
/// air absorption, early reflections, reverb send — rather than a simplified
/// stand-in, which is the whole reason a *binaural* object test is worth having
/// where a binaural speaker test is not.
pub struct ExtraSource<'a> {
    /// Mono samples. Normally `sample_length` of them, but **may be shorter**:
    /// the object test's safety cap ends a run mid-block, and the block it
    /// returns then stops where the cap did. Only the samples present are
    /// rendered; the rest of the frame gets nothing from this source.
    pub pcm: &'a [f32],
    /// World (ADM) position, same convention as `chan_pos`.
    pub position: [f64; 3],
    /// Linear gain applied on top of the block.
    pub gain: f32,
}

/// Per-frame live parameters for [`BinauralRenderer::render_frame`], grouped
/// so the call site stays readable as the stage grows.
pub struct BinauralFrameParams {
    pub head_pose: HeadPose,
    pub unit_scale_m: f32,
    pub head_radius_m: f32,
    pub reflections: BinauralReflections,
    pub reverb: BinauralReverb,
    pub air_absorption: bool,
    /// How finely a direction must change before its HRIR is rebuilt.
    pub hrir_update_lattice: crate::live_params::HrirUpdateLattice,
    /// How the distance cues measure a position's distance: against the
    /// cube, or as the radius of a position read on the sphere.
    pub cue_distance: CueDistance,
}

/// What the last HRIR grid build produced, for the control surface.
///
/// `requested` is the source that was asked for, `effective` the one the
/// grid actually holds — they differ when a SOFA file could not be loaded
/// and the build fell back to the embedded KEMAR set, in which case `error`
/// says why. Published by the rebuild worker as each build completes (a few
/// milliseconds before the audio thread swaps the grid in), so a client
/// comparing two HRTFs can see that it is not listening to the one it
/// selected, instead of a log line nobody reads.
#[derive(Debug, Clone, PartialEq)]
pub struct HrirStatus {
    pub requested: HrirSource,
    pub effective: HrirSource,
    pub error: Option<String>,
}

impl Default for HrirStatus {
    fn default() -> Self {
        Self {
            requested: HrirSource::default(),
            effective: HrirSource::default(),
            error: None,
        }
    }
}

/// Head radius quantised to the millimetre: the key a grid build is
/// identified by alongside its source, so a live radius tweak rebuilds the
/// parametric grids once per millimetre step, not once per sub-micron wiggle.
fn head_radius_key(head_radius_m: f32) -> u16 {
    (head_radius_m.clamp(0.0, 1.0) * 1000.0).round() as u16
}

/// A grid build request: what to build and, for the parametric sources, with
/// which head.
struct HrirRequest {
    source: HrirSource,
    head_radius_m: f32,
    diffuse_field_eq: bool,
    file_generation: u64,
}

/// Receives each build's [`HrirStatus`]; the renderer's owner wires it to the
/// state broadcast. Called on the rebuild worker (or, for the initial grid,
/// on the constructing thread), never on the audio thread.
pub type HrirStatusSink = crate::stage_worker::StatusSink<HrirStatus>;

/// An HRIR grid together with the source it was built from.
///
/// The two travel as one allocation so that swapping a grid in also swaps the
/// answer to "which source is actually live" — see
/// [`BinauralRenderer::rebuild_pending`]. Keeping them in separate fields would
/// let the pair disagree, which is exactly what this type exists to prevent.
struct Grid {
    /// The source that was asked for — what `rebuild_pending` compares.
    requested: HrirSource,
    /// Head radius the grid was built with, in millimetres. Only the
    /// parametric sources depend on it; see [`HrirSource::uses_head_radius`].
    head_radius_mm: u16,
    /// Whether the grid was diffuse-field equalised (see
    /// [`diffuse_field`]).
    diffuse_field_eq: bool,
    /// The file generation it was asked with (`ensure_source`): what
    /// `rebuild_pending` compares for a SOFA source.
    file_generation: u64,
    /// The source the set really came from (KEMAR after a failed SOFA load).
    effective: HrirSource,
    /// Why `effective` differs from `requested`, when it does.
    error: Option<String>,
    set: HrirSet,
}

impl Grid {
    fn status(&self) -> HrirStatus {
        HrirStatus {
            requested: self.requested.clone(),
            effective: self.effective.clone(),
            error: self.error.clone(),
        }
    }
}

/// What the audio thread hands back to be freed on the reclaimer's thread.
/// The fields are never read: they are carried only to be dropped.
///
/// One [`BinauralRenderer::ensure_source`] retires three at most, within
/// [`crate::stage_worker::RETIRE_RESERVE`]: a grid it finds in the slot, or
/// the one that replaces; the source a change replaces, whose file name may
/// have no other holder left; and the same again for a grid that is there
/// once the change is asked for, as a synchronous build's is.
#[allow(dead_code)]
enum Retired {
    Grid(Box<Grid>),
    Source(HrirSource),
}

/// Builds the grids ([`BinauralRenderer::ensure_source`]).
struct GridBuilder {
    sample_rate: u32,
}

impl GridBuilder {
    /// The grid `request` asks for, its status reported to `sink` before it
    /// is handed over, so the status is never behind what is convolved.
    fn grid(&self, request: HrirRequest, stores: &StoreRoot, sink: &HrirStatusSink) -> Grid {
        let mut grid = BinauralRenderer::build_grid(
            request.source,
            request.head_radius_m,
            request.diffuse_field_eq,
            self.sample_rate,
            stores,
        );
        grid.file_generation = request.file_generation;
        sink(grid.status());
        grid
    }
}

impl StageBuilder for GridBuilder {
    const WORKER_NAME: &'static str = "binaural-hrir-rebuild";
    const RECLAIMER_NAME: &'static str = "binaural-hrir-reclaim";
    type Request = HrirRequest;
    type Status = HrirStatus;
    type Output = Grid;
    type Retired = Retired;

    fn build(
        &self,
        request: HrirRequest,
        stores: &StoreRoot,
        sink: &HrirStatusSink,
    ) -> Option<Grid> {
        Some(self.grid(request, stores, sink))
    }
}

/// Owns the per-channel binaural DSP state and the HRIR set; renders all input
/// channels of a frame to interleaved stereo.
pub struct BinauralRenderer {
    sample_rate: u32,
    hrir: Box<Grid>,
    /// HRIR source last *requested* (the active grid may briefly lag it while
    /// the worker builds — see [`Self::ensure_source`]).
    source: HrirSource,
    /// Head radius last requested, as a millimetre key.
    head_radius_mm: u16,
    /// Diffuse-field equalisation last requested.
    diffuse_field_eq: bool,
    /// [`RendererControl::hrir_file_generation`] last seen: a move
    /// rebuilds a SOFA source whose file was replaced under its name.
    ///
    /// [`RendererControl::hrir_file_generation`]: crate::live_params::RendererControl::hrir_file_generation
    file_generation: u64,
    /// The request for the source above has not reached the worker yet: its
    /// queue was full. Sent again on the next frame.
    request_due: bool,
    /// A change is waiting for room in the reclaimer's queue: none of the
    /// fields above has taken it up yet.
    held_back: bool,
    /// Builds the grids off the audio thread, and frees the replaced ones.
    worker: StageWorker<GridBuilder>,
    /// Per-input-channel DSP state, indexed directly by channel. The first
    /// [`PREALLOC_CHANNELS`] slots are built at construction; a wider stream
    /// grows the vector and fills the extra slots on first use.
    channels: Vec<Option<ChannelDsp>>,
    /// DSP state for the extra source (the object test), kept apart from
    /// `channels` on purpose: it is not a channel and the input width it would
    /// otherwise be indexed past changes whenever playback starts or stops.
    /// Kept across tests and drained like a channel that went silent, so a
    /// test never starts on a frozen tail — nor on a fresh allocation.
    extra_dsp: ChannelDsp,
    /// Reusable HRIR scratch so `at()` writes in place (no per-channel alloc).
    hrir_scratch: HrirPair,
    /// Bumped every time a rebuilt grid is swapped in, so the per-channel
    /// direction cache cannot match across two different datasets.
    hrir_generation: u32,
    /// Shared late-reverb tail. Allocated with the renderer; cleared in
    /// place when the reverb is switched off.
    fdn: Fdn,
    /// Whether the tail holds anything since it was last cleared.
    fdn_live: bool,
    /// Reverb send buses, one sample per frame each (reused): each source's
    /// send is panned between them by its lateral position, so the tail
    /// starts on the source's side before it goes diffuse.
    reverb_bus_l: Vec<f32>,
    reverb_bus_r: Vec<f32>,
    /// Early-reflection buses, one sample per frame each (reused): every
    /// channel's reflections sum here, and go through [`Self::refl_hp`]
    /// once for the whole mix rather than once per channel.
    refl_bus_l: Vec<f32>,
    refl_bus_r: Vec<f32>,
    /// The high-pass of the reflection buses, per ear (see
    /// [`reflections::HIGHPASS_HZ`]).
    refl_hp: [crate::dsp::iir::Biquad; 2],
    /// The direct (LFE) feed's level over the set's bass (see [`lfe`]).
    lfe_gain: lfe::LfeGain,
    /// The LFE's feed, one sample per frame, alike in both ears (reused):
    /// kept out of the mix the others are delayed in.
    lfe_bus: Vec<f32>,
    /// Per ear, holds back the mix of everything but the LFE until the LFE
    /// is through its low-pass (see [`lfe::delay_samples`]).
    lfe_wait: [IntegerDelay; 2],
}

impl BinauralRenderer {
    /// A renderer whose build status goes nowhere (tests, hosts without a
    /// control surface). See [`Self::with_status_sink`].
    pub fn new(sample_rate: u32) -> Self {
        Self::with_status_sink(
            sample_rate,
            crate::live_params::DEFAULT_DIFFUSE_FIELD_EQ,
            std::sync::Arc::new(|_| {}),
        )
    }

    /// A renderer that reports every HRIR build's [`HrirStatus`] to `sink`,
    /// its initial grid built with `diffuse_field_eq`: the value the live
    /// parameters hold, so the first frame does not rebuild it.
    pub fn with_status_sink(
        sample_rate: u32,
        diffuse_field_eq: bool,
        sink: HrirStatusSink,
    ) -> Self {
        Self::on_worker(
            sample_rate,
            diffuse_field_eq,
            sink,
            StageWorker::with_status_sink,
        )
    }

    /// [`Self::with_status_sink`] on the worker `start` makes of the builder
    /// and the sink.
    fn on_worker(
        sample_rate: u32,
        diffuse_field_eq: bool,
        sink: HrirStatusSink,
        start: impl FnOnce(GridBuilder, HrirStatusSink) -> StageWorker<GridBuilder>,
    ) -> Self {
        let source = HrirSource::default();
        // The initial (default) grid is built synchronously: `new` runs on
        // a control thread, and the renderer must be usable immediately.
        // Later builds (allocations, provider renders, SOFA file I/O) must
        // never run on the audio thread: they are the worker's.
        let head_radius_m = itd::DEFAULT_HEAD_RADIUS_M;
        let builder = GridBuilder { sample_rate };
        let initial = Box::new(builder.grid(
            HrirRequest {
                source: source.clone(),
                head_radius_m,
                diffuse_field_eq,
                file_generation: 0,
            },
            // The default source reads no file.
            &StoreRoot::default(),
            &sink,
        ));
        Self {
            sample_rate,
            hrir: initial,
            source,
            head_radius_mm: head_radius_key(head_radius_m),
            diffuse_field_eq,
            file_generation: 0,
            request_due: false,
            held_back: false,
            worker: start(builder, sink),
            // Every state a stream up to PREALLOC_CHANNELS wide can need,
            // built here on the control thread.
            channels: (0..PREALLOC_CHANNELS)
                .map(|_| Some(ChannelDsp::new(sample_rate)))
                .collect(),
            extra_dsp: ChannelDsp::new(sample_rate),
            hrir_scratch: HrirPair {
                left: [0.0; HRIR_LEN],
                right: [0.0; HRIR_LEN],
            },
            hrir_generation: 0,
            fdn: Fdn::new(sample_rate),
            fdn_live: false,
            reverb_bus_l: Vec::with_capacity(REVERB_BUS_CAPACITY),
            reverb_bus_r: Vec::with_capacity(REVERB_BUS_CAPACITY),
            refl_bus_l: Vec::with_capacity(REVERB_BUS_CAPACITY),
            refl_bus_r: Vec::with_capacity(REVERB_BUS_CAPACITY),
            refl_hp: [reflections::highpass(sample_rate); 2],
            lfe_gain: lfe::LfeGain::default(),
            lfe_bus: Vec::with_capacity(REVERB_BUS_CAPACITY),
            // The ITD lines' lookahead is part of the wait.
            lfe_wait: std::array::from_fn(|_| {
                IntegerDelay::new(
                    lfe::delay_samples(sample_rate).saturating_sub(itd_delay::LOOKAHEAD),
                )
            }),
        }
    }

    /// Samples the rendered output is behind its input: the ITD lines'
    /// lookahead and the wait for the LFE's low-pass, together what that
    /// filter delays the LFE by ([`lfe::delay_samples`]). The same whether or
    /// not a channel carries an LFE.
    pub fn latency_samples(&self) -> usize {
        itd_delay::LOOKAHEAD + self.lfe_wait[0].delay()
    }

    /// What one sample on a direct (LFE) channel weighs in each ear, past
    /// its low-pass: the live level over the set's bass.
    #[cfg(test)]
    pub(crate) fn lfe_ear_gain(&self) -> f32 {
        self.lfe_gain.linear() * self.hrir.set.bass_gain()
    }

    /// The LFE's level in each ear over a main channel's bass, in dB: the
    /// live option `binaural_lfe_gain_db` (see [`lfe`]). Cheap to call every
    /// frame.
    pub fn set_lfe_gain_db(&mut self, db: f32) {
        self.lfe_gain.set_db(db);
    }

    /// Build requested grids on the calling thread, inside
    /// [`Self::ensure_source`], so a source change takes effect on the very
    /// frame that requests it.
    ///
    /// For offline renders: the asynchronous swap lands at whichever block
    /// the worker happens to finish by, so two renders of the same input
    /// would differ. A live host must leave this off — a build allocates and
    /// may read a SOFA file, which the audio thread must never wait for. The
    /// steady-state per-frame cost is the same either way. Set it before the
    /// first frame: a build already handed to the worker still lands late.
    pub fn set_synchronous_builds(&mut self, on: bool) {
        self.worker.set_synchronous_builds(on);
    }

    /// See [`StageWorker::hold_builds`].
    #[cfg(test)]
    pub(crate) fn hold_builds(&self) -> impl Drop + use<> {
        self.worker.hold_builds()
    }

    /// Silence every history in place: each channel's ITD lines, convolver
    /// windows, reflection ring and air filter, the extra source's, the
    /// late-reverb network and what waits for the LFE. Kernels and
    /// parameters stay. What a seek needs: the room of what played before
    /// must not ring on into what plays next. Nothing allocates.
    pub fn clear_history(&mut self) {
        for dsp in self.channels.iter_mut().flatten() {
            dsp.clear_history();
        }
        self.extra_dsp.clear_history();
        self.fdn.clear();
        self.fdn_live = false;
        for hp in &mut self.refl_hp {
            hp.reset();
        }
        for wait in &mut self.lfe_wait {
            wait.clear();
        }
    }

    /// Bumped by every grid swap: tells a caller whether a call built one.
    pub(crate) fn grid_generation(&self) -> u32 {
        self.hrir_generation
    }

    /// Whether the grid being convolved is diffuse-field equalised.
    #[cfg(test)]
    pub(crate) fn grid_diffuse_field_eq(&self) -> bool {
        self.hrir.diffuse_field_eq
    }

    /// The source the grid being convolved was requested with.
    #[cfg(test)]
    pub(crate) fn grid_source(&self) -> &HrirSource {
        &self.hrir.requested
    }

    /// Identity of the active HRIR grid (tests observe the async swap with it).
    #[cfg(test)]
    fn hrir_grid_id(&self) -> usize {
        &raw const *self.hrir as usize
    }

    /// Look bare SOFA names up in `stores`: the engine's own HRTF store.
    pub fn set_stores(&mut self, stores: StoreRoot) {
        self.worker.set_stores(stores);
    }

    /// Whether a requested source change has not been swapped in yet, i.e. the
    /// grid being convolved is not the one last requested.
    ///
    /// [`Self::ensure_source`] hands a request to the rebuild worker and keeps
    /// rendering with the previous grid until the result lands, so "requested"
    /// and "live" are genuinely different questions. Anything that must
    /// attribute its output to a specific HRIR set has to wait on this.
    pub fn rebuild_pending(&self) -> bool {
        self.held_back || !self.is_requested(&self.hrir)
    }

    /// Whether `grid` is the one last requested.
    fn is_requested(&self, grid: &Grid) -> bool {
        self.source == grid.requested
            && (!self.source.uses_head_radius() || self.head_radius_mm == grid.head_radius_mm)
            && self.diffuse_field_eq == grid.diffuse_field_eq
            && (!matches!(self.source, HrirSource::Sofa(_))
                || self.file_generation == grid.file_generation)
    }

    /// Build the grid for `requested`. A SOFA source that cannot be loaded
    /// falls back to the embedded KEMAR set; the grid then records both
    /// sources and the reason, for [`HrirStatus`].
    fn build_grid(
        requested: HrirSource,
        head_radius_m: f32,
        diffuse_field_eq: bool,
        sample_rate: u32,
        stores: &StoreRoot,
    ) -> Grid {
        let (set, effective, error) = match &requested {
            HrirSource::Sofa(path) => {
                match Self::load_sofa(path, diffuse_field_eq, sample_rate, stores) {
                    Ok(set) => (set, requested.clone(), None),
                    Err(reason) => {
                        log::warn!(
                            "binaural: SOFA source '{path}' unavailable ({reason}); falling back to SAF KEMAR"
                        );
                        (
                            Self::build_hrir(
                                &HrirSource::SafKemar,
                                head_radius_m,
                                diffuse_field_eq,
                                sample_rate,
                            ),
                            HrirSource::SafKemar,
                            Some(reason),
                        )
                    }
                }
            }
            // A room response is rendered by the cascaded BRIR stage, which
            // reports its own load status; the direct path's grid is the
            // embedded set meanwhile, and that is not an error.
            HrirSource::Brir(_) => (
                Self::build_hrir(
                    &HrirSource::SafKemar,
                    head_radius_m,
                    diffuse_field_eq,
                    sample_rate,
                ),
                HrirSource::SafKemar,
                None,
            ),
            other => (
                Self::build_hrir(other, head_radius_m, diffuse_field_eq, sample_rate),
                other.clone(),
                None,
            ),
        };
        Grid {
            requested,
            file_generation: 0,
            head_radius_mm: head_radius_key(head_radius_m),
            diffuse_field_eq,
            effective,
            error,
            set,
        }
    }

    fn build_hrir(
        source: &HrirSource,
        head_radius_m: f32,
        diffuse_field_eq: bool,
        sample_rate: u32,
    ) -> HrirSet {
        let build = |p: &dyn hrir::HrirProvider| HrirSet::build(p, sample_rate, diffuse_field_eq);
        match source {
            HrirSource::Synthetic => build(&hrir::SyntheticHrir { head_radius_m }),
            HrirSource::Pinna {
                preset,
                d_scale_pct,
                depth_pct,
            } => {
                let scale = *d_scale_pct as f32 / 100.0;
                let d = preset.d_base().map(|x| x * scale);
                build(&ParametricPinnaHrir {
                    d,
                    depth: *depth_pct as f32 / 100.0,
                    head_radius_m,
                })
            }
            HrirSource::Prtf {
                freq_scale_pct,
                depth_pct,
            } => build(&SpagnolPrtfHrir {
                depth: *depth_pct as f32 / 100.0,
                freq_scale: *freq_scale_pct as f32 / 100.0,
                head_radius_m,
            }),
            HrirSource::SafKemar | HrirSource::Brir(_) => {
                build(&*MeasuredHrirData::saf_kemar_shared(sample_rate))
            }
            // Loaded by `build_grid`, which owns the store and the fallback;
            // never asked of this one.
            HrirSource::Sofa(_) => build(&*MeasuredHrirData::saf_kemar_shared(sample_rate)),
        }
    }

    /// The set from a SOFA file, or the reason it could not be loaded — the
    /// text that reaches the control surface.
    fn load_sofa(
        path: &str,
        diffuse_field_eq: bool,
        sample_rate: u32,
        stores: &StoreRoot,
    ) -> Result<HrirSet, String> {
        if path.trim().is_empty() {
            return Err("no SOFA file selected".to_string());
        }
        Self::load_sofa_file(path, diffuse_field_eq, sample_rate, stores)
    }

    #[cfg(feature = "sofa")]
    fn load_sofa_file(
        path: &str,
        diffuse_field_eq: bool,
        sample_rate: u32,
        stores: &StoreRoot,
    ) -> Result<HrirSet, String> {
        measured::hrir_set_from_sofa(path, stores, sample_rate, diffuse_field_eq)
            .map_err(|e| e.to_string())
    }

    #[cfg(not(feature = "sofa"))]
    fn load_sofa_file(
        _path: &str,
        _diffuse_field_eq: bool,
        _sample_rate: u32,
        _stores: &StoreRoot,
    ) -> Result<HrirSet, String> {
        Err("SOFA support not built into this renderer (enable the 'sofa' feature)".to_string())
    }

    /// Track the requested HRIR source and head radius. Called once per frame from the audio
    /// thread; the steady-state cost is one compare plus a few atomic loads. On
    /// an actual change it only pushes a request to the rebuild worker — the
    /// grid build (allocations, provider renders, SOFA file I/O) never runs
    /// here (issue #153). Frames keep rendering with the previous grid until
    /// the worker's result lands — unless [`Self::set_synchronous_builds`] is
    /// on, in which case the grid is built here and live on this frame.
    ///
    /// Nothing here allocates or frees (synchronous builds aside): what is
    /// replaced goes to the reclaimer, and while that thread is behind the
    /// renderer keeps the grid it has and holds the change back, rather than
    /// run out of room for what it replaces.
    pub fn ensure_source(
        &mut self,
        source: &HrirSource,
        head_radius_m: f32,
        diffuse_field_eq: bool,
        file_generation: u64,
    ) {
        // The head radius only matters to the parametric sources: a measured
        // set was measured on its own head, and a live radius tweak must not
        // rebuild it for nothing.
        let radius_mm = head_radius_key(head_radius_m);
        let radius_moved = source.uses_head_radius() && radius_mm != self.head_radius_mm;
        let eq_moved = diffuse_field_eq != self.diffuse_field_eq;
        // Only a SOFA source reads a file here (a BRIR set is the cascade's,
        // its direct path is the embedded set).
        let file_replaced =
            file_generation != self.file_generation && matches!(source, HrirSource::Sofa(_));
        let source_moved = &self.source != source;
        let changed = source_moved || radius_moved || eq_moved || file_replaced;
        // An offline render's output must not depend on the reclaimer.
        if !self.worker.has_room() && !self.worker.builds_synchronously() {
            self.held_back = changed;
            return;
        }
        self.held_back = false;
        // Before the change is taken up: a grid landing on the frame of the
        // next change plays until that one's lands.
        self.take_grid();
        self.file_generation = file_generation;
        // A measured source remembers the radius too, so a later switch to a
        // parametric one builds with the current head, not a stale one.
        self.head_radius_mm = radius_mm;
        self.diffuse_field_eq = diffuse_field_eq;
        if source_moved {
            let replaced = std::mem::replace(&mut self.source, source.clone());
            self.worker.retire(Retired::Source(replaced));
        }
        self.request_due |= changed;
        if self.request_due {
            // Refused while the worker's queue is full: asked again on the
            // next frame.
            self.request_due = !self.worker.request(|| HrirRequest {
                source: source.clone(),
                head_radius_m,
                diffuse_field_eq,
                file_generation,
            });
            // A synchronous build is there already.
            self.take_grid();
        }
    }

    /// Install the grid the worker has finished, if there is one and it is
    /// still the one wanted: a result for a request since superseded by a
    /// synchronous build would otherwise replace that build's, and nothing
    /// would ask for the right one again.
    fn take_grid(&mut self) {
        let Some(grid) = self.worker.take() else {
            return;
        };
        let replaced = if self.is_requested(&grid) {
            // Invalidates every channel's cached lattice direction at once —
            // the new grid answers differently for the same key.
            self.hrir_generation = self.hrir_generation.wrapping_add(1);
            std::mem::replace(&mut self.hrir, grid)
        } else {
            grid
        };
        self.worker.retire(Retired::Grid(replaced));
    }

    /// Render one frame to interleaved stereo.
    ///
    /// - `chan_pos[c]`: world (ADM) position of input channel `c`.
    /// - `chan_gain[c]`: linear gain ramp for channel `c` over the block
    ///   (object mute/gain folded in), applied per sample.
    /// - `chan_feed[c]`: how channel `c` reaches the ears. A channel that
    ///   keeps its direct-routing intent (a bed mapped to a `spatialize:
    ///   false` speaker) is fed to both ears equally, bypassing
    ///   HRIR/ITD/air/reflections/reverb: dry at constant power, or, the
    ///   LFE, low-passed and at its level (see [`ChannelFeed`]). Missing
    ///   entries read as spatialized.
    /// - `out`: must be `sample_length * 2`, pre-zeroed.
    /// - `extra`: an optional source that is not an input channel — the object
    ///   test. Rendered exactly like a spatialized channel, from its own DSP
    ///   slot past the end of the input channels.
    #[allow(clippy::too_many_arguments)]
    pub fn render_frame(
        &mut self,
        input_pcm: &[f32],
        input_channel_count: usize,
        sample_length: usize,
        params: &BinauralFrameParams,
        chan_pos: &[[f64; 3]],
        chan_gain: &[ChannelGain],
        chan_feed: &[ChannelFeed],
        extra: Option<ExtraSource<'_>>,
        out: &mut [f32],
    ) {
        let BinauralFrameParams {
            head_pose,
            unit_scale_m,
            head_radius_m,
            ref reflections,
            ref reverb,
            air_absorption,
            hrir_update_lattice,
            cue_distance,
        } = *params;
        debug_assert_eq!(out.len(), sample_length * 2);
        if sample_length == 0 || (input_channel_count == 0 && extra.is_none()) {
            return;
        }
        // The extra source gets a DSP slot of its own — its convolvers, delay
        // lines and reflection bank persist across blocks like any channel's,
        // and that continuity is what lets it move without clicking.
        //
        // A *dedicated* slot, not one indexed past the input channels: the
        // input width is not a constant. It is 2 while the idle feed fabricates
        // silence and whatever the programme carries once one starts, so a slot
        // at `input_channel_count` moves the moment playback begins or ends —
        // landing on a fresh (silent, warming up) DSP, or on the state of a
        // channel that used to live there.
        // The extra slot also runs with no extra source while its state is
        // still draining (see `ChannelDsp::flush`), on silence: that is how
        // the end of one object test leaves nothing behind for the next.
        let extra_slot = extra.is_some() || self.extra_dsp.flush > 0;
        let source_count = input_channel_count + usize::from(extra_slot);
        if self.channels.len() < input_channel_count {
            // Wider than the preallocation: grow, and fill on first use.
            self.channels.resize_with(input_channel_count, || None);
        }

        // Late-reverb bus: per-channel sends accumulate here; the shared FDN
        // turns the mono sum into a decorrelated stereo tail after the loop.
        // The reflection room, grown to contain the scene, proportions kept
        // (see `reflections::room_containing_scene`): once per frame, for
        // every channel's image sources below.
        let room_m = reflections::room_containing_scene(reflections.room_size_m, unit_scale_m);

        let reverb_active = reverb.enabled;
        if reverb_active {
            self.fdn.set_params(reverb);
            self.fdn_live = true;
            self.reverb_bus_l.clear();
            self.reverb_bus_l.resize(sample_length, 0.0);
            self.reverb_bus_r.clear();
            self.reverb_bus_r.resize(sample_length, 0.0);
        } else if self.fdn_live {
            // Switched off: silence the tail in place (what dropping and
            // rebuilding the network used to do, minus the allocation).
            self.fdn.clear();
            self.fdn_live = false;
        }
        if reflections.enabled {
            self.refl_bus_l.clear();
            self.refl_bus_l.resize(sample_length, 0.0);
            self.refl_bus_r.clear();
            self.refl_bus_r.resize(sample_length, 0.0);
        } else {
            // Switched off, the taps stop at once (they only keep their ring
            // current): so does the filter, which starts from rest next time.
            for hp in &mut self.refl_hp {
                hp.reset();
            }
        }

        // One run of a channel on its way through the sample loop below: the
        // un-absorbed signal the reflections read, and each ear's ITD-delayed
        // signal, which its convolver then filters in place.
        let mut dry = [0.0f32; EAR_RUN];
        let mut ear_l = [0.0f32; EAR_RUN];
        let mut ear_r = [0.0f32; EAR_RUN];
        // The direct (LFE) feed into each ear: the live level over the set's
        // own bass (see [`lfe`]). Once per frame.
        let lfe_ear_gain = self.lfe_gain.linear() * self.hrir.set.bass_gain();
        let lfe_settle = lfe::settle_samples(self.sample_rate);
        self.lfe_bus.clear();
        self.lfe_bus.resize(sample_length, 0.0);

        for c in 0..source_count {
            // Past the input channels sits the extra source (the object test).
            // Its PCM is mono, hence the stride of 1 — that triple is the only
            // thing that differs from a channel all the way down.
            let in_extra_slot = c >= input_channel_count;
            let extra_here = extra.as_ref().filter(|_| in_extra_slot);
            let (src_pcm, src_stride, src_offset) = match extra_here {
                Some(e) => (e.pcm, 1usize, 0usize),
                // The extra slot draining with no source: no PCM to read,
                // which the silent path below never does.
                None if in_extra_slot => (&[][..], 1usize, 0usize),
                None => (input_pcm, input_channel_count, c),
            };
            // How much of the frame this source actually has. Full length for a
            // channel; for the extra source, however far its block got before
            // the cap ended it (see `ExtraSource::pcm`). Reading `sample_length`
            // regardless is an out-of-bounds panic on the render thread — which
            // is how a binaural object test died at the two-minute mark.
            let span = match extra_here {
                Some(e) => sample_length.min(e.pcm.len()),
                None => sample_length,
            };
            if span == 0 {
                continue;
            }
            let gain = match extra_here {
                Some(e) => ChannelGain::flat(e.gain),
                None if in_extra_slot => ChannelGain::flat(0.0),
                None => chan_gain.get(c).copied().unwrap_or(ChannelGain::flat(0.0)),
            };
            let silent = gain.is_silent();
            if silent {
                // A silent channel is skipped only once its state has
                // nothing left to say. While it has, the block runs through
                // the full path below on zeros: the reflections of what was
                // playing keep arriving at their delays, the convolver and
                // ITD windows drain, and time keeps moving for this channel
                // — so nothing is frozen to replay when the gain returns.
                let draining = if in_extra_slot {
                    self.extra_dsp.flush > 0
                } else {
                    self.channels
                        .get(c)
                        .and_then(|s| s.as_ref())
                        .is_some_and(|dsp| dsp.flush > 0)
                };
                if !draining {
                    continue;
                }
            }
            // Direct (non-spatialized) feed (issues #156, #891): the channel
            // goes to both ears alike, dry — no HRIR, no ITD, no air, no
            // reflections, no reverb send. The LFE, whose sub-bass carries no
            // usable direction, is low-passed to its band and played at its
            // in-band level over the mains' bass (see [`lfe`]); any other
            // channel kept on a non-spatialized speaker goes full band at
            // constant power. Head rotation deliberately has no effect.
            // The extra source is never "direct": it is an object by definition,
            // and placing it is the entire point.
            let feed = if in_extra_slot {
                ChannelFeed::Spatialized
            } else {
                chan_feed.get(c).copied().unwrap_or_default()
            };
            if feed.is_direct() {
                let lfe = feed == ChannelFeed::Lfe;
                // The dry feed is delayed by the ITD lines' lookahead, like
                // every spatialized channel; the LFE goes to its own bus,
                // and the rest waits for its low-pass at the end of the
                // frame. Either way a bed lands with the rest of the mix, at
                // the output latency the renderer reports.
                // Preallocated up to PREALLOC_CHANNELS, like the path below.
                let rate = self.sample_rate;
                let dsp = self.channels[c].get_or_insert_with(|| ChannelDsp::new(rate));
                // Nothing of the spatialized state is drained on this path:
                // entering it drops that path's tail, once, so a channel
                // switching back starts its histories over instead of
                // replaying what they held. Only the lookahead ring has to
                // empty once the feed stops — including what an earlier
                // direct block left in it that the spatialized path has not
                // played out yet: the drain counter restarts from that, not
                // from zero, or a muted channel would skip the rest and
                // replay it on unmute.
                // The low-pass is this path's alone: what it held when the
                // channel left direct routing is stale by now.
                // A dry feed has none: it must not carry the LFE's into a
                // later switch back.
                if dsp.spatial_live || !lfe {
                    dsp.lfe_lp.reset();
                }
                if dsp.spatial_live {
                    dsp.clear_spatial_history();
                    dsp.flush = dsp.direct_pending as u32;
                }
                // Once silent, the LFE's low-pass rings on, and the dry feed
                // has its lookahead ring left: the drain runs them out.
                dsp.flush = if silent {
                    dsp.flush.saturating_sub(span as u32)
                } else if lfe {
                    lfe_settle
                } else {
                    itd_delay::LOOKAHEAD as u32
                };
                if lfe {
                    // If the channel's feed was dry until now, its ring
                    // plays out first.
                    dsp.play_out_direct(span, out);
                    for (s, bus) in self.lfe_bus[..span].iter_mut().enumerate() {
                        let g = gain.start + gain.step * s as f32;
                        let x = src_pcm[s * src_stride + src_offset] * g;
                        *bus += dsp.lfe_lp.process(x) * lfe_ear_gain;
                    }
                    continue;
                }
                for s in 0..span {
                    let g = gain.start + gain.step * s as f32;
                    let v = src_pcm[s * src_stride + src_offset] * g * DIRECT_EAR_GAIN;
                    let delayed = std::mem::replace(&mut dsp.direct_ring[dsp.direct_pos], v);
                    dsp.direct_pos += 1;
                    if dsp.direct_pos == itd_delay::LOOKAHEAD {
                        dsp.direct_pos = 0;
                    }
                    let o = s * 2;
                    out[o] += delayed;
                    out[o + 1] += delayed;
                }
                dsp.direct_pending = itd_delay::LOOKAHEAD;
                continue;
            }
            let pos = match extra_here {
                Some(e) => e.position,
                None => chan_pos.get(c).copied().unwrap_or([0.0, 1.0, 0.0]),
            };

            // World → head-relative direction, then spherical angles.
            let hp = head_pose.rotate(pos);
            let (hx, hy, hz) = (hp[0] as f32, hp[1] as f32, hp[2] as f32);
            // Isotropic distance scale → metric distance (m). Direction is
            // scale-invariant. Object/bed levels are authored upstream (Atmos
            // object gain), so the direct path applies NO inverse-distance gain;
            // dist_m only drives the distance *cues* (air absorption, reverb
            // send, early reflections), never the direct object level. Those
            // cues are therefore expressed relative to the direct sound: the
            // 1/d the direct path does not apply is folded into them.
            //
            // The distance is measured against the room's surface, not as a
            // raw Euclidean radius (#753): positions sit on the cube, so a
            // corner of a 7.1.4 is √2 or √3 farther than a face centre while
            // a listener hears a room's speakers as equidistant. The radius
            // of the cube in the source's direction is |p|₂/|p|∞, so this
            // distance is |p|∞: 1 anywhere on the surface, nearer inside,
            // farther outside. A position read on the sphere already has the
            // distance to the surface as its radius, so it is measured as
            // one (#892). The cue position below keeps the direction and
            // takes that distance.
            let dist_norm = cue_distance.of(pos);
            let dist_m = (dist_norm * unit_scale_m).max(0.0);

            let rate = self.sample_rate;
            let dsp = if in_extra_slot {
                &mut self.extra_dsp
            } else {
                // Preallocated up to PREALLOC_CHANNELS; past that, built on
                // first use (an allocation on this thread, once per slot).
                self.channels[c].get_or_insert_with(|| ChannelDsp::new(rate))
            };
            dsp.spatial_live = true;
            // If the channel's feed was dry until now, its ring plays out
            // first.
            dsp.play_out_direct(span, out);
            // History clears retain the delay targets and kernels. A hit
            // skips only target calculation: the existing ramps, fades
            // and distance-dependent cues still advance normally.
            let inputs = DirectionInputs {
                head_relative: [hx, hy, hz].map(f32::to_bits),
                radius: head_radius_m.to_bits(),
                lattice: hrir_update_lattice,
                generation: self.hrir_generation,
            };
            if dsp.last_inputs.as_ref() != Some(&inputs) {
                dsp.last_inputs = Some(inputs);
                let az_rad = hx.atan2(hy); // 0 = front, + = right
                let horiz = (hx * hx + hy * hy).sqrt();
                let el_rad = hz.atan2(horiz);

                // ITD stays continuous: it is the dominant lateralisation cue, and
                // it is a closed-form formula feeding an interpolating delay line —
                // cheap enough that quantizing it would buy nothing.
                let (itd_l, itd_r) = itd::ear_delays_seconds(az_rad, el_rad, head_radius_m);

                // The HRIR is the expensive one, so it updates on a lattice
                // instead. The kernel is a pure function of this key, so an
                // unchanged key means `at()` would rebuild the very kernels the
                // convolvers already hold: skip the four-pair gather *and* the
                // kernel compare rather than paying both to learn nothing moved.
                // Skipping also leaves no crossfade armed, which halves the tap
                // loop for the block (one dot product instead of two).
                let dir = (
                    self.hrir_generation,
                    self.hrir.set.quantize_direction(
                        az_rad.to_degrees(),
                        el_rad.to_degrees(),
                        hrir_update_lattice.subdiv(),
                    ),
                );
                if dsp.last_dir != Some(dir) {
                    dsp.last_dir = Some(dir);
                    self.hrir.set.at_key(dir.1, &mut self.hrir_scratch);
                    // Kernel changes (moving object / head) crossfade over the
                    // block — capped at HRIR_LEN samples for large offline blocks
                    // — so the transfer function never jumps at a block boundary
                    // (issue #155).
                    let len = self.hrir.set.len();
                    let fade = sample_length.min(len);
                    dsp.conv_l
                        .set_coeffs_smooth(&self.hrir_scratch.left[..len], fade);
                    dsp.conv_r
                        .set_coeffs_smooth(&self.hrir_scratch.right[..len], fade);
                }
                dsp.delay_l.set_target_ms(itd_l * 1000.0, self.sample_rate);
                dsp.delay_r.set_target_ms(itd_r * 1000.0, self.sample_rate);
            }

            // Air absorption: a one-pole low-pass whose cutoff falls with
            // distance (HF dies in air — true outdoors as much as indoors).
            // Bypass within 3 m; ~14 kHz at 10 m, ~5 kHz at 30 m, floor 2 kHz.
            dsp.air_coeff = match air_cutoff_hz(dist_m).filter(|_| air_absorption) {
                Some(fc) => crate::dsp::iir::one_pole_pole(fc, self.sample_rate),
                None => 0.0,
            };

            // Reverb send. In a room the reverberant field barely depends on
            // the source distance while the direct sound falls as 1/d, so
            // the direct/reverberant ratio — the dominant distance cue past
            // a metre — falls with distance. The direct path here keeps its
            // authored level instead of falling, so the send must rise in
            // its place: proportional to the distance, unity at the
            // reference, capped. (The previous `d / (d + 0.5)` saturated at
            // 1: +3 dB from 1 m to 10 m against a physical 20 dB, so the cue
            // stopped at arm's length.)
            let reverb_send = if reverb_active {
                // Multiplier on the (already gain-scaled) channel signal.
                (dist_m / REVERB_REF_DISTANCE_M).min(MAX_REVERB_SEND)
            } else {
                0.0
            };
            // Panned between the two send buses by the source's lateral
            // position (head-relative), at constant total send energy: a
            // source in the median plane feeds both alike, one at the ear
            // feeds that side's bus with √2 of the send.
            let (send_l, send_r) = {
                let norm = (hx * hx + hy * hy + hz * hz).sqrt();
                let lat = if norm > 1e-6 {
                    (hx / norm).clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                (
                    reverb_send * (1.0 - lat).sqrt(),
                    reverb_send * (1.0 + lat).sqrt(),
                )
            };

            // ── Early reflections: per-block image-source update ─────────────
            if reflections.enabled {
                let bank = &mut dsp.refl;
                // The source as the distance cues see it: its direction, at
                // the cue distance (see [`CueDistance`]).
                let euclid = ((pos[0] * pos[0] + pos[1] * pos[1] + pos[2] * pos[2]).sqrt()) as f32;
                let to_cue = if euclid > 1e-9 {
                    dist_norm / euclid * unit_scale_m
                } else {
                    0.0
                };
                let phys = [
                    pos[0] as f32 * to_cue,
                    pos[1] as f32 * to_cue,
                    pos[2] as f32 * to_cue,
                ];
                // The image sources are mirrors of the source *as pulled
                // inside the room*, so the direct-path reference for their
                // relative delays is that clamped source, not the raw one.
                // With the raw distance, a source outside the room (a scene
                // past the 20 m cap of the grown room) had every reflection
                // arrive early by the excess, and the near wall's at zero
                // delay — a coincident copy of the direct sound.
                // Both come back listener-relative (the walls are mirrored
                // in room coordinates, where the ears sit a seated height
                // above the floor, see `reflections::EAR_HEIGHT_M`), so
                // every distance below is measured from the ears.
                let src_m = reflections::clamp_into_room(phys, room_m);
                let d_src = (src_m[0] * src_m[0] + src_m[1] * src_m[1] + src_m[2] * src_m[2])
                    .sqrt()
                    .max(MIN_DISTANCE_M);
                let images = reflections::first_order_images(src_m, room_m);
                let c_sound = itd::SPEED_OF_SOUND;
                let itd_lookahead_s = itd_delay::LOOKAHEAD as f32 / self.sample_rate as f32;
                for (i, img) in images.iter().enumerate() {
                    let d_img = (img[0] * img[0] + img[1] * img[1] + img[2] * img[2])
                        .sqrt()
                        .max(MIN_DISTANCE_M);
                    // Relative to the direct path so the direct sound keeps
                    // zero added latency (A/V sync unchanged).
                    // Plus the direct path's interpolator lookahead (see
                    // `itd_delay`), so the reflections keep their place
                    // behind the direct sound.
                    let rel_delay_s = (d_img - d_src).max(0.0) / c_sound + itd_lookahead_s;
                    // Head-relative direction → broadband ILD pan (no HRIR
                    // conv per reflection: one tap + one multiply per ear)
                    // and the image's own ITD, added to each ear's tap delay:
                    // the reflections then lateralise by time like the direct
                    // sound does, which an ILD pan alone cannot give and is
                    // most of what makes them read as coming from a wall.
                    let ih = head_pose.rotate([img[0] as f64, img[1] as f64, img[2] as f64]);
                    let inorm = ((ih[0] * ih[0] + ih[1] * ih[1] + ih[2] * ih[2]) as f32)
                        .sqrt()
                        .max(1e-6);
                    let lat = (ih[0] as f32 / inorm).clamp(-1.0, 1.0);
                    let (itd_l_img, itd_r_img) = itd::ear_delays_from_lateral(lat, head_radius_m);
                    const SHADOW: f32 = 0.5;
                    let g_r = ((1.0 + SHADOW * lat) / (1.0 + SHADOW)).sqrt();
                    let g_l = ((1.0 - SHADOW * lat) / (1.0 + SHADOW)).sqrt();
                    // Level relative to the direct sound: the 1/d law of the
                    // image over the 1/d the direct path would have had
                    // (`d_src / d_img`), because the direct sound keeps its
                    // authored level. An absolute `1 / d_img` was only right
                    // for a source at 1 m and moved the wrong way with
                    // distance — a receding source got *drier*.
                    let g_dist = (d_src / d_img).min(MAX_DISTANCE_GAIN);
                    let g = reflections.level.clamp(0.0, 1.0) * g_dist;
                    // What takes the treble out of this reflection: the wall
                    // it bounced off, and the air along its own path — which
                    // is longer than the direct one, so the reflection is
                    // duller than the direct sound, not merely as dull.
                    let wall = reflections.wall_cutoff_hz.clamp(
                        reflections::MIN_WALL_CUTOFF_HZ,
                        reflections::MAX_WALL_CUTOFF_HZ,
                    );
                    let cutoff = match air_cutoff_hz(d_img).filter(|_| air_absorption) {
                        Some(fc) => wall.min(fc),
                        None => wall,
                    };
                    bank.set_targets(
                        i,
                        rel_delay_s + itd_l_img,
                        rel_delay_s + itd_r_img,
                        g * g_l,
                        g * g_r,
                        cutoff,
                    );
                }
            }

            // Signal rearms the drain; silence spends it. What the drain has
            // to cover follows what is being read: the ring while the
            // reflections are on, the ITD line otherwise.
            if !silent {
                dsp.refl_live = reflections.enabled;
            }
            dsp.flush = if silent {
                dsp.flush.saturating_sub(span as u32)
            } else {
                dsp.flush_len(self.sample_rate)
            };
            let reflections_on = reflections.enabled;

            let air = dsp.air_coeff;
            // The block goes through in runs of at most `EAR_RUN` samples: the
            // ITD lines fill a run per ear, each convolver filters its run in
            // one call (the tap loop wants a block, see `convolver`), then the
            // reflections and the mix take the result. Every stage keeps its
            // own state, so the sample order within each is all that matters.
            for run_start in (0..span).step_by(EAR_RUN) {
                let n = EAR_RUN.min(span - run_start);
                for i in 0..n {
                    let s = run_start + i;
                    // `raw` carries the object/metadata gain only; the direct
                    // path adds its distance gain, the reflection taps theirs.
                    // The air low-pass applies to the propagated wave, so it
                    // feeds the direct and the reverb send; the reflections
                    // filter their own paths (see below).
                    // A silent block reads no input at all — the draining
                    // extra slot has none to read.
                    let mut raw = if silent {
                        0.0
                    } else {
                        src_pcm[s * src_stride + src_offset] * (gain.start + gain.step * s as f32)
                    };
                    // The reflections take the un-absorbed signal: each tap
                    // carries its own low-pass for its own path (wall + air
                    // over the image distance), so the direct path's air
                    // filter must not be applied to them a second time.
                    dry[i] = raw;
                    if air > 0.0 {
                        dsp.air_state += (raw - dsp.air_state) * (1.0 - air);
                        raw = dsp.air_state;
                    }
                    // Authored object/bed level is respected: no 1/d
                    // attenuation.
                    ear_l[i] = raw;
                    ear_r[i] = raw;
                    if reverb_active {
                        self.reverb_bus_l[s] += raw * send_l;
                        self.reverb_bus_r[s] += raw * send_r;
                    }
                }
                dsp.delay_l.process_block(&mut ear_l[..n]);
                dsp.delay_r.process_block(&mut ear_r[..n]);
                dsp.conv_l.process_block(&mut ear_l[..n]);
                dsp.conv_r.process_block(&mut ear_r[..n]);
                let output = &mut out[run_start * 2..(run_start + n) * 2];
                if reflections_on {
                    let bus_l = &mut self.refl_bus_l[run_start..run_start + n];
                    let bus_r = &mut self.refl_bus_r[run_start..run_start + n];
                    for i in 0..n {
                        let (rl, rr) = dsp.refl.process(dry[i]);
                        bus_l[i] += rl;
                        bus_r[i] += rr;
                        output[2 * i] += ear_l[i];
                        output[2 * i + 1] += ear_r[i];
                    }
                } else {
                    dsp.refl.push_block(&dry[..n]);
                    for (i, pair) in output.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                        pair[0] += ear_l[i];
                        pair[1] += ear_r[i];
                    }
                }
            }
        }

        // The reflections of every channel, high-passed once for the mix.
        if reflections.enabled {
            let [hp_l, hp_r] = &mut self.refl_hp;
            for ((pair, &l), &r) in out
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(&self.refl_bus_l)
                .zip(&self.refl_bus_r)
            {
                pair[0] += hp_l.process(l);
                pair[1] += hp_r.process(r);
            }
        }

        // Shared tail: one FDN pass over the summed sends, added to the mix.
        if reverb_active {
            self.fdn
                .process_block(&self.reverb_bus_l, &self.reverb_bus_r, reverb.level, out);
        }

        // All of that waits for the LFE, which its low-pass plays late (see
        // [`lfe`]).
        let [wait_l, wait_r] = &mut self.lfe_wait;
        for (pair, &lfe) in out.as_chunks_mut::<2>().0.iter_mut().zip(&self.lfe_bus) {
            pair[0] = wait_l.push(pair[0]) + lfe;
            pair[1] = wait_r.push(pair[1]) + lfe;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Anechoic frame params: identity pose, unit scale, default head radius,
    /// reflections off — the legacy expectations below are HRIR/ITD-only.
    fn dry_params() -> BinauralFrameParams {
        BinauralFrameParams {
            head_pose: HeadPose::identity(),
            unit_scale_m: 1.0,
            head_radius_m: itd::DEFAULT_HEAD_RADIUS_M,
            reflections: BinauralReflections {
                enabled: false,
                ..Default::default()
            },
            reverb: BinauralReverb {
                enabled: false,
                ..Default::default()
            },
            air_absorption: false,
            hrir_update_lattice: crate::live_params::HrirUpdateLattice::default(),
            cue_distance: CueDistance::Cube,
        }
    }

    /// What a unit impulse on a direct (LFE) channel of `r` becomes in each
    /// ear, sample by sample from its arrival: the LFE band's low-pass at the
    /// LFE level over the set's bass, computed the way the render does.
    fn lfe_impulse_feed(r: &BinauralRenderer, len: usize) -> Vec<f32> {
        let gain = r.lfe_ear_gain();
        let mut lp = lfe::LfeFilter::new(r.sample_rate);
        (0..len)
            .map(|i| lp.process(if i == 0 { 1.0 } else { 0.0 }) * gain)
            .collect()
    }

    /// Steady-state power of a `hz` tone on one channel at `pos` (direct or
    /// not), summed over both ears, in dB: the last half of a second.
    fn tone_power_db(
        source: &HrirSource,
        diffuse_field_eq: bool,
        lfe_gain_db: f32,
        hz: f32,
        pos: [f64; 3],
        feed: ChannelFeed,
    ) -> f64 {
        let fs = 48_000u32;
        let mut r = BinauralRenderer::new(fs);
        r.set_synchronous_builds(true);
        r.set_lfe_gain_db(lfe_gain_db);
        let block = 480;
        let blocks = fs as usize / block;
        let mut power = 0.0f64;
        let mut count = 0usize;
        for b in 0..blocks {
            r.ensure_source(source, itd::DEFAULT_HEAD_RADIUS_M, diffuse_field_eq, 0);
            let input: Vec<f32> = (0..block)
                .map(|i| {
                    let t = (b * block + i) as f32 / fs as f32;
                    (std::f32::consts::TAU * hz * t).sin()
                })
                .collect();
            let mut out = vec![0.0f32; 2 * block];
            r.render_frame(
                &input,
                1,
                block,
                &dry_params(),
                &[pos],
                &[ChannelGain::flat(1.0)],
                &[feed],
                None,
                &mut out,
            );
            if b >= blocks / 2 {
                power += out.iter().map(|&v| (v as f64) * (v as f64)).sum::<f64>();
                count += block;
            }
        }
        10.0 * (power / count as f64).log10()
    }

    /// The LFE sits its level above a main channel's bass in the ears: +10
    /// dB by default, the in-band gain a subwoofer's calibration gives it on
    /// loudspeakers, and whatever `binaural_lfe_gain_db` asks for — for every
    /// HRIR set, equalised or not, whose bass is the reference. Before
    /// (#891) the LFE went to each ear at -3 dB of unity whatever the set:
    /// 2 to 5 dB *under* one main channel's bass, and 4.3 dB over it only
    /// with the embedded KEMAR set unequalised, whose bass sits 7 dB under
    /// the other sets'.
    #[test]
    fn the_lfe_sits_its_level_above_a_main_channels_bass() {
        let front = [0.0, 1.0, 0.0];
        let left = [-0.5, 0.866_025_4, 0.0];
        for (source, eq) in [
            (HrirSource::Synthetic, false),
            (HrirSource::SafKemar, false),
            (HrirSource::SafKemar, true),
        ] {
            for db in [lfe::DEFAULT_GAIN_DB, 0.0, 6.0] {
                for hz in [31.5, 63.0] {
                    let lfe = tone_power_db(&source, eq, db, hz, front, ChannelFeed::Lfe);
                    for pos in [front, left] {
                        let main =
                            tone_power_db(&source, eq, db, hz, pos, ChannelFeed::Spatialized);
                        // Less the low-pass's own slope in the band.
                        let over = lfe - main - lfe::lowpass_response_db(hz as f64);
                        assert!(
                            (over - db as f64).abs() < 0.5,
                            "{source:?} eq {eq}, {hz} Hz, at {pos:?}: LFE {over:+.2} dB over \
                             the main channel, asked {db:+} dB"
                        );
                    }
                }
            }
        }
    }

    /// A muted LFE channel plays its low-pass's ring out on schedule and
    /// keeps nothing to replay: an impulse, then the channel muted for a
    /// tenth of a second, then unmuted on silence. The output is the
    /// impulse's whole low-passed feed, as if nothing had been muted, and
    /// nothing after it. Without the drain, the channel stopped with the
    /// mute, and the filter resumed the tail on unmute.
    #[test]
    fn a_muted_lfe_rings_out_and_keeps_nothing() {
        let n = 64;
        let mut r = BinauralRenderer::new(48_000);
        let feed = lfe_impulse_feed(&r, 48_000);
        let mut out = Vec::new();
        let mut block = |input: &[f32], gain: f32| {
            let mut o = vec![0.0f32; input.len() * 2];
            r.render_frame(
                input,
                1,
                input.len(),
                &dry_params(),
                &[[0.0, 1.0, 0.0]],
                &[ChannelGain::flat(gain)],
                &[ChannelFeed::Lfe],
                None,
                &mut o,
            );
            out.extend_from_slice(&o);
        };
        let mut impulse = vec![0.0f32; n];
        impulse[0] = 1.0;
        block(&impulse, 1.0);
        for _ in 0..75 {
            block(&vec![0.0; n], 0.0);
        }
        for _ in 0..5 {
            block(&vec![0.0; n], 1.0);
        }
        for (t, f) in out.as_chunks::<2>().0.iter().enumerate() {
            let want = feed[t];
            assert!(
                (f[0] - want).abs() < 1e-9 && f[0] == f[1],
                "sample {t}: {f:?}, {want} expected"
            );
        }
    }

    /// A dry direct channel (a fixed bed speaker, not the LFE) plays an
    /// impulse whole, full band, at constant power in both ears, at the
    /// renderer's latency; muted, it drains its ring and keeps nothing;
    /// switched to the LFE on silence it brings nothing of an LFE low-pass
    /// with it.
    #[test]
    fn a_dry_direct_channel_plays_full_band_and_drains() {
        let n = 64;
        let mut r = BinauralRenderer::new(48_000);
        let latency = r.latency_samples();
        let mut out = Vec::new();
        let mut block = |input: &[f32], gain: f32, feed: ChannelFeed| {
            let mut o = vec![0.0f32; input.len() * 2];
            r.render_frame(
                input,
                1,
                input.len(),
                &dry_params(),
                &[[0.0, 1.0, 0.0]],
                &[ChannelGain::flat(gain)],
                &[feed],
                None,
                &mut o,
            );
            out.extend_from_slice(&o);
        };
        let mut impulse = vec![0.0f32; n];
        impulse[0] = 1.0;
        block(&impulse, 1.0, ChannelFeed::Dry);
        for _ in 0..10 {
            block(&vec![0.0; n], 0.0, ChannelFeed::Dry);
        }
        for _ in 0..5 {
            block(&vec![0.0; n], 1.0, ChannelFeed::Lfe);
        }
        for (t, f) in out.as_chunks::<2>().0.iter().enumerate() {
            let want = if t == latency { DIRECT_EAR_GAIN } else { 0.0 };
            assert!(
                f[0] == want && f[1] == want,
                "sample {t}: {f:?}, {want} expected"
            );
        }
    }

    /// A seek (`clear_history`) leaves nothing of the LFE's low-pass, nor of
    /// what waits for it, to ring on into what plays next: an impulse on the
    /// LFE, on a dry channel or on a placed one, a clear, then silence comes
    /// out silent, as from a fresh renderer.
    #[test]
    fn clearing_the_history_silences_the_lfe_and_what_waits_for_it() {
        let n = 64;
        let block = |r: &mut BinauralRenderer, input: &[f32], feed: ChannelFeed| -> Vec<f32> {
            let mut o = vec![0.0f32; input.len() * 2];
            r.render_frame(
                input,
                1,
                input.len(),
                &dry_params(),
                &[[0.0, 1.0, 0.0]],
                &[ChannelGain::flat(1.0)],
                &[feed],
                None,
                &mut o,
            );
            o
        };
        let mut impulse = vec![0.0f32; n];
        impulse[0] = 1.0;
        for feed in [ChannelFeed::Lfe, ChannelFeed::Dry, ChannelFeed::Spatialized] {
            let mut r = BinauralRenderer::new(48_000);
            let _ = block(&mut r, &impulse, feed);
            r.clear_history();
            for _ in 0..r.latency_samples().div_ceil(n) + 1 {
                let after = block(&mut r, &vec![0.0; n], feed);
                assert!(
                    after.iter().all(|&v| v == 0.0),
                    "{feed:?} rang on: {after:?}"
                );
            }
        }
    }

    /// Above its band the LFE is cut like a subwoofer's low-pass cuts it:
    /// what the channel carries two octaves over the band is not boosted by
    /// its +10 dB but heard some 40 dB down.
    #[test]
    fn the_lfe_feed_is_cut_above_its_band() {
        let front = [0.0, 1.0, 0.0];
        let src = HrirSource::Synthetic;
        let band = tone_power_db(
            &src,
            false,
            lfe::DEFAULT_GAIN_DB,
            40.0,
            front,
            ChannelFeed::Lfe,
        );
        let above = tone_power_db(
            &src,
            false,
            lfe::DEFAULT_GAIN_DB,
            480.0,
            front,
            ChannelFeed::Lfe,
        );
        assert!(
            band - above > 40.0,
            "{band:.1} dB in band, {above:.1} above"
        );
    }

    #[test]
    fn reusing_direction_targets_matches_recomputing_them_every_block() {
        use crate::live_params::HrirUpdateLattice;
        let mut cached = BinauralRenderer::new(48_000);
        let mut reference = BinauralRenderer::new(48_000);
        let mut params = dry_params();
        let mut pos = [0.35, 0.6, -0.2];
        for block in 0..96 {
            match block {
                5 => pos = [-0.75, 0.2, 0.4],
                10 => params.head_radius_m = 0.104,
                15 => params.head_pose = HeadPose::from_euler_deg(42.0, -11.0, 6.0),
                20 => params.hrir_update_lattice = HrirUpdateLattice::Coarse,
                25 => {
                    cached.hrir_generation += 1;
                    reference.hrir_generation += 1;
                }
                30 => {
                    cached.clear_history();
                    reference.clear_history();
                }
                35 => params.air_absorption = true,
                40 => params.unit_scale_m = 2.5,
                45 => params.reflections.enabled = true,
                50 => params.hrir_update_lattice = HrirUpdateLattice::Exact,
                55 => params.head_pose = HeadPose::identity(),
                60 => pos = [0.0, -0.4, 0.1],
                65 => pos[0] = -0.0,
                70 => params.reflections.enabled = false,
                75 => params.reflections.enabled = true,
                _ => {}
            }
            if let Some(dsp) = reference.channels[0].as_mut() {
                dsp.last_inputs = None;
            }
            let n = [1, 37, 40, 129, 512][block % 5];
            let input: Vec<f32> = (0..n)
                .map(|i| ((i + block) % 17) as f32 * 0.03 - 0.25)
                .collect();
            let render = |renderer: &mut BinauralRenderer| {
                let mut out = vec![0.0; 2 * n];
                renderer.render_frame(
                    &input,
                    1,
                    n,
                    &params,
                    &[pos],
                    &[ChannelGain::flat(1.0)],
                    &[],
                    None,
                    &mut out,
                );
                out.into_iter().map(f32::to_bits).collect::<Vec<_>>()
            };
            assert_eq!(render(&mut cached), render(&mut reference), "block {block}");
            assert_eq!(
                cached.channels[0].as_ref().unwrap().last_dir.unwrap().0,
                cached.hrir_generation
            );
        }
    }

    fn render_single(pos: [f64; 3]) -> (f32, f32) {
        let mut r = BinauralRenderer::new(48_000);
        let n = 512;
        // A silent first block lets the kernel crossfade (armed when a channel
        // first receives its HRIR) run to completion. Probing during the fade
        // would weight the kernel by the ramp and so measure its tail, not it.
        let silent = vec![0.0f32; n];
        let mut warm = vec![0.0f32; n * 2];
        r.render_frame(
            &silent,
            1,
            n,
            &dry_params(),
            &[pos],
            &[ChannelGain::flat(1.0)],
            &[],
            None,
            &mut warm,
        );
        // Single impulse: per-ear output energy then equals the (delay-preserved)
        // HRIR energy — a broadband probe that doesn't over-weight the Nyquist bin
        // the way an alternating ±1 input would on a measured HRIR.
        let mut input = vec![0.0f32; n];
        input[0] = 1.0;
        let mut out = vec![0.0f32; n * 2];
        r.render_frame(
            &input,
            1,
            n,
            &dry_params(),
            &[pos],
            &[ChannelGain::flat(1.0)],
            &[],
            None,
            &mut out,
        );
        let mut el = 0.0f32;
        let mut er = 0.0f32;
        for s in 0..n {
            el += out[s * 2] * out[s * 2];
            er += out[s * 2 + 1] * out[s * 2 + 1];
        }
        (el, er)
    }

    #[test]
    fn right_source_is_louder_in_right_channel() {
        let (el, er) = render_single([1.0, 0.0, 0.0]); // full right
        assert!(er > el, "L={el} R={er}");
    }

    /// The extra source is spatialized like a real channel, not summed flat.
    ///
    /// This is what makes a *binaural* object test worth having where a binaural
    /// speaker test is not: the object test has a direction, so it must get the
    /// HRIR path. Asserted by placing it hard right with silent input channels —
    /// if it were mixed centre (or bypassed), the ears would match.
    #[test]
    fn the_extra_source_is_spatialized() {
        let mut r = BinauralRenderer::new(48_000);
        let n = 512;
        let input = vec![0.0f32; n]; // one silent input channel
        let mut extra_pcm = vec![0.0f32; n];
        extra_pcm[0] = 1.0;
        let mut out = vec![0.0f32; n * 2];
        r.render_frame(
            &input,
            1,
            n,
            &dry_params(),
            &[[0.0, 1.0, 0.0]],
            &[ChannelGain::flat(0.0)],
            &[],
            Some(ExtraSource {
                pcm: &extra_pcm,
                position: [1.0, 0.0, 0.0], // hard right
                gain: 1.0,
            }),
            &mut out,
        );
        let (mut el, mut er) = (0.0f32, 0.0f32);
        for s in 0..n {
            el += out[s * 2] * out[s * 2];
            er += out[s * 2 + 1] * out[s * 2 + 1];
        }
        assert!(el + er > 0.0, "the extra source produced no output at all");
        assert!(
            er > el,
            "a hard-right extra source must favour the right ear (L={el} R={er}) \
             — equal ears mean it bypassed the HRIR path"
        );
    }

    /// The cap can end a test mid-block, and then the extra source's PCM is
    /// shorter than the frame. Reported from use: binaural object injection
    /// died after a couple of minutes with something in the log.
    #[test]
    fn a_short_extra_block_does_not_run_off_the_end() {
        let mut r = BinauralRenderer::new(48_000);
        let n = 512;
        let input = vec![0.0f32; n];
        let extra_pcm = vec![0.1f32; 200]; // the cap ran out 200 samples in
        let mut out = vec![0.0f32; n * 2];
        r.render_frame(
            &input,
            1,
            n,
            &dry_params(),
            &[[0.0, 1.0, 0.0]],
            &[ChannelGain::flat(0.0)],
            &[],
            Some(ExtraSource {
                pcm: &extra_pcm,
                position: [1.0, 0.0, 0.0],
                gain: 1.0,
            }),
            &mut out,
        );
    }

    /// The extra source keeps its own DSP state when the input width changes.
    ///
    /// The input width is not a constant: it is 2 while the idle feed fabricates
    /// silence and whatever the programme carries once one starts. A DSP slot
    /// indexed past the input channels therefore moves the moment playback
    /// begins — onto a fresh convolver that has to warm up again, or onto the
    /// state of some channel that used to sit there. Either way the source
    /// stutters, in the middle of the one gesture the test exists to judge.
    ///
    /// Asserted on continuity: a steady input through a settled convolver gives
    /// a steady output, so a drop right after the width change is the warm-up of
    /// a slot that should not have been touched.
    #[test]
    fn the_extra_source_survives_a_change_of_input_width() {
        let mut r = BinauralRenderer::new(48_000);
        let n = 512;
        let extra_pcm = vec![0.5f32; n];
        let steady = |r: &mut BinauralRenderer, channels: usize| -> f32 {
            let input = vec![0.0f32; n * channels];
            let mut out = vec![0.0f32; n * 2];
            r.render_frame(
                &input,
                channels,
                n,
                &dry_params(),
                &vec![[0.0, 1.0, 0.0]; channels],
                &vec![ChannelGain::flat(0.0); channels],
                &vec![ChannelFeed::Spatialized; channels],
                Some(ExtraSource {
                    pcm: &extra_pcm,
                    position: [1.0, 0.0, 0.0],
                    gain: 1.0,
                }),
                &mut out,
            );
            // RMS of the first 32 samples: where a warm-up would show.
            let head: f32 = out[..64].iter().map(|v| v * v).sum::<f32>() / 32.0;
            head.sqrt()
        };

        // Settle at the idle-feed width.
        for _ in 0..4 {
            steady(&mut r, 2);
        }
        let before = steady(&mut r, 2);
        // Playback starts: the programme is wider than the silence was.
        let after = steady(&mut r, 12);
        assert!(before > 0.0, "the extra source produced nothing to compare");
        assert!(
            (after - before).abs() < before * 0.05,
            "the extra source dropped from {before} to {after} when the input \
             width changed — its DSP slot moved with the channel count"
        );
    }

    /// Switching the reflections on after a stretch with them off must read
    /// the audio that just played, not what was in the ring when they were
    /// switched off (the ring used to be dropped and rebuilt — which also
    /// meant an allocation on the audio thread — and now is kept current).
    #[test]
    fn reflections_switched_back_on_read_recent_audio() {
        let mut r = BinauralRenderer::new(48_000);
        let n = 480;
        let room = BinauralReflections {
            enabled: true,
            room_size_m: [4.0, 5.0, 2.7],
            level: 0.5,
            wall_cutoff_hz: reflections::MAX_WALL_CUTOFF_HZ,
        };
        let on = BinauralFrameParams {
            reflections: room.clone(),
            ..dry_params()
        };
        let off = BinauralFrameParams {
            reflections: BinauralReflections {
                enabled: false,
                ..room
            },
            ..dry_params()
        };
        let pos = [[0.0, 1.0, 0.0]];
        let mut out = vec![0.0f32; n * 2];
        let mut render = |r: &mut BinauralRenderer, p: &BinauralFrameParams, x: &[f32]| -> f32 {
            out.iter_mut().for_each(|v| *v = 0.0);
            r.render_frame(
                x,
                1,
                n,
                p,
                &pos,
                &[ChannelGain::flat(1.0)],
                &[],
                None,
                &mut out,
            );
            out[n..].iter().map(|v| v * v).sum::<f32>()
        };
        let noise: Vec<f32> = (0..n)
            .map(|i| ((i * 7919) % 1000) as f32 / 500.0 - 1.0)
            .collect();
        let silence = vec![0.0f32; n];
        // Reflections on with noise, then off with silence for 0.4 s: the
        // ring must now hold silence, not the noise.
        render(&mut r, &on, &noise);
        for _ in 0..40 {
            render(&mut r, &off, &silence);
        }
        // Back on, silent input: the direct path is silent and the ring is
        // silent, so the second half of the block must be (near) silent.
        let back = render(&mut r, &on, &silence);
        assert!(back < 1e-9, "stale ring content replayed: {back}");
    }

    /// The extra source must not disturb the input channels' own rendering: it
    /// takes a DSP slot past the end of them, so channel numbering is untouched.
    #[test]
    fn the_extra_source_leaves_the_channels_alone() {
        let n = 512;
        let mut input = vec![0.0f32; n];
        input[0] = 1.0;
        let pos = [[-1.0, 0.0, 0.0]];

        let mut without = vec![0.0f32; n * 2];
        BinauralRenderer::new(48_000).render_frame(
            &input,
            1,
            n,
            &dry_params(),
            &pos,
            &[ChannelGain::flat(1.0)],
            &[],
            None,
            &mut without,
        );

        let extra_pcm = vec![0.0f32; n]; // silent extra: must change nothing
        let mut with = vec![0.0f32; n * 2];
        BinauralRenderer::new(48_000).render_frame(
            &input,
            1,
            n,
            &dry_params(),
            &pos,
            &[ChannelGain::flat(1.0)],
            &[],
            Some(ExtraSource {
                pcm: &extra_pcm,
                position: [1.0, 0.0, 0.0],
                gain: 1.0,
            }),
            &mut with,
        );

        assert_eq!(
            without, with,
            "adding a silent extra source changed the channel rendering — the \
             slot is not as separate as it looks"
        );
    }

    /// A SOFA file that cannot be loaded must not pretend it was: the status
    /// names the set actually convolved (KEMAR) and says why, while
    /// `rebuild_pending` still clears — the request was served, by the
    /// fallback.
    #[test]
    fn a_failed_sofa_load_reports_the_fallback() {
        let seen: std::sync::Arc<std::sync::Mutex<Vec<HrirStatus>>> = Default::default();
        let sink: HrirStatusSink = {
            let seen = std::sync::Arc::clone(&seen);
            std::sync::Arc::new(move |st| seen.lock().unwrap().push(st))
        };
        let mut r = BinauralRenderer::with_status_sink(
            48_000,
            crate::live_params::DEFAULT_DIFFUSE_FIELD_EQ,
            sink,
        );
        assert_eq!(
            seen.lock().unwrap().last().cloned(),
            Some(HrirStatus::default()),
            "the initial build must report the default set"
        );
        let missing = HrirSource::Sofa("/nonexistent/listener.sofa".into());
        r.ensure_source(&missing, itd::DEFAULT_HEAD_RADIUS_M, false, 0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while r.rebuild_pending() {
            assert!(std::time::Instant::now() < deadline, "rebuild never landed");
            std::thread::sleep(std::time::Duration::from_millis(5));
            r.ensure_source(&missing, itd::DEFAULT_HEAD_RADIUS_M, false, 0);
        }
        let last = seen.lock().unwrap().last().cloned().expect("a status");
        assert_eq!(last.requested, missing);
        assert_eq!(last.effective, HrirSource::SafKemar);
        let err = last.error.expect("the failure must carry a reason");
        assert!(!err.is_empty());
    }

    /// A worker result for a request a synchronous build has since replaced
    /// is dropped, not installed over the grid that build put in place:
    /// nothing would ask for the right grid again.
    #[test]
    fn a_superseded_worker_grid_is_not_installed() {
        // Holds the worker's builds, not those made here.
        let gate = Arc::new(std::sync::Mutex::new(()));
        let sink: HrirStatusSink = {
            let gate = Arc::clone(&gate);
            let here = std::thread::current().id();
            Arc::new(move |_| {
                if std::thread::current().id() != here {
                    drop(gate.lock().unwrap());
                }
            })
        };
        let radius = itd::DEFAULT_HEAD_RADIUS_M;
        let eq = crate::live_params::DEFAULT_DIFFUSE_FIELD_EQ;
        let mut r = BinauralRenderer::with_status_sink(48_000, eq, sink);
        let held = gate.lock().unwrap();
        // Request A on the worker.
        r.ensure_source(&HrirSource::Synthetic, radius, eq, 0);
        assert!(r.rebuild_pending());
        // Request B built here before A lands.
        r.set_synchronous_builds(true);
        r.ensure_source(&HrirSource::default(), radius, !eq, 0);
        r.set_synchronous_builds(false);
        let built = r.hrir_grid_id();
        drop(held);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        while !r.worker.has_landed() {
            assert!(std::time::Instant::now() < deadline, "A never landed");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        r.ensure_source(&HrirSource::default(), radius, !eq, 0);
        assert_eq!(r.hrir_grid_id(), built, "A replaced B");
        assert!(!r.rebuild_pending());
        assert_eq!(r.grid_source(), &HrirSource::default());
    }

    /// The reclaimer stalled: the renderer keeps its grid and holds a change
    /// back, still saying it is pending, while what it retires may not fit,
    /// and takes it up once there is room. The most one call retires - a
    /// grid that landed, installed and then replaced by a synchronous build -
    /// is what [`Retired`] says, and none of it leaks. An offline render does
    /// not wait for room: what the queue cannot take is freed on the spot.
    #[test]
    fn a_stalled_reclaimer_holds_the_grid_until_there_is_room() {
        use crate::stage_worker::{RETIRE_CAPACITY, RETIRE_RESERVE};
        let radius = itd::DEFAULT_HEAD_RADIUS_M;
        let eq = crate::live_params::DEFAULT_DIFFUSE_FIELD_EQ;
        let mut queue = None;
        let mut r = BinauralRenderer::on_worker(48_000, eq, Arc::new(|_| {}), |builder, sink| {
            StageWorker::with_reclaimer(builder, sink, |rx| {
                queue = Some(rx);
                std::thread::current()
            })
        });
        let mut queue = queue.expect("the queue");
        // A grid of the worker's, not taken yet: held, or the call that asks
        // for it could take it.
        let held = r.hold_builds();
        r.ensure_source(&HrirSource::Synthetic, radius, eq, 0);
        drop(held);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        while !r.worker.has_landed() {
            assert!(std::time::Instant::now() < deadline, "never landed");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        while queue.try_recv().is_some() {}
        while r.worker.has_room() {
            r.worker.retire(Retired::Source(HrirSource::SafKemar));
        }
        let file = HrirSource::Sofa("/nonexistent/listener.sofa".into());
        let (generation, grid) = (r.hrir_generation, r.hrir_grid_id());
        for _ in 0..200 {
            r.ensure_source(&file, radius, eq, 0);
        }
        assert_eq!((r.hrir_generation, r.hrir_grid_id()), (generation, grid));
        assert!(r.rebuild_pending());
        // Back to what the renderer plays: only what it had asked for before
        // the change is still on its way.
        r.ensure_source(&HrirSource::Synthetic, radius, eq, 0);
        assert!(!r.held_back);
        r.set_synchronous_builds(true);
        // Exactly the reserve is free.
        drop(queue.try_recv());
        assert!(r.worker.has_room());
        r.ensure_source(&file, radius, eq, 0);
        assert_eq!(r.hrir_generation, generation.wrapping_add(2));
        assert_eq!(r.grid_source(), &file);
        assert!(!r.rebuild_pending());
        assert_eq!(r.worker.leaked(), 0);
        let queued = std::iter::from_fn(|| queue.try_recv()).count();
        assert_eq!(queued - (RETIRE_CAPACITY - RETIRE_RESERVE), 3);

        for _ in 0..RETIRE_CAPACITY {
            r.worker.retire(Retired::Source(HrirSource::SafKemar));
        }
        r.ensure_source(&HrirSource::SafKemar, radius, eq, 0);
        assert_eq!(r.grid_source(), &HrirSource::SafKemar);
        assert!(!r.rebuild_pending());
        assert_eq!(r.worker.leaked(), 0);

        // Nothing on its way, the queue still full: a change held back is
        // pending all the same, and no longer is once taken back.
        r.set_synchronous_builds(false);
        r.ensure_source(&HrirSource::Synthetic, radius, eq, 0);
        assert!(r.rebuild_pending());
        r.ensure_source(&HrirSource::SafKemar, radius, eq, 0);
        assert!(!r.rebuild_pending());
        assert_eq!(r.grid_source(), &HrirSource::SafKemar);
    }

    /// More changes than the worker's queue holds while it is busy: the one
    /// it refuses stays pending, is asked again on the following calls, and
    /// is the one that ends up live.
    #[test]
    fn a_change_the_full_request_queue_refuses_is_asked_again() {
        use crate::stage_worker::REQUEST_CAPACITY as QUEUED;
        use std::sync::atomic::Ordering;
        let gate = Arc::new(std::sync::Mutex::new(()));
        let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sink: HrirStatusSink = {
            let (gate, reached) = (Arc::clone(&gate), Arc::clone(&reached));
            Arc::new(move |_| {
                reached.store(true, Ordering::Release);
                drop(gate.lock().unwrap());
            })
        };
        let eq = crate::live_params::DEFAULT_DIFFUSE_FIELD_EQ;
        let mut r = BinauralRenderer::with_status_sink(48_000, eq, sink);
        // The first grid, built here, went through the gate as well.
        reached.store(false, Ordering::Relaxed);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        let held = gate.lock().unwrap();
        r.ensure_source(&HrirSource::Synthetic, 0.07, eq, 0);
        // Until its first build is at the gate the worker empties the queue,
        // as fast as it fills if need be; from here on, no more.
        while !reached.load(Ordering::Acquire) {
            assert!(std::time::Instant::now() < deadline, "never held up");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let mut radius = 0.07;
        for change in 0..=QUEUED {
            assert!(!r.request_due, "refused after {change}");
            // Never the radius of the change before.
            radius = 0.071 + 0.001 * (change % 50) as f32;
            r.ensure_source(&HrirSource::Synthetic, radius, eq, 0);
        }
        assert!(r.request_due, "the queue is full");
        assert!(r.rebuild_pending());
        drop(held);
        while r.rebuild_pending() {
            assert!(std::time::Instant::now() < deadline, "rebuild never landed");
            std::thread::sleep(std::time::Duration::from_millis(5));
            r.ensure_source(&HrirSource::Synthetic, radius, eq, 0);
        }
        assert!(!r.request_due);
        assert_eq!(r.hrir.head_radius_mm, head_radius_key(radius));
    }

    /// With synchronous builds (offline renders) the requested grid is built
    /// inside `ensure_source` and swapped in before it returns, its status
    /// reported on the way: nothing is left for a later frame to pick up.
    #[test]
    fn synchronous_builds_swap_the_grid_on_the_requesting_call() {
        let seen: std::sync::Arc<std::sync::Mutex<Vec<HrirStatus>>> = Default::default();
        let sink: HrirStatusSink = {
            let seen = std::sync::Arc::clone(&seen);
            std::sync::Arc::new(move |st| seen.lock().unwrap().push(st))
        };
        let mut r = BinauralRenderer::with_status_sink(
            48_000,
            crate::live_params::DEFAULT_DIFFUSE_FIELD_EQ,
            sink,
        );
        r.set_synchronous_builds(true);
        let g0 = r.hrir_grid_id();
        let generation = r.hrir_generation;
        r.ensure_source(&HrirSource::Synthetic, itd::DEFAULT_HEAD_RADIUS_M, false, 0);
        assert!(!r.rebuild_pending());
        assert_ne!(r.hrir_grid_id(), g0, "the new grid is the live one");
        assert_eq!(r.hrir_generation, generation.wrapping_add(1));
        assert_eq!(
            seen.lock().unwrap().last().map(|s| s.effective.clone()),
            Some(HrirSource::Synthetic)
        );
        // Steady state: no rebuild, no swap.
        let g1 = r.hrir_grid_id();
        r.ensure_source(&HrirSource::Synthetic, itd::DEFAULT_HEAD_RADIUS_M, false, 0);
        assert_eq!(r.hrir_grid_id(), g1);
        // Every build input is covered: head radius and equalisation too.
        r.ensure_source(&HrirSource::Synthetic, 0.1, true, 0);
        assert!(!r.rebuild_pending());
        assert_ne!(r.hrir_grid_id(), g1);
    }

    /// A move of the sources' file generation (the file was replaced under
    /// its name) rebuilds a SOFA grid, which reads that file, and leaves
    /// any other source alone.
    #[test]
    fn a_replaced_file_rebuilds_a_sofa_grid_only() {
        let mut r = BinauralRenderer::new(48_000);
        r.set_synchronous_builds(true);
        let sofa = HrirSource::Sofa("/nonexistent/room.sofa".into());
        r.ensure_source(&sofa, itd::DEFAULT_HEAD_RADIUS_M, false, 0);
        let g0 = r.hrir_grid_id();
        r.ensure_source(&sofa, itd::DEFAULT_HEAD_RADIUS_M, false, 0);
        assert_eq!(r.hrir_grid_id(), g0, "steady state");
        r.ensure_source(&sofa, itd::DEFAULT_HEAD_RADIUS_M, false, 1);
        assert_ne!(r.hrir_grid_id(), g0, "the file is read again");
        r.ensure_source(&HrirSource::SafKemar, itd::DEFAULT_HEAD_RADIUS_M, false, 1);
        let g1 = r.hrir_grid_id();
        r.ensure_source(&HrirSource::SafKemar, itd::DEFAULT_HEAD_RADIUS_M, false, 2);
        assert_eq!(r.hrir_grid_id(), g1, "no file to read");

        // On the worker: pending until the grid read anew is the live one.
        let mut r = BinauralRenderer::new(48_000);
        r.set_synchronous_builds(true);
        r.ensure_source(&sofa, itd::DEFAULT_HEAD_RADIUS_M, false, 0);
        r.set_synchronous_builds(false);
        let g0 = r.hrir_grid_id();
        let held = r.hold_builds();
        r.ensure_source(&sofa, itd::DEFAULT_HEAD_RADIUS_M, false, 1);
        assert!(r.rebuild_pending(), "the old grid is still live");
        drop(held);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while r.rebuild_pending() {
            assert!(std::time::Instant::now() < deadline, "rebuild never landed");
            std::thread::sleep(std::time::Duration::from_millis(5));
            r.ensure_source(&sofa, itd::DEFAULT_HEAD_RADIUS_M, false, 1);
        }
        assert_ne!(r.hrir_grid_id(), g0, "the grid read anew is live");
    }

    /// A head-radius change rebuilds a parametric grid (its shelf corner
    /// depends on it) and leaves a measured one alone (it was measured on
    /// its own head).
    #[test]
    fn head_radius_rebuilds_parametric_grids_only() {
        let mut r = BinauralRenderer::new(48_000);
        let g0 = r.hrir_grid_id();
        // Measured (default KEMAR): a radius change is not a rebuild.
        let eq = crate::live_params::DEFAULT_DIFFUSE_FIELD_EQ;
        r.ensure_source(&HrirSource::SafKemar, 0.10, eq, 0);
        assert!(
            !r.rebuild_pending(),
            "KEMAR must not rebuild on a radius change"
        );
        assert_eq!(r.hrir_grid_id(), g0);
        // Parametric: it is.
        let settle = |r: &mut BinauralRenderer, radius: f32| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            r.ensure_source(&HrirSource::Synthetic, radius, eq, 0);
            while r.rebuild_pending() {
                assert!(std::time::Instant::now() < deadline, "rebuild never landed");
                std::thread::sleep(std::time::Duration::from_millis(5));
                r.ensure_source(&HrirSource::Synthetic, radius, eq, 0);
            }
            r.hrir_grid_id()
        };
        let g_small = settle(&mut r, 0.07);
        assert_ne!(g_small, g0);
        let g_same = settle(&mut r, 0.0703); // same millimetre: no rebuild
        assert_eq!(g_same, g_small);
        let g_large = settle(&mut r, 0.10);
        assert_ne!(g_large, g_small);
    }

    /// A source switch must not stall rendering: while the new grid is being
    /// built the request returns and frames use the old one (and produce
    /// audio), and once it is built it lands (issue #153). The build is held
    /// here, so neither depends on how fast the worker is.
    #[test]
    fn hrir_source_switch_lands_asynchronously_without_blocking_render() {
        let mut r = BinauralRenderer::new(48_000);
        // Longer than the latency: a frame carries its own impulse's sound.
        let n = 512;
        let mut input = vec![0.0f32; n];
        input[0] = 1.0;
        let pos = [[0.5, 1.0, 0.0]];
        let render = |r: &mut BinauralRenderer| -> f32 {
            let mut out = vec![0.0f32; n * 2];
            r.render_frame(
                &input,
                1,
                n,
                &dry_params(),
                &pos,
                &[ChannelGain::flat(1.0)],
                &[],
                None,
                &mut out,
            );
            out.iter().map(|x| x * x).sum()
        };

        let initial_grid = r.hrir_grid_id();
        let held = r.hold_builds();
        for _ in 0..3 {
            r.ensure_source(&HrirSource::Synthetic, itd::DEFAULT_HEAD_RADIUS_M, false, 0);
            assert_eq!(r.hrir_grid_id(), initial_grid, "swap must be asynchronous");
            assert!(r.rebuild_pending());
            assert!(render(&mut r) > 1e-9, "render stalled during rebuild");
        }
        drop(held);

        // The new grid must land within a bounded delay.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while r.hrir_grid_id() == initial_grid {
            assert!(
                std::time::Instant::now() < deadline,
                "rebuilt grid never arrived"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
            r.ensure_source(&HrirSource::Synthetic, itd::DEFAULT_HEAD_RADIUS_M, false, 0);
        }
        assert!(render(&mut r) > 1e-9, "render broken after grid swap");
    }

    #[test]
    fn left_source_is_louder_in_left_channel() {
        let (el, er) = render_single([-1.0, 0.0, 0.0]); // full left
        assert!(el > er, "L={el} R={er}");
    }

    #[test]
    fn front_source_is_balanced() {
        let (el, er) = render_single([0.0, 1.0, 0.0]); // front
        let ratio = el / er;
        assert!((0.5..2.0).contains(&ratio), "L={el} R={er}");
    }

    #[test]
    fn reflections_add_delayed_energy() {
        // Impulse at 2 m in a 4 m room: the side/ceiling images detour ~2.5 m
        // (~343 samples at 48 kHz) and the rear wall ~4 m (~553 samples), all
        // far past the 128-tap HRIR tail (~160 samples incl. ITD). With
        // reflections ON there must be energy out there; with them OFF, silence.
        let n = 4_096;
        let mut input = vec![0.0f32; n];
        input[0] = 1.0;
        let pos = [[0.0, 2.0, 0.0]];
        let tail = |out: &[f32]| -> f32 {
            let late = &out[(lfe_wait() + 250) * 2..];
            late.iter().map(|x| x * x).sum::<f32>()
        };

        let mut dry = vec![0.0f32; n * 2];
        let mut r = BinauralRenderer::new(48_000);
        r.render_frame(
            &input,
            1,
            n,
            &dry_params(),
            &pos,
            &[ChannelGain::flat(1.0)],
            &[],
            None,
            &mut dry,
        );

        let wet_params = BinauralFrameParams {
            reflections: BinauralReflections {
                enabled: true,
                room_size_m: [4.0, 4.0, 4.0],
                level: 0.5,
                wall_cutoff_hz: reflections::MAX_WALL_CUTOFF_HZ,
            },
            ..dry_params()
        };
        let mut wet = vec![0.0f32; n * 2];
        let mut r = BinauralRenderer::new(48_000);
        r.render_frame(
            &input,
            1,
            n,
            &wet_params,
            &pos,
            &[ChannelGain::flat(1.0)],
            &[],
            None,
            &mut wet,
        );

        assert!(tail(&dry) < 1e-9, "dry render must have no late energy");
        assert!(
            tail(&wet) > 1e-6,
            "reflections produced no late energy: {}",
            tail(&wet)
        );
    }

    /// The reflections leave the bass to the direct sound (#891): summed
    /// with it they were a comb whose first notches fell in the bass, 11 dB
    /// down at 63 Hz in the default room. Up to 80 Hz, an octave under
    /// [`reflections::HIGHPASS_HZ`], the render with reflections now stays
    /// within 1.5 dB of the dry one at either ear, in every direction; above
    /// the corner they are still there.
    #[test]
    fn reflections_leave_the_bass_to_the_direct_sound() {
        const BLOCK: usize = 512;
        const WARM: usize = 40;
        const LEN: usize = 16_384;
        let fs = 48_000.0;
        let response = |pos: [f64; 3], params: &BinauralFrameParams| -> [Vec<f32>; 2] {
            let mut r = BinauralRenderer::new(48_000);
            let mut ears = [Vec::new(), Vec::new()];
            let mut input = vec![0.0f32; BLOCK];
            let mut out = vec![0.0f32; BLOCK * 2];
            for block in 0..WARM + LEN / BLOCK {
                input.fill(0.0);
                if block == WARM {
                    input[0] = 1.0;
                }
                out.fill(0.0);
                r.render_frame(
                    &input,
                    1,
                    BLOCK,
                    params,
                    &[pos],
                    &[ChannelGain::flat(1.0)],
                    &[],
                    None,
                    &mut out,
                );
                if block >= WARM {
                    for pair in out.as_chunks::<2>().0 {
                        ears[0].push(pair[0]);
                        ears[1].push(pair[1]);
                    }
                }
            }
            ears
        };
        let magnitude_db = |x: &[f32], f: f64| {
            let (mut c, mut s) = (0.0f64, 0.0f64);
            for (i, &v) in x.iter().enumerate() {
                let ph = std::f64::consts::TAU * f * i as f64 / fs;
                c += v as f64 * ph.cos();
                s += v as f64 * ph.sin();
            }
            10.0 * (c * c + s * s).log10()
        };
        let band_db = |x: &[f32], lo: f64, hi: f64| {
            let n = 32;
            let sum: f64 = (0..n)
                .map(|k| lo * (hi / lo).powf(k as f64 / (n - 1) as f64))
                .map(|f| 10f64.powf(magnitude_db(x, f) / 10.0))
                .sum();
            10.0 * (sum / n as f64).log10()
        };
        let wet_params = BinauralFrameParams {
            reflections: BinauralReflections {
                enabled: true,
                ..Default::default()
            },
            ..dry_params()
        };
        for pos in [
            [0.0, 1.0, 0.0],
            [-1.0, 0.0, 0.0],
            [0.0, -1.0, 0.0],
            [0.7, 0.7, 0.0],
            [0.0, 1.0, 1.0],
        ] {
            let dry = response(pos, &dry_params());
            let wet = response(pos, &wet_params);
            for ear in 0..2 {
                for f in [30.0, 40.0, 50.0, 63.0, 80.0] {
                    let diff = magnitude_db(&wet[ear], f) - magnitude_db(&dry[ear], f);
                    assert!(
                        diff.abs() < 1.5,
                        "{pos:?} ear {ear} at {f} Hz: reflections move the bass by {diff:.2} dB"
                    );
                }
                // The reflections alone, against the direct sound, above
                // the corner: still there.
                let refl: Vec<f32> = wet[ear].iter().zip(&dry[ear]).map(|(w, d)| w - d).collect();
                let level = band_db(&refl, 1_000.0, 4_000.0) - band_db(&dry[ear], 1_000.0, 4_000.0);
                assert!(
                    level > -25.0,
                    "{pos:?} ear {ear}: reflections at {level:.2} dB re the direct sound at 1-4 kHz"
                );
            }
        }
    }

    /// The dry direct feed (a "fixed bed" speaker) is delayed like every
    /// spatialized channel: its impulse and the same impulse straight ahead
    /// (zero ITD) come out on the same sample, the one the reported latency
    /// names, which is the delay of the LFE's low-pass; the LFE starts that
    /// low-pass at once. Also when the frame is shorter than either delay.
    /// Before, the LFE started its low-pass with the others' impulse, and
    /// its bass came out behind theirs by all of that delay.
    #[test]
    fn the_direct_feeds_land_with_the_spatialized_channels() {
        let n = 256;
        let latency = lfe::delay_samples(48_000);
        assert_eq!(BinauralRenderer::new(48_000).latency_samples(), latency);
        // Channel 0 straight ahead, 1 the LFE, 2 dry; an impulse on each.
        let mut input = vec![0.0f32; n * 3];
        input[..3].fill(1.0);
        let pos = [[0.0, 1.0, 0.0]; 3];
        let feeds = [ChannelFeed::Spatialized, ChannelFeed::Lfe, ChannelFeed::Dry];
        let render = |heard: usize, block: usize| -> Vec<f32> {
            let gains: [ChannelGain; 3] =
                std::array::from_fn(|c| ChannelGain::flat(if c == heard { 1.0 } else { 0.0 }));
            let mut r = BinauralRenderer::new(48_000);
            let mut out = vec![0.0f32; n * 2];
            for start in (0..n).step_by(block) {
                let len = block.min(n - start);
                r.render_frame(
                    &input[start * 3..(start + len) * 3],
                    3,
                    len,
                    &dry_params(),
                    &pos,
                    &gains,
                    &feeds,
                    None,
                    &mut out[start * 2..(start + len) * 2],
                );
            }
            out
        };
        let onset = |out: &[f32]| out.iter().position(|v| v.abs() > 1e-6).map(|i| i / 2);
        let feed = lfe_impulse_feed(&BinauralRenderer::new(48_000), n);
        for block in [n, 3] {
            let spatial = render(0, block);
            assert_eq!(onset(&spatial), Some(latency), "spatial, block {block}");
            for (t, f) in render(1, block).as_chunks::<2>().0.iter().enumerate() {
                assert_eq!(*f, [feed[t]; 2], "LFE, block {block}, sample {t}");
            }
            for (t, f) in render(2, block).as_chunks::<2>().0.iter().enumerate() {
                let want = if t == latency { DIRECT_EAR_GAIN } else { 0.0 };
                assert_eq!(*f, [want; 2], "dry, block {block}, sample {t}");
            }
        }
    }

    /// A channel that leaves the dry direct feed, for a place or for the
    /// LFE's, plays out what its lookahead ring holds on schedule, and does
    /// not replay it when it comes back: dry with an impulse on the last
    /// sample, the other feed on silence, dry on silence. Before, the ring
    /// froze while spatialized and the impulse came out again in the third
    /// block. And back: the spatialized tail is dropped when the channel
    /// goes direct, not replayed when it returns.
    #[test]
    fn leaving_direct_routing_drains_the_lookahead() {
        let n = 256;
        let mut r = BinauralRenderer::new(48_000);
        let latency = r.latency_samples();
        assert!(latency < n, "the impulse is due in the second block");
        let pos = [[0.0, 1.0, 0.0]];
        let gains = [ChannelGain::flat(1.0)];
        let mut block = |input: &[f32], feed: ChannelFeed| -> Vec<f32> {
            let mut out = vec![0.0f32; n * 2];
            r.render_frame(
                input,
                1,
                n,
                &dry_params(),
                &pos,
                &gains,
                &[feed],
                None,
                &mut out,
            );
            out
        };
        let mut impulse = vec![0.0f32; n];
        impulse[n - 1] = 1.0;
        let silence = vec![0.0f32; n];
        for next in [ChannelFeed::Spatialized, ChannelFeed::Lfe] {
            let first = block(&impulse, ChannelFeed::Dry);
            let second = block(&silence, next);
            let third = block(&silence, ChannelFeed::Dry);
            assert!(first.iter().all(|&v| v == 0.0), "first: {first:?}");
            // Due `latency` samples after the last frame of the first block.
            let at = (latency - 1) * 2;
            assert_eq!(second[at..at + 2], [DIRECT_EAR_GAIN; 2], "{next:?}");
            let rest = second.iter().map(|v| v.abs()).sum::<f32>() - 2.0 * DIRECT_EAR_GAIN;
            assert!(rest.abs() < 1e-6, "second, {next:?}: {rest}");
            assert!(
                third.iter().all(|&v| v == 0.0),
                "replayed after {next:?}: {third:?}"
            );
        }

        // The reverse: spatialized with an impulse on the last sample, direct
        // on silence, spatialized on silence. The spatial tail is dropped at
        // the switch, not frozen and replayed when the channel comes back.
        for direct in [ChannelFeed::Dry, ChannelFeed::Lfe] {
            let first = block(&impulse, ChannelFeed::Spatialized);
            let second = block(&silence, direct);
            let third = block(&silence, ChannelFeed::Spatialized);
            assert!(first.iter().all(|&v| v == 0.0), "first: {first:?}");
            assert!(second.iter().all(|&v| v == 0.0), "second: {second:?}");
            assert!(
                third.iter().all(|&v| v == 0.0),
                "replayed after {direct:?}: {third:?}"
            );
        }

        // And the LFE's low-pass: what it held when the channel was placed is
        // not played when the channel is the LFE's again.
        block(&impulse, ChannelFeed::Lfe);
        block(&silence, ChannelFeed::Spatialized);
        let third = block(&silence, ChannelFeed::Lfe);
        assert!(third.iter().all(|&v| v == 0.0), "low-pass: {third:?}");
    }

    /// A muted channel that switches back to the dry direct feed before its
    /// lookahead ring has drained still plays the rest out on schedule: dry
    /// with an impulse on the last sample, a few muted samples of another
    /// feed, then muted dry, then dry at unity on silence. Before, entering
    /// direct routing reset the drain counter, the muted channel was skipped
    /// with the impulse still in the ring, and it came out on unmute — a
    /// block late.
    #[test]
    fn switching_back_mid_drain_keeps_the_direct_schedule() {
        let n = 256;
        let others = [ChannelFeed::Spatialized, ChannelFeed::Lfe];
        for (other, other_len) in others
            .into_iter()
            .flat_map(|f| (1..itd_delay::LOOKAHEAD).map(move |len| (f, len)))
        {
            let mut r = BinauralRenderer::new(48_000);
            let latency = r.latency_samples();
            let pos = [[0.0, 1.0, 0.0]];
            let mut out = Vec::new();
            let mut block = |input: &[f32], feed: ChannelFeed, gain: f32| {
                let mut o = vec![0.0f32; input.len() * 2];
                r.render_frame(
                    input,
                    1,
                    input.len(),
                    &dry_params(),
                    &pos,
                    &[ChannelGain::flat(gain)],
                    &[feed],
                    None,
                    &mut o,
                );
                out.extend_from_slice(&o);
            };
            let mut impulse = vec![0.0f32; n];
            impulse[n - 1] = 1.0;
            block(&impulse, ChannelFeed::Dry, 1.0);
            block(&vec![0.0; other_len], other, 0.0);
            block(&[0.0], ChannelFeed::Dry, 0.0);
            block(&vec![0.0; n], ChannelFeed::Dry, 0.0);
            block(&vec![0.0; n], ChannelFeed::Dry, 1.0);
            let at = (n - 1 + latency) * 2;
            let after = format!("after {other_len} {other:?}");
            assert_eq!(out[at..at + 2], [DIRECT_EAR_GAIN; 2], "{after}");
            let rest = out.iter().map(|v| v.abs()).sum::<f32>() - 2.0 * DIRECT_EAR_GAIN;
            assert!(rest.abs() < 1e-6, "{after}: replayed {rest}");
        }
    }

    /// A source outside the room must not get a reflection on top of its
    /// direct sound: the first samples of the render carry the direct HRIR
    /// only, exactly as for the same source with reflections off, and the
    /// wall copies land later. The room grows with the scene (see
    /// `room_containing_scene`), so a source only gets outside past the
    /// 20 m cap: unit scale 12 puts it 12 m out in a room capped at 10 m
    /// of half-extent.
    #[test]
    fn reflections_of_an_outside_source_do_not_coincide_with_the_direct() {
        let n = 2_048;
        let mut input = vec![0.0f32; n];
        input[0] = 1.0;
        let pos = [[1.0, 0.0, 0.0]]; // 12 m to the right at unit scale 12
        let render = |enabled: bool| -> Vec<f32> {
            let params = BinauralFrameParams {
                unit_scale_m: 12.0,
                reflections: BinauralReflections {
                    enabled,
                    room_size_m: [4.0, 5.0, 2.7],
                    level: 0.5,
                    wall_cutoff_hz: reflections::MAX_WALL_CUTOFF_HZ,
                },
                ..dry_params()
            };
            let mut out = vec![0.0f32; n * 2];
            let mut r = BinauralRenderer::new(48_000);
            r.render_frame(
                &input,
                1,
                n,
                &params,
                &pos,
                &[ChannelGain::flat(1.0)],
                &[],
                None,
                &mut out,
            );
            out
        };
        let (dry, wet) = (render(false), render(true));
        // The near wall's image sits 2·margin = 0.1 m beyond the clamped
        // source: 14 samples at 48 kHz. Before that, wet == dry.
        let head = 10 * 2;
        let diff: f32 = dry[..head]
            .iter()
            .zip(&wet[..head])
            .map(|(a, b)| (a - b).abs())
            .sum();
        assert!(
            diff < 1e-6,
            "a reflection coincides with the direct sound: {diff}"
        );
        let later: f32 = wet[head..]
            .iter()
            .zip(&dry[head..])
            .map(|(a, b)| (a - b) * (a - b))
            .sum();
        assert!(later > 1e-6, "no reflections at all: {later}");
    }

    /// The room grows to contain the scene: at unit scale 3 in the default
    /// 4 × 5 × 2.7 m room a source at the ADM boundary (3 m above the ears)
    /// used to be pulled back to the ceiling, with the ceiling's image 0.1 m
    /// behind it. Now the room grows until the ceiling — the wall that
    /// binds, the ears staying 1.2 m above the floor — is 0.35 m over the
    /// cube, and the nearest image trails the direct sound by 0.7 m — 98
    /// samples at 48 kHz — with nothing before it.
    #[test]
    fn room_grows_to_contain_the_scene() {
        let n = 2_048;
        let mut input = vec![0.0f32; n];
        input[0] = 1.0;
        let pos = [[0.0, 0.0, 1.0]];
        let render = |enabled: bool| -> Vec<f32> {
            let params = BinauralFrameParams {
                unit_scale_m: 3.0,
                reflections: BinauralReflections {
                    enabled,
                    room_size_m: [4.0, 5.0, 2.7],
                    level: 0.5,
                    wall_cutoff_hz: reflections::MAX_WALL_CUTOFF_HZ,
                },
                ..dry_params()
            };
            let mut out = vec![0.0f32; n * 2];
            let mut r = BinauralRenderer::new(48_000);
            r.render_frame(
                &input,
                1,
                n,
                &params,
                &pos,
                &[ChannelGain::flat(1.0)],
                &[],
                None,
                &mut out,
            );
            out
        };
        let (dry, wet) = (render(false), render(true));
        let first_diff = wet
            .chunks_exact(2)
            .zip(dry.chunks_exact(2))
            .position(|(w, d)| (w[0] - d[0]).abs() > 1e-6 || (w[1] - d[1]).abs() > 1e-6)
            .expect("no reflections at all");
        // 0.7 m of extra path = 98 samples, minus the smoothing of the
        // tap gain ramping up over the first block, behind the direct
        // sound, which lands with the LFE's low-pass.
        let la = lfe::delay_samples(48_000);
        assert!(
            (80 + la..=100 + la).contains(&first_diff),
            "nearest reflection lands at sample {first_diff}, expected ≈ {} (0.7 m)",
            98 + la
        );
    }

    /// Samples the wait for the LFE puts in front of a 48 kHz render: the
    /// timings the tests measure are those of what comes after it.
    fn lfe_wait() -> usize {
        lfe::delay_samples(48_000) - itd_delay::LOOKAHEAD
    }

    /// Energy of an impulse render split at `split` samples: the direct
    /// HRIR (and, for the second half, whatever arrives later).
    fn head_tail_energy(out: &[f32], split: usize) -> (f32, f32) {
        let head: f32 = out[..split * 2].iter().map(|x| x * x).sum();
        let tail: f32 = out[split * 2..].iter().map(|x| x * x).sum();
        (head, tail)
    }

    /// The early reflections must get *louder relative to the direct sound*
    /// as the source recedes — that is the distance cue they exist for.
    /// Source straight ahead at 1 m then 2.4 m in the default room: before
    /// the fix the ratio fell from −18.3 dB to −19.4 dB; the physics (direct
    /// in 1/d) says −18.3 → −11.8 dB.
    #[test]
    fn reflection_to_direct_ratio_rises_with_distance() {
        let n = 4_096;
        let mut input = vec![0.0f32; n];
        input[0] = 1.0;
        let ratio = |dist: f64| -> f32 {
            let params = BinauralFrameParams {
                reflections: BinauralReflections {
                    enabled: true,
                    room_size_m: [4.0, 5.0, 2.7],
                    level: 0.5,
                    wall_cutoff_hz: reflections::MAX_WALL_CUTOFF_HZ,
                },
                ..dry_params()
            };
            let mut out = vec![0.0f32; n * 2];
            let mut r = BinauralRenderer::new(48_000);
            r.render_frame(
                &input,
                1,
                n,
                &params,
                &[[0.0, dist, 0.0]],
                &[ChannelGain::flat(1.0)],
                &[],
                None,
                &mut out,
            );
            // The nearest image (front wall) of the 2.4 m source is 0.2 m
            // beyond it: 28 samples. Split after the direct HRIR but before
            // that: 20 samples — the direct kernel's head holds its energy.
            let (direct, refl) = head_tail_energy(&out, lfe_wait() + 20);
            refl / direct
        };
        let (near, far) = (ratio(1.0), ratio(2.4));
        assert!(
            far > near * 2.0,
            "reflections did not rise with distance: 1 m {near:.4} vs 2.4 m {far:.4}"
        );
    }

    /// Likewise the reverb send: three times the distance, three times the
    /// send (nine times the tail energy), where it used to gain 30 %.
    #[test]
    fn reverb_send_grows_with_distance() {
        let n = 24_000;
        let mut input = vec![0.0f32; n];
        input[0] = 1.0;
        let tail = |dist: f64| -> f32 {
            let params = BinauralFrameParams {
                reverb: BinauralReverb {
                    enabled: true,
                    level: 0.3,
                    rt60_s: 0.4,
                    predelay_ms: 20.0,
                    ..BinauralReverb::default()
                },
                ..dry_params()
            };
            let mut out = vec![0.0f32; n * 2];
            let mut r = BinauralRenderer::new(48_000);
            r.render_frame(
                &input,
                1,
                n,
                &params,
                &[[0.0, dist, 0.0]],
                &[ChannelGain::flat(1.0)],
                &[],
                None,
                &mut out,
            );
            head_tail_energy(&out, 4_000).1
        };
        let (near, far) = (tail(1.0), tail(3.0));
        assert!(
            far > near * 4.0 && far < near * 20.0,
            "reverb send off the 1/d law: 1 m {near:.3e} vs 3 m {far:.3e}"
        );
    }

    /// Positions on the room cube's surface are equidistant to the distance
    /// cues (#753): on a 7.1.4 cube the centre (a face centre), a front wide
    /// (a horizontal corner) and a top corner got reverb sends of 0.67, 0.94
    /// and 1.15 from their Euclidean radii — about 5 dB of spread between
    /// speakers a room puts at one distance.
    #[test]
    fn the_cube_surface_is_equidistant_to_the_reverb() {
        assert_eq!(CueDistance::Cube.of([0.0, 1.0, 0.0]), 1.0);
        assert_eq!(CueDistance::Cube.of([1.0, 1.0, 0.0]), 1.0);
        assert_eq!(CueDistance::Cube.of([-1.0, -1.0, 1.0]), 1.0);
        assert_eq!(CueDistance::Cube.of([0.0, 0.5, 0.25]), 0.5);
        assert_eq!(CueDistance::Cube.of([0.0, 2.0, 0.0]), 2.0);

        let n = 24_000;
        let mut input = vec![0.0f32; n];
        input[0] = 1.0;
        let tail = |pos: [f64; 3]| -> f32 {
            let params = BinauralFrameParams {
                reverb: BinauralReverb {
                    enabled: true,
                    level: 0.3,
                    rt60_s: 0.4,
                    predelay_ms: 20.0,
                    ..BinauralReverb::default()
                },
                ..dry_params()
            };
            let mut out = vec![0.0f32; n * 2];
            let mut r = BinauralRenderer::new(48_000);
            r.render_frame(
                &input,
                1,
                n,
                &params,
                &[pos],
                &[ChannelGain::flat(1.0)],
                &[],
                None,
                &mut out,
            );
            head_tail_energy(&out, lfe_wait() + 4_000).1
        };
        let centre = tail([0.0, 1.0, 0.0]);
        let ratios: Vec<f32> = [[1.0, 1.0, 0.0], [-1.0, -1.0, 0.0], [1.0, 1.0, 1.0]]
            .into_iter()
            .map(|corner| tail(corner) / centre)
            .collect();
        // Same send. What is left is the left/right panning of the send into
        // the two reverb buses, which are not exactly alike: a few per cent,
        // against 2.0 and 3.0 (horizontal and top corners) by the Euclidean
        // law this replaces.
        assert!(
            ratios.iter().all(|r| (r - 1.0).abs() < 0.1),
            "corner/centre tail energy ratios {ratios:?}"
        );
    }

    /// A reflection arrives at the two ears with the interaural delay of its
    /// own direction. Source at (0.9, 0.3, 0) in the default room, ears
    /// 1.2 m above the floor: the first image to land is the floor's (image
    /// at z = −2.4, 1.63 m beyond the source: 228 samples), whose lateral
    /// sine is 0.9 / 2.58 = 0.35, i.e. an ITD of 0.18 ms ≈ 9 samples with
    /// the left ear the far one. Before, both ears received it at the same
    /// instant.
    #[test]
    fn reflections_carry_their_own_itd() {
        let n = 1_024;
        let mut input = vec![0.0f32; n];
        input[0] = 1.0;
        let pos = [[0.9, 0.3, 0.0]];
        let render = |enabled: bool| -> Vec<f32> {
            let params = BinauralFrameParams {
                reflections: BinauralReflections {
                    enabled,
                    room_size_m: [4.0, 5.0, 2.7],
                    level: 0.5,
                    wall_cutoff_hz: reflections::MAX_WALL_CUTOFF_HZ,
                },
                ..dry_params()
            };
            let mut out = vec![0.0f32; n * 2];
            let mut r = BinauralRenderer::new(48_000);
            r.render_frame(
                &input,
                1,
                n,
                &params,
                &pos,
                &[ChannelGain::flat(1.0)],
                &[],
                None,
                &mut out,
            );
            out
        };
        let (dry, wet) = (render(false), render(true));
        // First sample where the wet render departs from the dry one, per ear.
        let onset = |ear: usize| -> usize {
            (0..n)
                .find(|&s| (wet[s * 2 + ear] - dry[s * 2 + ear]).abs() > 1e-5)
                .expect("no reflection energy at all")
        };
        let (l, r) = (onset(0) - lfe_wait(), onset(1) - lfe_wait());
        assert!((210..250).contains(&r), "right-ear first reflection at {r}");
        let itd = l as i64 - r as i64;
        assert!(
            (6..=12).contains(&itd),
            "left minus right onset {itd} samples, expected ≈ 9 (L={l}, R={r})"
        );
    }

    /// The wall cutoff dulls the reflections and leaves the direct sound
    /// alone: with a Nyquist-rate input, the reflections' own energy (wet
    /// minus dry) falls with the cutoff while the dry render does not move.
    #[test]
    fn wall_cutoff_dulls_reflections_not_the_direct_sound() {
        let n = 2_048;
        let input: Vec<f32> = (0..n)
            .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
            .collect();
        let render = |enabled: bool, wall_cutoff_hz: f32| -> Vec<f32> {
            let params = BinauralFrameParams {
                reflections: BinauralReflections {
                    enabled,
                    room_size_m: [4.0, 5.0, 2.7],
                    level: 0.5,
                    wall_cutoff_hz,
                },
                ..dry_params()
            };
            let mut out = vec![0.0f32; n * 2];
            let mut r = BinauralRenderer::new(48_000);
            r.render_frame(
                &input,
                1,
                n,
                &params,
                &[[0.0, 1.0, 0.0]],
                &[ChannelGain::flat(1.0)],
                &[],
                None,
                &mut out,
            );
            out
        };
        let dry = render(false, reflections::MAX_WALL_CUTOFF_HZ);
        let dry_dull = render(false, 2_000.0);
        assert_eq!(
            dry, dry_dull,
            "the wall cutoff must not touch the direct sound"
        );
        let refl_energy = |cutoff: f32| -> f32 {
            render(true, cutoff)
                .iter()
                .zip(&dry)
                .map(|(w, d)| (w - d) * (w - d))
                .sum()
        };
        let (bright, dull) = (
            refl_energy(reflections::MAX_WALL_CUTOFF_HZ),
            refl_energy(2_000.0),
        );
        assert!(bright > 1e-6, "no reflections at all");
        assert!(
            dull < 0.2 * bright,
            "reflections not dulled: {dull} vs {bright}"
        );
    }

    /// A source on the right starts its reverb tail on the right: over the
    /// first lap of the network the right ear leads, and by the late tail
    /// the two ears are within a few dB.
    #[test]
    fn reverb_tail_starts_on_the_source_side() {
        let n = 48_000;
        let mut input = vec![0.0f32; n];
        for (i, v) in input.iter_mut().enumerate().take(480) {
            *v = ((i * 7919) % 1000) as f32 / 500.0 - 1.0; // a 10 ms burst
        }
        let params = BinauralFrameParams {
            reverb: BinauralReverb {
                enabled: true,
                level: 0.3,
                rt60_s: 0.6,
                predelay_ms: 5.0,
                ..BinauralReverb::default()
            },
            ..dry_params()
        };
        let mut out = vec![0.0f32; n * 2];
        let mut r = BinauralRenderer::new(48_000);
        r.render_frame(
            &input,
            1,
            n,
            &params,
            &[[3.0, 0.0, 0.0]], // 3 m to the right: send ≈ 2, all of it on the right bus
            &[ChannelGain::flat(1.0)],
            &[],
            None,
            &mut out,
        );
        let ear = |e: usize, from: usize, to: usize| -> f32 {
            (out[from * 2 + e..to * 2]
                .iter()
                .step_by(2)
                .map(|v| v * v)
                .sum::<f32>()
                / (to - from) as f32)
                .sqrt()
        };
        // 30–70 ms: the burst (10 ms) and its HRIR tail are over; the tail's
        // first lap (pre-delay 5 ms + lines from 21 ms) is what remains.
        let early = 20.0 * (ear(1, 1_440, 3_360) / ear(0, 1_440, 3_360)).log10();
        assert!(
            early > 3.0,
            "early tail not on the source side: {early:+.1} dB"
        );
        let late = 20.0 * (ear(1, 30_000, 48_000) / ear(0, 30_000, 48_000)).log10();
        assert!(late.abs() < 3.0, "late tail not diffuse: {late:+.1} dB");
    }

    #[test]
    fn reverb_adds_a_long_tail() {
        let n = 24_000; // 0.5 s
        let mut input = vec![0.0f32; n];
        input[0] = 1.0;
        let pos = [[0.0, 2.0, 0.0]];
        // Energy far past both the HRIR tail and the early-reflection window.
        let tail = |out: &[f32]| -> f32 { out[4_000 * 2..].iter().map(|x| x * x).sum() };

        let mut dry = vec![0.0f32; n * 2];
        let mut r = BinauralRenderer::new(48_000);
        r.render_frame(
            &input,
            1,
            n,
            &dry_params(),
            &pos,
            &[ChannelGain::flat(1.0)],
            &[],
            None,
            &mut dry,
        );
        assert!(tail(&dry) < 1e-9, "dry render must have no tail");

        let wet_params = BinauralFrameParams {
            reverb: BinauralReverb {
                enabled: true,
                level: 0.3,
                rt60_s: 0.4,
                predelay_ms: 20.0,
                ..BinauralReverb::default()
            },
            ..dry_params()
        };
        let mut wet = vec![0.0f32; n * 2];
        let mut r = BinauralRenderer::new(48_000);
        r.render_frame(
            &input,
            1,
            n,
            &wet_params,
            &pos,
            &[ChannelGain::flat(1.0)],
            &[],
            None,
            &mut wet,
        );
        assert!(tail(&wet) > 1e-7, "no reverb tail: {}", tail(&wet));
    }

    #[test]
    fn air_absorption_dulls_distant_sources() {
        // Nyquist-rate tone: a distance low-pass crushes it. Compare output
        // energy near vs far (the direct path has no 1/d gain to factor out).
        let n = 2_048;
        let input: Vec<f32> = (0..n)
            .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
            .collect();
        let render = |dist: f64| -> f32 {
            let params = BinauralFrameParams {
                air_absorption: true,
                ..dry_params()
            };
            let mut out = vec![0.0f32; n * 2];
            let mut r = BinauralRenderer::new(48_000);
            r.render_frame(
                &input,
                1,
                n,
                &params,
                &[[0.0, dist, 0.0]],
                &[ChannelGain::flat(1.0)],
                &[],
                None,
                &mut out,
            );
            // Direct path no longer applies a 1/d gain, so the broadband level is
            // distance-independent; the only near/far difference is the
            // air-absorption HF roll-off under test.
            out[400 * 2..].iter().map(|x| x * x).sum()
        };
        let near = render(2.0); // within the 3 m bypass → full HF
        let far = render(30.0); // ~5 kHz cutoff → Nyquist crushed
        assert!(
            far < near * 0.2,
            "air absorption ineffective: near={near} far={far}"
        );
    }

    #[test]
    fn direct_level_is_distance_invariant() {
        // Object/bed level is authored (Atmos); the binaural direct path must
        // NOT re-attenuate by 1/d. A front source rendered near vs far — same
        // authored gain, air/reverb/reflections off — must yield identical
        // broadband energy. Before the fix this differed by the 1/d clamp
        // (here 2 m → ×0.5 vs 8 m → ×0.125, a 4× energy gap).
        let (nl, nr) = render_single([0.0, 2.0, 0.0]); // near
        let (fl, fr) = render_single([0.0, 8.0, 0.0]); // far
        let near = nl + nr;
        let far = fl + fr;
        assert!(near > 0.0, "near energy must be non-zero");
        assert!(
            (far - near).abs() <= near * 1e-6,
            "direct object level changed with distance: near={near} far={far}"
        );
    }

    /// Noise through a channel with reflections on, then the channel goes
    /// silent for longer than every history it holds, then its gain returns
    /// on silent input: the output must be silence. Before the drain, the
    /// reflection ring (a quarter second of the noise) and the convolver
    /// and ITD windows were frozen at the mute and played back at the
    /// unmute.
    #[test]
    fn unmuting_does_not_replay_frozen_audio() {
        let mut r = BinauralRenderer::new(48_000);
        let n = 480;
        let params = BinauralFrameParams {
            reflections: BinauralReflections {
                enabled: true,
                room_size_m: [4.0, 5.0, 2.7],
                level: 0.5,
                wall_cutoff_hz: reflections::MAX_WALL_CUTOFF_HZ,
            },
            ..dry_params()
        };
        let pos = [[0.6, 0.8, 0.0]];
        let noise: Vec<f32> = (0..n)
            .map(|i| ((i * 7919) % 1000) as f32 / 500.0 - 1.0)
            .collect();
        let silence = vec![0.0f32; n];
        let mut out = vec![0.0f32; n * 2];
        let mut render = |r: &mut BinauralRenderer, input: &[f32], gain: f32| -> f32 {
            out.iter_mut().for_each(|v| *v = 0.0);
            r.render_frame(
                input,
                1,
                n,
                &params,
                &pos,
                &[ChannelGain::flat(gain)],
                &[],
                None,
                &mut out,
            );
            out.iter().map(|v| v * v).sum::<f32>()
        };
        for _ in 0..10 {
            render(&mut r, &noise, 1.0);
        }
        // Muted for 0.4 s (40 blocks), longer than the 0.25 s reflection ring.
        for _ in 0..40 {
            render(&mut r, &silence, 0.0);
        }
        let back = render(&mut r, &silence, 1.0);
        assert!(
            back < 1e-12,
            "stale audio replayed at unmute: energy {back}"
        );
    }

    /// The other half of the contract: a channel that just went silent must
    /// keep sounding for a moment — its reflections are still on their way.
    #[test]
    fn a_muted_channel_keeps_its_reflection_tail() {
        let mut r = BinauralRenderer::new(48_000);
        let n = 480;
        let params = BinauralFrameParams {
            reflections: BinauralReflections {
                enabled: true,
                room_size_m: [4.0, 5.0, 2.7],
                level: 0.5,
                wall_cutoff_hz: reflections::MAX_WALL_CUTOFF_HZ,
            },
            ..dry_params()
        };
        let pos = [[0.0, 1.0, 0.0]];
        let mut input = vec![0.0f32; n];
        input[0] = 1.0;
        let mut out = vec![0.0f32; n * 2];
        r.render_frame(
            &input,
            1,
            n,
            &params,
            &pos,
            &[ChannelGain::flat(1.0)],
            &[],
            None,
            &mut out,
        );
        // The next block is muted with silent input: the wall reflections
        // of the impulse (8 ms and beyond) land here and must be audible.
        let silence = vec![0.0f32; n];
        out.iter_mut().for_each(|v| *v = 0.0);
        r.render_frame(
            &silence,
            1,
            n,
            &params,
            &pos,
            &[ChannelGain::flat(0.0)],
            &[],
            None,
            &mut out,
        );
        let energy: f32 = out.iter().map(|v| v * v).sum();
        assert!(
            energy > 1e-9,
            "the reflection tail was cut at the mute: {energy}"
        );
    }

    /// A ramped block applies `start + step·s` per sample: DC through a
    /// front source with a gain ramping 0 → 1 over the block comes out as
    /// a ramp, not as the block-end constant.
    #[test]
    fn gain_ramps_per_sample_within_the_block() {
        let n = 256;
        let input = vec![1.0f32; n];
        let pos = [[0.0, 1.0, 0.0]];
        let mut ramped = vec![0.0f32; n * 2];
        let mut r = BinauralRenderer::new(48_000);
        // Settle the kernel crossfade first, at gain 0 (silent, no drain).
        let mut warm = vec![0.0f32; n * 2];
        r.render_frame(
            &vec![0.0f32; n],
            1,
            n,
            &dry_params(),
            &pos,
            &[ChannelGain::flat(0.0)],
            &[],
            None,
            &mut warm,
        );
        r.render_frame(
            &input,
            1,
            n,
            &dry_params(),
            &pos,
            &[ChannelGain {
                start: 0.0,
                step: 1.0 / n as f32,
            }],
            &[],
            None,
            &mut ramped,
        );
        // Heard after the wait for the LFE, on into the next block.
        let mut next = vec![0.0f32; n * 2];
        r.render_frame(
            &input,
            1,
            n,
            &dry_params(),
            &pos,
            &[ChannelGain::flat(1.0)],
            &[],
            None,
            &mut next,
        );
        ramped.extend(next);
        let ramped = &ramped[lfe_wait() * 2..][..n * 2];
        // The pre-convolution signal is s/n; after the settled front kernel
        // (unity-ish DC gain) the output must grow across the block, with
        // its first quarter well below its last quarter.
        let quarter = n / 4;
        let head: f32 = ramped[..quarter * 2].iter().map(|v| v.abs()).sum::<f32>() / quarter as f32;
        let tail: f32 = ramped[(n - quarter) * 2..]
            .iter()
            .map(|v| v.abs())
            .sum::<f32>()
            / quarter as f32;
        assert!(
            tail > 0.0 && head < 0.4 * tail,
            "no per-sample ramp: head {head} tail {tail}"
        );
        // And the ramp is monotonic in the large: the left-ear output at
        // sample 64 sits between those at 32 and 128 (after the HRIR settles).
        let l = |s: usize| ramped[s * 2].abs();
        assert!(
            l(32) < l(64) && l(64) < l(128),
            "{} {} {}",
            l(32),
            l(64),
            l(128)
        );
    }

    #[test]
    fn muted_channel_is_silent() {
        let mut r = BinauralRenderer::new(48_000);
        let n = 2 * r.latency_samples();
        let input = vec![1.0f32; n];
        let mut out = vec![0.0f32; n * 2];
        r.render_frame(
            &input,
            1,
            n,
            &dry_params(),
            &[[1.0, 0.0, 0.0]],
            &[ChannelGain::flat(0.0)],
            &[],
            None,
            &mut out,
        );
        assert!(out.iter().all(|&x| x == 0.0));
    }

    /// The room stage depends on which content sits at which position, not
    /// on the slot a channel arrives in nor on where the caller cuts its
    /// blocks. The same bed read from two WAV files that differ only in
    /// their channel order and header length used to render −66 dB apart
    /// with the reverb on: the longer header moved the file reader's block
    /// boundaries, and the reverb restarted its modulation schedule at every
    /// block. What remains is float rounding — the same as flipping one
    /// low bit of one input sample, measured at about −112 dB.
    #[test]
    fn the_room_does_not_depend_on_slot_order_or_block_cuts() {
        let positions: [[f64; 3]; 4] = [
            [0.0, 1.0, 0.0],
            [-1.0, 0.0, 0.0],
            [0.7, -0.7, 0.0],
            [-0.7, 0.7, 0.7],
        ];
        let len = 12_000; // the reverb returns ~2 000 samples in
        let mut state = 0x2468_ace1u32;
        let content: Vec<Vec<f32>> = (0..positions.len())
            .map(|_| {
                (0..len)
                    .map(|_| {
                        state ^= state << 13;
                        state ^= state >> 17;
                        state ^= state << 5;
                        (state as f32 / u32::MAX as f32 - 0.5) * 0.5
                    })
                    .collect()
            })
            .collect();
        let params = BinauralFrameParams {
            unit_scale_m: 3.0,
            reflections: BinauralReflections {
                enabled: true,
                level: 0.4,
                ..Default::default()
            },
            reverb: BinauralReverb {
                enabled: true,
                level: 0.2,
                rt60_s: 0.3,
                ..Default::default()
            },
            air_absorption: true,
            ..dry_params()
        };
        // `order[slot]` is the content (and position) carried by `slot`.
        let render = |order: [usize; 4], blocks: &[usize]| -> Vec<f32> {
            let mut r = BinauralRenderer::new(48_000);
            let pos: Vec<[f64; 3]> = order.iter().map(|&k| positions[k]).collect();
            let gains = [ChannelGain::flat(1.0); 4];
            let mut out = vec![0.0f32; len * 2];
            let (mut at, mut b) = (0, 0);
            while at < len {
                let n = blocks[b % blocks.len()].min(len - at);
                b += 1;
                let pcm: Vec<f32> = (0..n)
                    .flat_map(|s| order.iter().map(move |&k| (k, at + s)))
                    .map(|(k, i)| content[k][i])
                    .collect();
                r.render_frame(
                    &pcm,
                    4,
                    n,
                    &params,
                    &pos,
                    &gains,
                    &[],
                    None,
                    &mut out[at * 2..(at + n) * 2],
                );
                at += n;
            }
            out
        };
        // Block sizes as the WAV reader cuts them: 2048 and whatever is left
        // of a 64 KiB read, shifted by one sample between the two files.
        let a = render([0, 1, 2, 3], &[2048, 680, 2048, 683]);
        let b = render([0, 2, 1, 3], &[2048, 679, 2048, 683]);
        let peak = a.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        let diff = a
            .iter()
            .zip(&b)
            .fold(0.0f32, |m, (x, y)| m.max((x - y).abs()));
        let db = 20.0 * (diff / peak).max(1e-30).log10();
        assert!(
            db < -100.0,
            "the same scene in another slot order and other block cuts \
             rendered {db:.1} dB apart (re peak); rounding alone is ~−112 dB"
        );
    }

    /// A block goes through the sample loop in runs of `EAR_RUN`; where a run
    /// ends is not allowed to show. For a source that stays put (a moving one
    /// fades its kernel over the block, so its cut is audible by design), a
    /// block of several runs and a ragged tail renders, bit for bit, what the
    /// same samples render one at a time — reflections and air filter
    /// included, which the runs carry around the convolvers.
    #[test]
    fn where_a_run_ends_does_not_show_in_the_output() {
        let params = BinauralFrameParams {
            unit_scale_m: 5.0,
            reflections: BinauralReflections {
                enabled: true,
                level: 0.4,
                ..Default::default()
            },
            air_absorption: true,
            ..dry_params()
        };
        let pos = [[0.6, 0.7, 0.3]];
        let gains = [ChannelGain::flat(0.8)];
        let warm = 2 * HRIR_LEN;
        let len = 3 * EAR_RUN + 41;
        let mut state = 0x1357_9bdfu32;
        let pcm: Vec<f32> = (0..warm + len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state as f32 / u32::MAX as f32 - 0.5) * 0.5
            })
            .collect();
        let render = |block: usize| -> Vec<u32> {
            let mut r = BinauralRenderer::new(48_000);
            // The same first block either way: it carries the kernel fade-in.
            let mut head = vec![0.0f32; warm * 2];
            r.render_frame(
                &pcm[..warm],
                1,
                warm,
                &params,
                &pos,
                &gains,
                &[],
                None,
                &mut head,
            );
            let mut out = vec![0.0f32; len * 2];
            for at in (0..len).step_by(block) {
                let n = block.min(len - at);
                r.render_frame(
                    &pcm[warm + at..warm + at + n],
                    1,
                    n,
                    &params,
                    &pos,
                    &gains,
                    &[],
                    None,
                    &mut out[at * 2..(at + n) * 2],
                );
            }
            assert!(out.iter().any(|v| *v != 0.0));
            out.iter().map(|v| v.to_bits()).collect()
        };
        let one_at_a_time = render(1);
        assert_eq!(render(len), one_at_a_time, "one block of several runs");
        assert_eq!(render(EAR_RUN), one_at_a_time, "blocks of exactly one run");
        assert_eq!(render(EAR_RUN + 1), one_at_a_time, "a run and one sample");
        assert_eq!(render(40), one_at_a_time, "live-sized blocks");
    }

    /// Per-band energy (dB) of `h` in third-octave-ish bands centred on
    /// `centres`, read off a zero-padded FFT.
    fn band_db(h: &[f32], centres: &[f32]) -> Vec<f32> {
        use realfft::RealFftPlanner;
        let n = 4096;
        let mut buf = vec![0.0f32; n];
        buf[..h.len()].copy_from_slice(h);
        let fft = RealFftPlanner::<f32>::new().plan_fft_forward(n);
        let mut spec = fft.make_output_vec();
        fft.process(&mut buf, &mut spec).unwrap();
        let bin = 48_000.0 / n as f32;
        centres
            .iter()
            .map(|&fc| {
                let (lo, hi) = (fc / 2f32.powf(1.0 / 6.0), fc * 2f32.powf(1.0 / 6.0));
                let e: f32 = spec
                    .iter()
                    .enumerate()
                    .filter(|(k, _)| (lo..hi).contains(&(*k as f32 * bin)))
                    .map(|(_, c)| c.norm_sqr())
                    .sum();
                10.0 * e.max(1e-30).log10()
            })
            .collect()
    }

    /// Issue #891: the shadowed ear must keep the treble of its HRIR. The
    /// ITD is a fraction of a sample almost everywhere off the median plane,
    /// and the delay line read that fraction by linear interpolation — a
    /// low-pass on the far ear alone, −1 dB at 8 kHz and −3.5 to −4.6 dB
    /// over 10–20 kHz, by an amount that followed the direction, for every
    /// HRTF set. Per ear, the rendered response must match the kernel it
    /// was convolved with, band by band, all round the listener (the
    /// 7.1.4 directions and a full turn in 5° steps, off the lattice too).
    #[test]
    fn both_ears_keep_the_spectrum_of_their_hrir() {
        let centres = [1_000.0f32, 2_000.0, 4_000.0, 8_000.0, 12_500.0, 16_000.0];
        let mut dirs: Vec<(f32, f32)> = vec![
            (0.0, 0.0),
            (-30.0, 0.0),
            (30.0, 0.0),
            (-90.0, 0.0),
            (90.0, 0.0),
            (-135.0, 0.0),
            (135.0, 0.0),
            (-45.0, 45.0),
            (45.0, 45.0),
            (-135.0, 45.0),
            (135.0, 45.0),
        ];
        dirs.extend((0..72).map(|k| (k as f32 * 5.0 + 2.5, 0.0)));
        for source in [HrirSource::SafKemar, HrirSource::Synthetic] {
            let mut r = BinauralRenderer::new(48_000);
            r.set_synchronous_builds(true);
            r.ensure_source(&source, itd::DEFAULT_HEAD_RADIUS_M, false, 0);
            let n = 512;
            for &(az, el) in &dirs {
                let (x, y, z) = omniphony_geometry::f32::from_spherical(az, el, 1.0);
                let pos = [x as f64, y as f64, z as f64];
                r.clear_history();
                let silent = vec![0.0f32; n];
                let mut sink = vec![0.0f32; n * 2];
                r.render_frame(
                    &silent,
                    1,
                    n,
                    &dry_params(),
                    &[pos],
                    &[ChannelGain::flat(1.0)],
                    &[],
                    None,
                    &mut sink,
                );
                let mut input = vec![0.0f32; n];
                input[0] = 1.0;
                let mut out = vec![0.0f32; n * 2];
                r.render_frame(
                    &input,
                    1,
                    n,
                    &dry_params(),
                    &[pos],
                    &[ChannelGain::flat(1.0)],
                    &[],
                    None,
                    &mut out,
                );
                let mut kernel = HrirPair {
                    left: [0.0; HRIR_LEN],
                    right: [0.0; HRIR_LEN],
                };
                let key = r.hrir.set.quantize_direction(
                    az,
                    el,
                    crate::live_params::HrirUpdateLattice::default().subdiv(),
                );
                r.hrir.set.at_key(key, &mut kernel);
                let len = r.hrir.set.len();
                for (ear, k) in [(0usize, &kernel.left[..len]), (1, &kernel.right[..len])] {
                    let rendered: Vec<f32> = (0..n).map(|s| out[2 * s + ear]).collect();
                    let got = band_db(&rendered, &centres);
                    let want = band_db(k, &centres);
                    for ((fc, g), w) in centres.iter().zip(&got).zip(&want) {
                        assert!(
                            (g - w).abs() < 0.3,
                            "{} at ({az}, {el}), ear {ear}, {fc} Hz: rendered {g:.2} dB, HRIR {w:.2} dB",
                            source.as_str()
                        );
                    }
                }
            }
        }
    }
}
