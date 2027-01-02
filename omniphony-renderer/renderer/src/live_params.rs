//! Live-tunable renderer parameters shared between the render thread and the OSC listener.
//!
//! # Design
//!
//! `RendererControl` is wrapped in an `Arc` and held by both the `SpatialRenderer`
//! (reads) and the `OscSender` listener thread (writes). `LiveParams` sits in a
//! [`LiveCell`]: the render thread loads it without a lock, so no control write
//! can make it wait.
//!
//! Speaker position updates (via `/omniphony/control/speaker/{idx}/{az|el|distance}` +
//! `/omniphony/control/speakers/apply`) trigger a background recompute of the VBAP
//! panner.  The finished panner is stored directly via `RendererControl.vbap`
//! (an `ArcSwap`), so the render thread picks it up lock-free at the next frame.

use anyhow::Result;
use arc_swap::ArcSwap;
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, Ordering};

use crate::backend_registry::{BackendRegistry, TopologyBuildPlan, prepare_topology_build_plan};
use crate::gain_tables::file_config::FileConfig;
pub use crate::live_cell::LiveCell;
use crate::render_backend::{EvaluationBuildConfig, PreparedRenderEngine, RenderRequest};
use crate::spatial_vbap::VbapTableMode;
use crate::speaker_layout::SpeakerLayout;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LiveEvaluationMode {
    #[default]
    Auto,
    Realtime,
    PrecomputedPolar,
    PrecomputedCartesian,
}

impl LiveEvaluationMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Realtime => "realtime",
            Self::PrecomputedPolar => "precomputed_polar",
            Self::PrecomputedCartesian => "precomputed_cartesian",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "realtime" | "direct" => Some(Self::Realtime),
            "precomputed_polar" | "polar" => Some(Self::PrecomputedPolar),
            "precomputed_cartesian" | "cartesian" => Some(Self::PrecomputedCartesian),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferredEvaluationMode {
    PrecomputedPolar,
    PrecomputedCartesian,
}

impl PreferredEvaluationMode {
    pub fn from_vbap_table_mode(mode: VbapTableMode) -> Self {
        match mode {
            VbapTableMode::Polar => Self::PrecomputedPolar,
            VbapTableMode::Cartesian { .. } => Self::PrecomputedCartesian,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RampMode {
    /// No ramp: every object jumps to its target, gains held over the block.
    Off,
    /// One gain evaluation per object per block, at the position the stream's
    /// ramp reaches on the block's last sample, interpolated linearly across
    /// the block from the gains the previous block ended on. Follows the ramp
    /// at block resolution, for the cost of `Interp`.
    Frame,
    /// The object's position advances every sample along the stream's ramp.
    /// While it moves, its gains are evaluated every few samples
    /// (`LiveParams::sample_ramp_stride`) and interpolated linearly in
    /// between; while it holds, they are evaluated once per block. The default.
    Sample,
    /// One VBAP evaluation per object per frame at the target position,
    /// ignoring the stream's ramp length, then a per-sample linear
    /// interpolation of the gains from the previous block's end to it. The
    /// cheapest smooth mode, with `Frame`.
    Interp,
}

/// What becomes of the `object_curves` option where it plays, once it is on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum ObjectCurvesState {
    /// The player has not said that it can wait for the look-ahead.
    #[default]
    Unsupported,
    /// What plays is live and cannot be read ahead of.
    LiveInput,
    /// There is no movement to redraw in what plays now.
    Idle,
    /// A movement is being redrawn.
    Active,
}

impl ObjectCurvesState {
    pub const ALL: [Self; 4] = [Self::Unsupported, Self::LiveInput, Self::Idle, Self::Active];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::LiveInput => "live_input",
            Self::Idle => "idle",
            Self::Active => "active",
        }
    }
}

/// The widest `LiveParams::sample_ramp_stride`: 0.67 ms at 48 kHz. Bounds the
/// speaker stage's per-segment scratch, which lives on the stack.
pub const MAX_SAMPLE_RAMP_STRIDE: usize = 32;

impl RampMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Frame => "frame",
            Self::Sample => "sample",
            Self::Interp => "interp",
        }
    }

    /// Whether an object is taken along the stream's ramps, however long. In
    /// the other modes only where they end counts.
    pub const fn follows_ramps(self) -> bool {
        matches!(self, Self::Frame | Self::Sample)
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "frame" | "per_frame" => Some(Self::Frame),
            "sample" | "per_sample" => Some(Self::Sample),
            "interp" | "sample_interp" => Some(Self::Interp),
            _ => None,
        }
    }
}

/// How channel-based (non-object) content is rendered. Applies only to streams
/// that carry no spatial objects (plain EAC3 / TrueHD beds, AC3, multichannel
/// PCM); object streams are unaffected. Shared by the CLI/spdif decode path and
/// the embedded mpv host so both behave identically.
///
/// The placement of each input channel (direct to a speaker, or virtualized as
/// an object at a position) is decided per channel by the parametrable virtual
/// bed (`LiveParams::virtual_bed`); this enum only selects the global policy:
/// let the host decode it (`Host`), or render it through the virtual bed
/// (`Spatial`). The legacy `direct`/`virtual` values deserialise to `Spatial`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelRenderMode {
    /// Let the host deal with it: the embedded mpv decoder declines so mpv falls
    /// back to its native decoder (`ad_lavc`); the CLI outputs the decoded
    /// channels straight to the sink (no spatialization).
    Host,
    /// Render through the virtual bed: each channel is either routed direct to
    /// its matching speaker (`spatialize:false` in the virtual bed, e.g. LFE) or
    /// virtualized as an object at the bed's configured position and VBAP-panned
    /// (`spatialize:true`). The default. Accepts the old `direct`/`virtual`
    /// config values as aliases.
    #[default]
    #[serde(alias = "virtual", alias = "direct")]
    Spatial,
}

impl ChannelRenderMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Spatial => "spatial",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "host" | "native" | "passthrough" => Some(Self::Host),
            // `direct`/`virtual` are legacy aliases: placement is now per-channel
            // in the virtual bed, so both collapse to the single `Spatial` mode.
            "spatial" | "virtual" | "virtual_objects" | "objects" | "direct"
            | "direct_speakers" => Some(Self::Spatial),
            _ => None,
        }
    }
}

/// Phantom-source extraction algorithm selected for synthesized objects.
///
/// This is deliberately separate from the global synthesized-object master:
/// the user can prepare/tune a method while synthesis is disabled, then restore
/// it without losing the choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhantomExtractMode {
    /// Do not run the phantom extraction stage.
    #[default]
    Off,
    /// Pairwise time-domain extraction.
    Broadband,
    /// Per-band STFT extraction.
    Spectral,
}

impl PhantomExtractMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Broadband => "broadband",
            Self::Spectral => "spectral",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" | "disabled" | "none" => Some(Self::Off),
            "broadband" | "wideband" => Some(Self::Broadband),
            "spectral" | "per_band" | "per-band" => Some(Self::Spectral),
            _ => None,
        }
    }
}

/// Which filter implementation splits band-limited layouts into crossover
/// bands.
///
/// * `lr4` (default) — IIR Linkwitz-Riley: zero latency; the recombined bands
///   are magnitude-flat but the phase rotates around every cutoff.
/// * `fir` — linear-phase FIR: the band sum is a pure delay of the input
///   (flat in magnitude AND phase), at the price of a constant latency of
///   roughly 0.1 s at the default design. Intended for film playback, where
///   quality outranks latency. Directly-routed (bed) channels are delayed by
///   the same amount inside the speaker stage so the mix stays time-aligned.
///
/// Live-tunable via `/omniphony/control/crossover_type`, persisted to config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrossoverType {
    #[default]
    Lr4,
    Fir,
}

impl CrossoverType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lr4 => "lr4",
            Self::Fir => "fir",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "lr4" | "iir" => Some(Self::Lr4),
            "fir" | "linear_phase" => Some(Self::Fir),
            _ => None,
        }
    }
}

/// Facts about the crossover bank the speaker stage actually built, for the
/// `/state/renderer` snapshot (Studio annotates the crossover control with
/// them). Reported rather than derived client-side because only the render
/// thread knows what was really constructed — the FIR tap count comes out of
/// the Kaiser design, and the engine can differ from the live option for a
/// frame around a flip.
#[derive(Debug, Clone, PartialEq)]
pub struct CrossoverInfo {
    /// Engine actually built (may lag the live option by one frame).
    pub engine: CrossoverType,
    /// Number of bands (1 = layout defines no band edges, no filtering).
    pub bands: usize,
    /// Band edges in Hz, ascending. Empty when `bands == 1`.
    pub cutoffs_hz: Vec<f32>,
    /// FIR kernel length; `None` for the IIR engine.
    pub taps: Option<usize>,
    /// Constant DSP latency of the bank in samples (0 for the IIR engine).
    pub latency_samples: usize,
    /// Sample rate the bank was built for (converts latency to time).
    pub sample_rate: u32,
}

/// Where the surround pair (`Ls`/`Rs`) of a channel-based source WITHOUT
/// dedicated back channels (4.x / 5.x) is placed when rendered through the
/// virtual bed. Sources that already carry back channels (7.x: `Lb`/`Rb`/`Cb`)
/// ignore this — their surrounds are unambiguous. Live-tunable via
/// `/omniphony/control/surround_placement`, persisted to config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurroundPlacement {
    /// Side surrounds (the historical placement): `Ls`/`Rs` at the side corner
    /// (≈±90°).
    #[default]
    Side,
    /// Rear/back surrounds: `Ls`/`Rs` at the back corner (≈±135°); a surround
    /// routed direct (not spatialized) goes to a back output speaker when the
    /// layout has one.
    Back,
}

impl SurroundPlacement {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Side => "side",
            Self::Back => "back",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "side" | "sides" | "side_surround" => Some(Self::Side),
            "back" | "rear" | "back_surround" | "rear_surround" => Some(Self::Back),
            _ => None,
        }
    }
}

/// How the renderer's output channels map to the physical device ports. The
/// output is always the user's speaker layout in order; this selects whether each
/// output channel is tagged with its spatial position (so a position-aware
/// host/sink routes by position) or left positionless so port N carries layout
/// speaker N. Live-tunable via `/omniphony/control/output_channel_mapping`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputChannelMapping {
    /// In order: output port N = layout speaker N. On a host that routes by
    /// position (PipeWire) the channels take the device's own map in order,
    /// so that port N carries speaker N there too; ASIO and CoreAudio play
    /// the channels in order anyway. Matches a custom DAC wired to the
    /// layout order. The default.
    #[default]
    ByIndex,
    /// Positional: tag each output channel with its speaker position (FC, …) so a
    /// position-aware host/sink routes by position. For standard layouts feeding a
    /// standard sink/AVR.
    ByName,
}

impl OutputChannelMapping {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ByIndex => "by_index",
            Self::ByName => "by_name",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "by_index" | "index" | "raw" | "positionless" | "aux" => Some(Self::ByIndex),
            "by_name" | "name" | "positional" | "position" => Some(Self::ByName),
            _ => None,
        }
    }

    /// Small code for the C FFI: 0 = by_index (default), 1 = by_name.
    pub fn code(self) -> i32 {
        match self {
            Self::ByIndex => 0,
            Self::ByName => 1,
        }
    }

    /// Inverse of [`Self::code`]; any other value is ignored by the caller.
    pub fn from_code(code: i32) -> Option<Self> {
        match code {
            0 => Some(Self::ByIndex),
            1 => Some(Self::ByName),
            _ => None,
        }
    }
}

/// Output rendering path: a multichannel speaker array (VBAP) or an independent
/// 2-channel headphone (binaural) stage. See [`crate::binaural`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputMode {
    /// Classic VBAP render to the configured speaker layout.
    SpeakerArray,
    /// Independent binaural render to stereo (ITD/ILD/HRTF) for headphones.
    Binaural,
}

/// The option's default, which its registry row declares.
impl Default for OutputMode {
    fn default() -> Self {
        crate::options::nested_defaults::output_mode
    }
}

impl OutputMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SpeakerArray => "speaker",
            Self::Binaural => "binaural",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "speaker" | "speakers" | "speaker_array" | "vbap" => Some(Self::SpeakerArray),
            "binaural" | "headphone" | "headphones" => Some(Self::Binaural),
            _ => None,
        }
    }
}

/// How the binaural stage sources its HRTF inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinauralMode {
    /// One HRIR pair per input object — best localisation, cost grows with the
    /// object count.
    Direct,
    /// Objects are first panned (VBAP) onto a fixed virtual speaker layout,
    /// then each virtual speaker is binauralised as a static source. The
    /// convolution cost is bound by the layout size, independent of the object
    /// count — the embedded/low-power path (issue #220). The virtual
    /// speakers have no bass limit: a speaker's `freq_low` does not apply
    /// to its virtual twin (#891).
    Cascaded,
}

/// The option's default, which its registry row declares.
impl Default for BinauralMode {
    fn default() -> Self {
        crate::options::nested_defaults::binaural_mode
    }
}

impl BinauralMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Cascaded => "cascaded",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "direct" | "object" | "objects" => Some(Self::Direct),
            "cascaded" | "cascade" | "virtual_speakers" | "virtual-speakers" => {
                Some(Self::Cascaded)
            }
            _ => None,
        }
    }
}

/// How finely an object has to turn before its HRIR is rebuilt.
///
/// Interpolating a fresh HRIR pair is the most expensive per-block operation of
/// the binaural stage, and it is repeated for a move of a hundredth of a degree
/// — precision the measured grid (5° steps) does not contain. Snapping
/// directions onto a coarser lattice lets an object that barely turned keep its
/// kernel, which also leaves no crossfade armed and so halves that block's tap
/// loop.
///
/// This is a **quality/cost trade, not a free optimisation**: every setting
/// other than [`Exact`](Self::Exact) changes the rendered output. Measured on
/// the `drifting` bench at 16 objects, against the binaural golden, when the
/// grid pitch was 10° (the lattice is a fraction of a cell, so each rung is
/// now twice as fine in degrees; the residuals below are the 10° figures and
/// have not been re-measured on the 5° grid):
///
/// | setting    | lattice (5° grid) | peak residual (10° grid) | direct/16 |
/// |------------|-------------------|--------------------------|-----------|
/// | `exact`    | —                 | bit-exact                | 49.3 µs   |
/// | `fine`     | 0.0098°           | −53.3 dBFS               | 47.5 µs   |
/// | `balanced` | 0.039°            | −43.9 dBFS               | 35.1 µs   |
/// | `coarse`   | 0.156°            | −30.9 dBFS               | 20.8 µs   |
///
/// `exact` is the default: it still skips the rebuild whenever nothing moved
/// (static objects, and every virtual speaker of the cascaded mode), which
/// costs nothing in fidelity. The coarser rungs are worth their residual only
/// once judged by ear, which has not been done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HrirUpdateLattice {
    /// Rebuild whenever the direction changes at all. Bit-identical output.
    #[default]
    Exact,
    /// 1/512 of a measured cell.
    Fine,
    /// 1/128 of a measured cell.
    Balanced,
    /// 1/32 of a measured cell — the cheapest, and the one that makes object
    /// motion nearly free on constrained hardware.
    Coarse,
}

impl HrirUpdateLattice {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Fine => "fine",
            Self::Balanced => "balanced",
            Self::Coarse => "coarse",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "exact" | "off" | "none" => Some(Self::Exact),
            "fine" => Some(Self::Fine),
            "balanced" | "medium" => Some(Self::Balanced),
            "coarse" => Some(Self::Coarse),
            _ => None,
        }
    }

    /// Sub-steps per measured grid cell, or `None` for exact matching.
    pub fn subdiv(self) -> Option<i32> {
        match self {
            Self::Exact => None,
            Self::Fine => Some(512),
            Self::Balanced => Some(128),
            Self::Coarse => Some(32),
        }
    }
}

/// Live-tunable parameters for one headphone ear channel of the binaural
/// output. Dedicated storage: the ears used to ride the first two per-speaker
/// slots, which collides now that the cascaded mode applies the per-speaker
/// params to the virtual speakers of the (shared) app layout.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EarLiveParams {
    /// Linear gain override (default 1.0 = unity).
    pub gain: f32,
    /// Mute flag — independent of `gain`; unmuting restores the stored value.
    pub muted: bool,
}

impl Default for EarLiveParams {
    fn default() -> Self {
        Self {
            gain: 1.0,
            muted: false,
        }
    }
}

/// Early-reflection (shoebox) settings for the binaural stage. World-fixed
/// room, listener at the centre; six first-order image sources per channel.
/// The direct/reflected ratio falling with distance is the main
/// externalization / distance cue an anechoic HRTF render lacks.
#[derive(Debug, Clone, PartialEq)]
pub struct BinauralReflections {
    /// Master enable for the reflection bank.
    pub enabled: bool,
    /// Room extents in metres: [width (x), depth (y), height (z)].
    pub room_size_m: [f32; 3],
    /// Per-reflection wall gain (0..1) applied on top of the distance law
    /// (`d_source / d_image`, the image's 1/d relative to the direct sound).
    pub level: f32,
    /// High-frequency cutoff of the walls (Hz): each reflection is low-passed
    /// here, combined with the air absorption along its own image path. 20 kHz
    /// is bit-transparent (bare plaster); 6 kHz is a furnished room.
    pub wall_cutoff_hz: f32,
}

/// The options' values from the option registry, which declares them.
impl Default for BinauralReflections {
    fn default() -> Self {
        use crate::options::nested_defaults;
        Self {
            enabled: nested_defaults::reflections_enabled,
            room_size_m: [
                nested_defaults::reflections_room_width_m,
                nested_defaults::reflections_room_depth_m,
                nested_defaults::reflections_room_height_m,
            ],
            level: nested_defaults::reflections_level,
            wall_cutoff_hz: nested_defaults::reflections_wall_cutoff_hz,
        }
    }
}

/// Late-reverb (FDN) settings for the binaural stage. Models the LISTENING
/// room — a small, dry, constant space like the room around a loudspeaker
/// setup — not the scene's acoustics (those are in the content and pass
/// through). The direct sound keeps its authored level at any distance, so
/// the per-source send grows in proportion to the distance instead: the
/// direct/reverb ratio carries distance the way it does in a room.
#[derive(Debug, Clone, PartialEq)]
pub struct BinauralReverb {
    /// Master enable for the late tail.
    pub enabled: bool,
    /// Return level (0..1) of the reverb bus.
    pub level: f32,
    /// Broadband decay time (s). Living-room-ish by default; cinema halls
    /// are deliberately NOT the target.
    pub rt60_s: f32,
    /// Pre-delay (ms) between the direct sound and the start of the tail.
    pub predelay_ms: f32,
    /// Scale on the network's delay-line lengths (0.5–2, 1 = nominal):
    /// smaller is a denser, smaller-sounding room, larger a sparser, bigger
    /// one. The decay time stays `rt60_s` at any size.
    pub size: f32,
    /// Decay time below ~250 Hz as a ratio of `rt60_s` (0.25–4, 1 = the same
    /// decay everywhere): above 1 the bass lingers as in a hard-walled
    /// room, below 1 it dies first.
    pub rt60_low_ratio: f32,
    /// Decay time above ~4 kHz as a ratio of `rt60_s` (0.25–4): below 1 the
    /// treble dies first, as air and soft furnishings make it. Acts on top
    /// of the network's fixed wall damping.
    pub rt60_high_ratio: f32,
}

impl Default for BinauralReverb {
    fn default() -> Self {
        Self {
            // Off by default: the late-reverb tail isn't convincing enough yet,
            // so headphone output is dry unless the user opts in. The level/
            // rt60/predelay below are the values used once it's enabled.
            enabled: false,
            level: 0.25,
            rt60_s: 0.35,
            predelay_ms: 20.0,
            size: 1.0,
            rt60_low_ratio: 1.0,
            rt60_high_ratio: 1.0,
        }
    }
}

/// Load-time choices for a BRIR source ([`crate::binaural::HrirSource::Brir`]):
/// what the loader keeps resident. A change reloads the set.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BrirLiveParams {
    /// Keep every measured head orientation resident (head tracking) rather
    /// than only the one nearest straight ahead. `None` follows the
    /// head-tracking input: orientations are loaded while head tracking is
    /// in use (an OSC address with the `osc` source, or a helper source,
    /// [`HeadTracking::in_use`](crate::binaural::HeadTracking::in_use)),
    /// otherwise a single one — the memory difference is the whole set
    /// versus one orientation of it.
    pub head_tracking: Option<bool>,
    /// Longest response kept, seconds (`0` = whole responses).
    pub max_length_s: f32,
    /// Decibels below a response's total energy at which its tail is cut.
    pub tail_floor_db: f32,
    /// Level of the room against the direct sound, decibels, above
    /// [`crate::binaural::brir::ROOM_SPLIT_HZ`] (`0` = as measured).
    pub room_level_db: f32,
}

impl Default for BrirLiveParams {
    fn default() -> Self {
        let d = crate::binaural::brir::BrirLoadOptions::default();
        Self {
            head_tracking: None,
            max_length_s: d.max_length_s,
            tail_floor_db: d.tail_floor_db,
            room_level_db: d.room_level_db,
        }
    }
}

/// Whether the binaural stage equalises its HRIR set to the diffuse field
/// unless told otherwise (#891). Without it a measured set keeps the tilt
/// its broadband normalisation gives it: with KEMAR, the bass about 8 dB
/// under the average from 2 to 12 kHz, heard as a high-pass on headphones.
/// The synthetic model is flat either way.
pub const DEFAULT_DIFFUSE_FIELD_EQ: bool = true;

/// Live-tunable parameters for the binaural (headphone) output stage.
///
/// `unit_scale_m` is an **isotropic** metres-per-ADM-unit factor for distance
/// cues only — `room_ratio` is intentionally not reused here (it is anisotropic
/// and would distort directions / HRTF localisation).
#[derive(Debug, Clone)]
pub struct BinauralLiveParams {
    /// Selected output path. `SpeakerArray` keeps the classic VBAP renderer.
    pub output_mode: OutputMode,
    /// How the binaural stage is fed: per-object HRTF (`Direct`), or the full
    /// speaker pipeline rendered on the app's speaker layout as a virtual
    /// room, then binauralised (`Cascaded`).
    pub mode: BinauralMode,
    /// Headphone L/R output gain/mute (dedicated — see [`EarLiveParams`]).
    pub ears: [EarLiveParams; 2],
    /// Metres represented by one ADM unit; scales the physical distance the
    /// distance cues see (reflections, reverb send, air absorption) without
    /// altering object directions or the direct level.
    pub unit_scale_m: f32,
    /// Effective head radius (m) for the Woodworth ITD model — half the
    /// inter-ear distance. Per-listener fit; default is KEMAR-ish.
    pub head_radius_m: f32,
    /// Current (smoothed) head orientation applied to world positions. Updated by
    /// the head-tracking input or set directly via the `head/*` OSC controls.
    pub head_pose: crate::binaural::HeadPose,
    /// Live head-tracking input config + recenter/smoothing state (SensorsOSC).
    pub tracking: crate::binaural::HeadTracking,
    /// HRIR data set to convolve with (synthetic / embedded KEMAR / SOFA).
    pub hrir_source: crate::binaural::HrirSource,
    /// How finely a direction must change before its HRIR is rebuilt.
    pub hrir_update_lattice: HrirUpdateLattice,
    /// Shoebox early-reflection settings (externalization).
    pub reflections: BinauralReflections,
    /// Late-reverb tail settings (distance / externalization).
    pub reverb: BinauralReverb,
    /// Distance low-pass on the direct path (air absorption): physically
    /// true indoors and outdoors, the natural "far sounds dull" cue.
    pub air_absorption: bool,
    /// Divide the HRIR set by its own diffuse-field response at build time
    /// (see `binaural::diffuse_field`): takes the measured head's tonal
    /// signature out while keeping every interaural difference. On by
    /// default ([`DEFAULT_DIFFUSE_FIELD_EQ`]).
    pub diffuse_field_eq: bool,
    /// Read room coordinates on the listener's sphere instead of in the room
    /// cube (#773): a position is mapped to the direction a layout's speaker
    /// standing there is heard at
    /// ([`omniphony_geometry::f32::sphere_reading`]), so the room's front
    /// corners are at ±30° rather than a cube's ±45°, and its top corners
    /// 45° up rather than 35°. Only the direct path reads a position itself
    /// ([`Self::reads_on_sphere`]); the virtual room and a BRIR set keep the
    /// room model. Opt-in.
    pub sphere_coordinates: bool,
    /// Load-time choices for a BRIR source (see [`BrirLiveParams`]).
    pub brir: BrirLiveParams,
    /// The last SOFA HRTF file and the last room-response file a source
    /// named (`sofa:<path>`, `brir:<path>`, or the config's own keys). A
    /// bare `sofa` / `brir` selector reopens them, and the config keeps them
    /// while another source renders, so switching away from a file and back
    /// does not lose it. Empty when none was ever named.
    pub last_sofa_path: String,
    pub last_brir_path: String,
}

impl Default for BinauralLiveParams {
    fn default() -> Self {
        Self {
            output_mode: OutputMode::default(),
            mode: BinauralMode::default(),
            ears: [EarLiveParams::default(); 2],
            unit_scale_m: 1.0,
            head_radius_m: crate::binaural::itd::DEFAULT_HEAD_RADIUS_M,
            head_pose: crate::binaural::HeadPose::identity(),
            tracking: crate::binaural::HeadTracking::default(),
            hrir_source: crate::binaural::HrirSource::default(),
            hrir_update_lattice: HrirUpdateLattice::default(),
            reflections: BinauralReflections::default(),
            reverb: BinauralReverb::default(),
            air_absorption: true,
            diffuse_field_eq: DEFAULT_DIFFUSE_FIELD_EQ,
            sphere_coordinates: false,
            brir: BrirLiveParams::default(),
            last_sofa_path: String::new(),
            last_brir_path: String::new(),
        }
    }
}

impl BinauralLiveParams {
    /// Set the head pose by hand (a client's orientation or quaternion, a
    /// recenter with no tracker): the pose is then no stream's, also when
    /// it equals the one a stream left, and a change of sensor leaves it.
    pub fn set_manual_pose(&mut self, pose: crate::binaural::HeadPose) {
        self.head_pose = pose;
        self.tracking.pose_from_stream = false;
    }

    /// Whether the virtual-speaker path feeds the binaural stage: the
    /// `Cascaded` mode, or a BRIR source, which only knows its loudspeakers
    /// and so has everything panned onto them whatever the mode says.
    pub fn cascade_active(&self) -> bool {
        matches!(self.mode, BinauralMode::Cascaded)
            || matches!(self.hrir_source, crate::binaural::HrirSource::Brir(_))
    }

    /// The tracker helper these options call for: a helper source with the
    /// binaural output, `None` otherwise (the OSC source, or the speakers).
    pub fn wanted_helper(&self) -> Option<crate::binaural::HelperSpec> {
        if self.output_mode != OutputMode::Binaural {
            return None;
        }
        crate::binaural::HelperSpec::from_tracking(&self.tracking)
    }

    /// Whether the output renders each source directly as a direction on the
    /// listener's sphere: binaural output outside the cascade. That path reads
    /// a direction straight off the normalized position and applies no room
    /// warp (see [`crate::binaural`]); every other path pans through the
    /// speaker stage, which does.
    pub fn renders_direct(&self) -> bool {
        matches!(self.output_mode, OutputMode::Binaural) && !self.cascade_active()
    }

    /// Whether positions are read on the listener's sphere
    /// ([`Self::sphere_coordinates`]): the option, on the one path that reads
    /// a direction off a position.
    pub fn reads_on_sphere(&self) -> bool {
        self.sphere_coordinates && self.renders_direct()
    }
}

/// Live-tunable parameters for a single input object (bed or audio object).
#[derive(Clone)]
pub struct ObjectLiveParams {
    /// Mute flag; when true the object is silenced.
    pub muted: bool,
}

impl Default for ObjectLiveParams {
    fn default() -> Self {
        Self { muted: false }
    }
}

/// "Mute static objects": while enabled, every input channel that is not
/// moving is muted — the bed, direct or virtualized, and every object at rest
/// — so only moving objects are heard. An object moves along a move's ramp
/// and for `hold_secs` after its end: a movement coded in steps rests between
/// two of them (30 to 130 ms apart in most streams). Being placed is not
/// moving. Transient, like a mute (`docs/persistence-policy.md`): never saved,
/// off at start; the hold is the client's to remember.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StaticObjectMute {
    pub enabled: bool,
    pub hold_secs: f32,
}

impl StaticObjectMute {
    /// The shortest hold: two blocks of the gain slew, below which a step
    /// would fade an object out and straight back in.
    pub const MIN_HOLD_SECS: f32 = 0.04;
    pub const MAX_HOLD_SECS: f32 = 5.0;
    /// Bridges most of the gaps between the steps of a movement.
    pub const DEFAULT_HOLD_SECS: f32 = 0.25;

    /// `hold_secs` clamped to its range (a non-finite one reads as the
    /// default).
    pub fn new(enabled: bool, hold_secs: f32) -> Self {
        let hold_secs = if hold_secs.is_finite() {
            hold_secs.clamp(Self::MIN_HOLD_SECS, Self::MAX_HOLD_SECS)
        } else {
            Self::DEFAULT_HOLD_SECS
        };
        Self { enabled, hold_secs }
    }
}

impl Default for StaticObjectMute {
    fn default() -> Self {
        Self {
            enabled: false,
            hold_secs: Self::DEFAULT_HOLD_SECS,
        }
    }
}

/// The box a source must sit in to be heard, in the normalised cube
/// (`x` left → right, `y` back → front, `z` floor → ceiling, each in
/// `[-1, 1]`). An input channel outside it is muted: an object at its
/// position, a bed channel at its speaker's. A side at its end of the cube
/// bounds nothing, so the full cube admits everything, sources beyond it
/// included. Transient, like a mute (`docs/persistence-policy.md`): never
/// saved, off at start.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SourceBounds {
    pub enabled: bool,
    pub min: [f32; 3],
    pub max: [f32; 3],
}

impl Default for SourceBounds {
    fn default() -> Self {
        Self {
            enabled: false,
            min: [-1.0; 3],
            max: [1.0; 3],
        }
    }
}

impl SourceBounds {
    /// `min`/`max` clamped to the cube, each pair in order (a non-finite
    /// value reads as its end of the cube).
    pub fn new(enabled: bool, min: [f32; 3], max: [f32; 3]) -> Self {
        let mut bounds = Self {
            enabled,
            min: [-1.0; 3],
            max: [1.0; 3],
        };
        for axis in 0..3 {
            let lo = if min[axis].is_finite() {
                min[axis].clamp(-1.0, 1.0)
            } else {
                -1.0
            };
            let hi = if max[axis].is_finite() {
                max[axis].clamp(-1.0, 1.0)
            } else {
                1.0
            };
            bounds.min[axis] = lo.min(hi);
            bounds.max[axis] = lo.max(hi);
        }
        bounds
    }

    /// Whether it mutes anything: enabled, with a side inside the cube.
    pub fn is_active(&self) -> bool {
        self.enabled
            && (self.min.iter().any(|&lo| lo > -1.0) || self.max.iter().any(|&hi| hi < 1.0))
    }

    /// Whether a source at `position` is heard. Ignores `enabled`: the render
    /// path asks only while [`Self::is_active`].
    #[inline]
    pub fn admits(&self, position: [f32; 3]) -> bool {
        (0..3).all(|axis| {
            (self.min[axis] <= -1.0 || position[axis] >= self.min[axis])
                && (self.max[axis] >= 1.0 || position[axis] <= self.max[axis])
        })
    }
}

/// Live-tunable parameters for a single output speaker.
#[derive(Clone)]
pub struct SpeakerLiveParams {
    /// Linear gain override (default 1.0 = unity).
    pub gain: f32,
    /// Mute flag — independent of `gain`; unmuting restores the stored value.
    pub muted: bool,
    /// Delay in milliseconds applied via a fractional delay line (default 0.0).
    pub delay_ms: f32,
}

impl Default for SpeakerLiveParams {
    fn default() -> Self {
        Self {
            gain: 1.0,
            muted: false,
            delay_ms: 0.0,
        }
    }
}

/// What the rest of the output does while a speaker test runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TestIsolation {
    /// Programme muted; only the test is heard. The default, because the point
    /// of the test is to hear one speaker on its own.
    #[default]
    TestOnly,
    /// Test summed on top of whatever is playing.
    WithProgramme,
    /// Programme muted AND every other speaker silenced, so nothing but the
    /// speaker under test produces sound — including any bleed from a bed
    /// channel routed elsewhere.
    TestOnlySoloSpeaker,
}

impl TestIsolation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TestOnly => "test_only",
            Self::WithProgramme => "with_programme",
            Self::TestOnlySoloSpeaker => "test_only_solo",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "test_only" | "solo" => Some(Self::TestOnly),
            "with_programme" | "with_program" | "mix" => Some(Self::WithProgramme),
            "test_only_solo" | "exclusive" => Some(Self::TestOnlySoloSpeaker),
            _ => None,
        }
    }
}

/// Which waveform an object test is made of.
///
/// One control, several stimuli, because they answer different questions:
/// continuous noise judges timbre, gated noise judges precision, a band judges
/// which cue is carrying the direction, a tone judges gain along a path. See
/// [`crate::object_test::signal`] for what each one exposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ObjectTestSignal {
    /// Continuous pink noise — the default, and the best broadband reference.
    #[default]
    PinkNoise,
    /// The same noise in short gated bursts, for onsets.
    PinkBursts,
    /// Pink noise below ~1.5 kHz: interaural time cues, essentially alone.
    PinkLow,
    /// Pink noise above ~3 kHz: level and spectral cues.
    PinkHigh,
    /// A third-octave around 8 kHz: the elevation band.
    PinkBand,
    /// A 500 Hz sine — a poor localiser and an excellent level meter.
    Tone,
    /// An impulse train, for comb filtering and pre-echo.
    Clicks,
    /// A WAV file chosen by the client, looped.
    Clip,
}

impl ObjectTestSignal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PinkNoise => "pink",
            Self::PinkBursts => "bursts",
            Self::PinkLow => "low",
            Self::PinkHigh => "high",
            Self::PinkBand => "band",
            Self::Tone => "tone",
            Self::Clicks => "clicks",
            Self::Clip => "clip",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "pink" | "pink_noise" | "noise" => Some(Self::PinkNoise),
            "bursts" | "pink_bursts" | "burst" => Some(Self::PinkBursts),
            "low" | "pink_low" | "lf" => Some(Self::PinkLow),
            "high" | "pink_high" | "hf" => Some(Self::PinkHigh),
            "band" | "pink_band" | "elevation" => Some(Self::PinkBand),
            "tone" | "sine" => Some(Self::Tone),
            "clicks" | "click" | "impulse" => Some(Self::Clicks),
            "clip" | "file" | "wav" => Some(Self::Clip),
            _ => None,
        }
    }
}

/// A running per-speaker test signal.
///
/// Deliberately carries no timing: how long a test lasts is a UI policy (hold,
/// fixed burst, toggle), so Studio owns the clock and simply clears this when
/// the test should stop. The renderer keeps only a safety cap, so a client that
/// dies mid-test cannot leave noise playing forever.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpeakerTest {
    /// Index into the layout of the speaker under test.
    pub speaker_idx: usize,
    /// Peak amplitude of the test signal, linear. The renderer guarantees the
    /// injected contribution never exceeds `±level`, so `1.0` is exactly full
    /// scale and anything below it cannot clip on its own.
    ///
    /// Peak, not RMS: the number exists to answer "will this clip", and only a
    /// peak figure does. Treating it as RMS against the unit-RMS pink-noise
    /// generator is what made a -6 dBFS test render peaks near +6 dBFS.
    pub level: f32,
    pub isolation: TestIsolation,
}

/// A running object test signal: pink noise placed at a position in the room
/// and panned there by the active render backend.
///
/// The complement to [`SpeakerTest`]. A speaker test asks "what does this
/// speaker do"; an object test asks "where does the renderer put a source I
/// place here" — so it deliberately goes through the live backend's gain query
/// rather than writing into one channel, and hears whatever out-of-hull mode,
/// distance model and spread are currently configured.
///
/// Like [`SpeakerTest`] it carries no timing: the trigger policy is Studio's,
/// and the renderer keeps only a safety cap.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ObjectTest {
    /// Where the source sits, in ADM Cartesian coordinates.
    /// x ∈ [-1, 1] left/right · y ∈ [-1, 1] back/front · z ∈ [-1, 1] floor/ceiling.
    ///
    /// Changing this must NOT restart the signal — moving a source is the whole
    /// point of the tool, and a restart on every drag would click. The renderer
    /// keeps position out of the generator's identity and ramps the gains
    /// instead, so the noise runs continuously while the object moves.
    pub position: [f32; 3],
    /// Object spatial extent per axis (w, d, h), each in [0, 1].
    /// `[0, 0, 0]` is a point source, which is what a placement test wants by
    /// default — it makes the backend's positioning audible with nothing
    /// smeared across it.
    pub size: [f32; 3],
    /// Peak amplitude, linear — same contract as [`SpeakerTest::level`]: the
    /// injected contribution never exceeds `±level`, so `1.0` is full scale.
    ///
    /// The bound survives panning because a backend's gains are power-normalised
    /// (`Σ g² = 1`, so every `g ≤ 1`): clamping the mono noise to `±level`
    /// before it is panned bounds every speaker's share of it too.
    pub level: f32,
    /// What the programme does during the test. `TestOnlySoloSpeaker` has no
    /// meaning here — an object has no one speaker to solo — and is treated as
    /// [`TestIsolation::TestOnly`].
    pub isolation: TestIsolation,
    /// Which waveform to place there.
    ///
    /// Changing it *does* restart the signal, unlike moving the source: it is a
    /// deliberate "try that again with something else", and the ear expects the
    /// new stimulus to start at its beginning.
    pub signal: ObjectTestSignal,
}

/// The axis an object test orbits around.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum RotationAxis {
    /// Left/right axis: the circle stands in the back-front / floor-ceiling plane.
    X,
    /// Back/front axis: the circle stands in the floor-ceiling / left-right plane.
    Y,
    /// Floor/ceiling axis: a horizontal circle. The default, and the one a
    /// listener reads most easily — the classic "around the room" sweep.
    #[default]
    Z,
    /// An arbitrary axis, given as a direction in the usual ADM angles.
    Free {
        azimuth_deg: f32,
        elevation_deg: f32,
    },
}

impl RotationAxis {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::X => "x",
            Self::Y => "y",
            Self::Z => "z",
            Self::Free { .. } => "free",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "x" => Some(Self::X),
            "y" => Some(Self::Y),
            "z" => Some(Self::Z),
            "free" => Some(Self::Free {
                azimuth_deg: 0.0,
                elevation_deg: 0.0,
            }),
            _ => None,
        }
    }

    /// The axis, plus two unit vectors spanning the plane the object circles in.
    ///
    /// Returned together because they have to agree: `(u, v, axis)` is
    /// right-handed, so a rising phase always turns the same way about the axis
    /// whichever variant this is.
    pub fn frame(self) -> ([f32; 3], [f32; 3], [f32; 3]) {
        match self {
            // For the canonical axes the plane vectors are picked so the circle
            // starts where a reader expects: about Z (a horizontal circle),
            // phase 0 is out to the right and the source turns towards the front.
            Self::X => ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]),
            Self::Y => ([0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
            Self::Z => ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
            Self::Free {
                azimuth_deg,
                elevation_deg,
            } => {
                let (x, y, z) =
                    omniphony_geometry::f32::from_spherical(azimuth_deg, elevation_deg, 1.0);
                let axis = [x, y, z];
                // Any pair perpendicular to the axis will do. Seeding from
                // whichever world axis is *least* aligned with it keeps the
                // cross product well away from zero — which is exactly what a
                // fixed seed would hit when the user points the axis at it.
                let seed = if axis[2].abs() < 0.9 {
                    [0.0, 0.0, 1.0]
                } else {
                    [1.0, 0.0, 0.0]
                };
                let u = normalize(cross(seed, axis));
                let v = normalize(cross(axis, u));
                (axis, u, v)
            }
        }
    }
}

use omniphony_geometry::f32::vec3::cross;

fn normalize(v: [f32; 3]) -> [f32; 3] {
    omniphony_geometry::f32::vec3::try_normalize(v, 1e-6).unwrap_or([1.0, 0.0, 0.0])
}

/// An orbit applied to the object test's placed position.
///
/// Advanced by the renderer rather than driven by the client, deliberately. The
/// point of this test is to judge how smoothly the panning moves, and a client
/// stepping it over OSC would hand that judgement to the UI thread's worst
/// moment: one long layout or a throttled timer and the orbit stutters, which a
/// listener would blame on the renderer. Advancing it on the block clock makes
/// the motion a property of the signal instead of of the window manager.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ObjectTestRotation {
    pub axis: RotationAxis,
    /// Radius of the circle in ADM units. `0` means no rotation, which is why
    /// this needs no separate on/off flag.
    ///
    /// A radius rather than a diameter because that is the number the geometry
    /// is stated in: the distance from the centre to a room corner is √3, to a
    /// vertical edge √2, and those are the sizes worth reaching for.
    pub radius: f32,
    /// Seconds per revolution.
    pub period_s: f32,
}

impl Default for ObjectTestRotation {
    fn default() -> Self {
        Self {
            axis: RotationAxis::Z,
            radius: 0.0,
            period_s: 4.0,
        }
    }
}

impl ObjectTestRotation {
    /// Whether this actually moves anything.
    pub fn is_active(&self) -> bool {
        self.radius > 0.0 && self.period_s > 0.0
    }

    /// Where the source sits `phase_turns` into the orbit, given its placed
    /// position.
    ///
    /// Clamped per axis to the room — the literal reading of "keep it inside
    /// the room", and the one that keeps the requested radius honest.
    ///
    /// The cost is a change of shape, not of motion. Clamping acts on each axis
    /// separately, so a circle centred near a wall keeps sweeping the axes that
    /// still fit: it becomes a D, running straight along the wall for that part
    /// of the turn instead of arcing through it. Measured on a circle of radius
    /// 1 centred at x = 0.9, 47% of the turn runs along the wall and the source
    /// never once stops. The alternative — shrinking the radius until the circle
    /// fits — would quietly hand back a smaller circle than the one asked for.
    ///
    /// This is the speaker frame's orbit ([`OrbitFrame::Room`]); see
    /// [`Self::position_in`] for the headphone frames.
    pub fn position_at(&self, base: [f32; 3], phase_turns: f32) -> [f32; 3] {
        self.position_in(base, phase_turns, OrbitFrame::Room)
    }

    /// Where the source sits `phase_turns` into the orbit, in the frame the
    /// output reads positions in (#892).
    ///
    /// - [`OrbitFrame::Room`]: the circle in room coordinates, clamped per
    ///   axis ([`Self::position_at`]). The speakers pan inside the room.
    /// - [`OrbitFrame::Cube`]: the same circle, not clamped. The direct
    ///   headphone path reads a direction and a distance straight off the
    ///   position, beyond the walls too, so a radius past the room stays a
    ///   circle instead of running along the walls as a rounded square.
    /// - [`OrbitFrame::Sphere`]: the circle drawn where it is heard, round the
    ///   heard position of `base`, and stored as the sphere reading's inverse,
    ///   the way a pose stated as an angle is. A circle in room coordinates
    ///   is not one under the reading: its diagonals are inside the room, so
    ///   a radius-1 orbit dipped to 0.71 between the walls.
    ///
    /// One `sin_cos`, plus one reading and its inverse on the sphere; no
    /// allocation.
    pub fn position_in(&self, base: [f32; 3], phase_turns: f32, frame: OrbitFrame) -> [f32; 3] {
        if !self.is_active() {
            return base;
        }
        let (_, u, v) = self.axis.frame();
        let (s, c) = (phase_turns * std::f32::consts::TAU).sin_cos();
        let r = self.radius;
        let centre = match frame {
            OrbitFrame::Sphere => omniphony_geometry::f32::sphere_reading(base),
            OrbitFrame::Room | OrbitFrame::Cube => base,
        };
        let mut out = [0.0f32; 3];
        for i in 0..3 {
            out[i] = centre[i] + r * (u[i] * c + v[i] * s);
        }
        match frame {
            OrbitFrame::Room => out.map(|value| value.clamp(-1.0, 1.0)),
            OrbitFrame::Cube => out,
            OrbitFrame::Sphere => omniphony_geometry::f32::inverse_sphere_reading(out),
        }
    }
}

/// The frame the object test's orbit is drawn in: the frame the output reads
/// positions in ([`ObjectTestRotation::position_in`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrbitFrame {
    /// The speakers, and the headphone paths that pan on loudspeakers (a
    /// virtual room, a BRIR set): room coordinates, inside the room.
    Room,
    /// The direct headphone path reading the cube: room coordinates, beyond
    /// the walls too.
    Cube,
    /// The direct headphone path reading the listener's sphere.
    Sphere,
}

/// Per-speaker live params seeded from a layout: the configured delays and
/// output gains (mutes are transient and start unmuted). Shared by renderer
/// construction, a layout replacement and the live profile switch so they
/// cannot drift.
pub fn speaker_live_from_layout(
    layout: &crate::speaker_layout::SpeakerLayout,
) -> std::collections::HashMap<usize, SpeakerLiveParams> {
    let mut speakers = std::collections::HashMap::new();
    for (idx, spk) in layout.speakers.iter().enumerate() {
        if spk.delay_ms != 0.0 || spk.gain_db != 0.0 {
            speakers.insert(idx, speaker_live_seed(spk));
        }
    }
    speakers
}

/// The live params a layout's speaker seeds: its delay and output gain,
/// unmuted. What the snapshot shows for a speaker without a live entry of
/// its own, and what a Save writes for it; a live entry made for it starts
/// from these, so that setting one of its params neither resets the others
/// nor is compared with defaults the snapshot never showed.
pub fn speaker_live_seed(speaker: &crate::speaker_layout::Speaker) -> SpeakerLiveParams {
    SpeakerLiveParams {
        delay_ms: speaker.delay_ms.max(0.0),
        gain: speaker_gain_linear(speaker.gain_db),
        ..Default::default()
    }
}

/// Quietest output gain a layout stores, in dB: a speaker turned fully down
/// saves as this rather than as negative infinity.
pub const SPEAKER_GAIN_FLOOR_DB: f32 = -120.0;

/// The loudest linear gain any control sets, master or speaker, whatever
/// the address, the representation (linear, dB) or the path (dedicated,
/// generic option, batch, layout, config): 4 (+12 dB). Above it a client
/// could drive every output as hard as a float carries, into the speakers
/// and the listener's ears.
pub const MAX_LINEAR_GAIN: f32 = 4.0;

/// [`MAX_LINEAR_GAIN`] in dB, as a layout's `gain_db` stores it.
pub const MAX_GAIN_DB: f32 = 12.041_2;

/// Whether `gain` (linear) is one a control may set: finite, not negative
/// (a polarity flip is never what a gain control means), at most
/// [`MAX_LINEAR_GAIN`]. The one rule every gain path applies.
pub fn is_settable_gain(gain: f32) -> bool {
    gain.is_finite() && (0.0..=MAX_LINEAR_GAIN).contains(&gain)
}

/// A live linear speaker gain as the layout's `gain_db`, to 0.1 dB (the
/// resolution Studio edits it at).
pub fn speaker_gain_db(gain: f32) -> f32 {
    if gain <= 0.0 || !gain.is_finite() {
        return SPEAKER_GAIN_FLOOR_DB;
    }
    let db = (20.0 * gain.log10()).max(SPEAKER_GAIN_FLOOR_DB);
    (db * 10.0).round() / 10.0
}

/// A layout's `gain_db` as the live linear speaker gain.
/// Never above [`MAX_LINEAR_GAIN`], whatever the file says.
pub fn speaker_gain_linear(gain_db: f32) -> f32 {
    if gain_db <= SPEAKER_GAIN_FLOOR_DB {
        0.0
    } else {
        10.0_f32
            .powf(gain_db.min(MAX_GAIN_DB) / 20.0)
            .min(MAX_LINEAR_GAIN)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CartesianEvaluationParams {
    pub x_size: usize,
    pub y_size: usize,
    pub z_size: usize,
    pub z_neg_size: usize,
}

#[derive(Clone, Copy, Default)]
pub struct PolarEvaluationParams {
    pub azimuth_values: i32,
    pub elevation_values: i32,
    pub distance_res: i32,
    pub distance_max: f32,
}

impl PolarEvaluationParams {
    /// The azimuth step of its cells, in whole degrees; `None` without cells.
    pub(crate) fn azimuth_step_deg(&self) -> Option<i32> {
        (self.azimuth_values > 0)
            .then(|| ((360.0f32 / self.azimuth_values as f32).round() as i32).clamp(1, 360))
    }

    /// The elevation step of its cells over the 180° (`negative_z`) or the
    /// 90° rendered, in whole degrees; `None` without cells.
    pub(crate) fn elevation_step_deg(&self, negative_z: bool) -> Option<i32> {
        let span = if negative_z { 180 } else { 90 };
        (self.elevation_values > 0)
            .then(|| ((span as f32 / self.elevation_values as f32).round() as i32).clamp(1, span))
    }
}

#[derive(Clone, Copy, Default)]
pub struct EvaluationLiveParams {
    pub mode: LiveEvaluationMode,
    pub position_interpolation: bool,
    pub cartesian: CartesianEvaluationParams,
    pub polar: PolarEvaluationParams,
    /// Number of object-size intervals to precompute (0 = single table, the
    /// default; `N` ⇒ `N + 1` size tables interpolated at read time). Applies to
    /// both precomputed modes; ignored for backends without `supports_event_size`.
    pub object_size_intervals: usize,
    /// Positions below the floor keep their negative z (else they are
    /// clamped onto it). Baked into the gain models.
    pub allow_negative_z: bool,
    /// Where the grid (mode, Cartesian cells, negative z) comes from
    /// (`render.evaluation_grid`, see [`crate::evaluation_grid`]).
    pub source: crate::evaluation_grid::EvaluationGridSource,
    /// The grid the active bridge hints, once known: the grid itself while
    /// it follows the bridge, published either way.
    pub bridge_hint: Option<crate::evaluation_grid::EvaluationGrid>,
    /// Which loaded bridge hints it, in load order.
    pub bridge_index: Option<usize>,
}

pub use crate::render_backend::{BarycenterLiveParams, ExperimentalDistanceLiveParams};

/// Runtime tuning parameters for the hybrid backend, which blends two concrete
/// backends ("external"/"internal") as a function of normalised distance.
#[derive(Debug, Clone)]
pub struct HybridLiveParams {
    /// Backend id mixed in at ratio = 1 (cube surface end of the curve).
    pub external_backend_id: String,
    /// Backend id mixed in at ratio = 0 (centre end of the curve).
    pub internal_backend_id: String,
    /// Editable blend curve: `(normalised_distance, ratio)` control points,
    /// ratio = weight of the external backend.
    pub curve: Vec<[f32; 2]>,
    /// Curve smoothing in `[0, 1]`: 0 = piecewise-linear, 1 = full spline.
    pub curve_smoothing: f32,
    /// Metric used to reduce a position to the (normalised) blend distance.
    /// Chebyshev (default) reaches 1 on the cube surface; spherical reaches √3
    /// at a corner.
    pub metric: crate::spatial_vbap::DistanceMetric,
}

/// The scalars from the option registry, which declares them.
impl Default for HybridLiveParams {
    fn default() -> Self {
        use crate::options::nested_defaults;
        Self {
            external_backend_id: nested_defaults::hybrid_external_backend.to_string(),
            internal_backend_id: nested_defaults::hybrid_internal_backend.to_string(),
            curve: vec![[0.0, 0.0], [1.0, 1.0]],
            curve_smoothing: nested_defaults::hybrid_curve_smoothing,
            metric: nested_defaults::hybrid_metric,
        }
    }
}

/// Live-tunable rendering parameters.
///
/// Written by the control threads (OSC listener, config seeding), read
/// lock-free by the render thread through [`LiveCell`]. `Clone` because a
/// write edits a copy and publishes it. `Default` is a blank state with no
/// renderer behind it (no speakers, the declared options at their
/// defaults): a scratch for code that edits a config through the option
/// rows (`options::store_client_values`), never what a renderer starts with.
#[derive(Clone, Default)]
pub struct LiveParams {
    /// The options declared in `options::declared` (one field per option,
    /// defaulted from its row).
    pub options: crate::options::DeclaredOptions,

    /// Master output gain, linear scale (1.0 = unity, 0.5 ≈ −6 dB).
    pub master_gain: f32,

    /// Per-object live parameters (mute).
    /// Absent entries use `ObjectLiveParams::default()` (muted=false).
    pub objects: HashMap<usize, ObjectLiveParams>,

    /// The box sources must sit in to be heard (transient, like the mutes).
    pub source_bounds: SourceBounds,

    /// "Mute static objects": only what moves is heard (transient, like the
    /// mutes).
    pub static_objects: StaticObjectMute,

    /// Minimum spread applied when the object spread value is 0.0.
    pub spread_min: f32,

    /// Maximum spread applied when the object spread value is 1.0.
    pub spread_max: f32,

    /// Derive spread from distance rather than from object spread metadata.
    pub spread_from_distance: bool,

    /// Distance (normalised) at which spread reaches 0.0.
    pub spread_distance_range: f32,

    /// Curve exponent for the distance-based spread formula.
    pub spread_distance_curve: f32,

    /// Reduction policy applied to the per-event 3-D object size triplet
    /// (w, d, h) to derive a scalar spread for backends that consume it.
    pub size_to_spread_mode: crate::render_backend::SizeToSpreadMode,

    /// Requested spatial render backend identifier.
    pub backend_id: String,

    /// Requested evaluation parameters for the current gain model.
    pub evaluation: EvaluationLiveParams,

    /// Distance attenuation model currently applied by the renderer.
    pub distance_model: crate::spatial_vbap::DistanceModel,

    /// Metric (spherical / chebyshev) used to reduce a position to a scalar
    /// distance for the distance model stage.
    pub distance_model_metric: crate::spatial_vbap::DistanceMetric,

    /// Metric (spherical / chebyshev) used by the distance diffuse stage.
    pub distance_diffuse_metric: crate::spatial_vbap::DistanceMetric,

    /// Per-speaker live parameters: gain, mute, delay.
    /// Absent entries use `SpeakerLiveParams::default()` (gain=1.0, muted=false, delay=0 ms).
    pub speakers: HashMap<usize, SpeakerLiveParams>,

    /// Per-output correction filters (`output_correction`), seeded from the
    /// layout's `correction_filter` entries like [`Self::speakers`] is from
    /// its gains and delays. The on/off switch is the `output_correction`
    /// option.
    pub output_filters: crate::output_correction::OutputFilters,

    /// Correction filters handed over as samples (the measurement protocol's
    /// `set_output_filters`) and not saved yet, by speaker name. They take
    /// the place of a speaker's `correction_filter` in [`Self::output_filters`]
    /// (`OutputFilters::for_layout`); a Save writes them to files and empties
    /// this, a Reload or a profile switch drops them.
    pub inline_filters: crate::output_correction::InlineFilters,

    /// Speaker test signal, `None` when no test is running. Transient by
    /// design: never persisted to the config, and cleared on a fresh start, so
    /// a saved session can never come up making noise.
    pub speaker_test: Option<SpeakerTest>,

    /// Object test signal, `None` when no test is running. Transient exactly
    /// like [`Self::speaker_test`], and independent of it: the two can run at
    /// once, which is the direct way to compare a rendered position against the
    /// speaker it should be favouring.
    pub object_test: Option<ObjectTest>,

    /// Orbit applied to the object test's placed position. Kept beside
    /// `object_test` rather than inside it because the two change on completely
    /// different clocks: the position is re-sent on every pointer move while
    /// dragging, and folding the orbit into that message would mean re-stating
    /// it hundreds of times a second — or losing it once. Transient like the
    /// test itself. A diameter of 0 means no rotation.
    pub object_test_rotation: ObjectTestRotation,

    /// The clip [`ObjectTestSignal::Clip`] plays, once a client has chosen one.
    ///
    /// Beside `object_test` rather than inside it for two reasons: it would make
    /// that `Copy` struct own a heap allocation the render path copies every
    /// frame, and the file is chosen once while the test message is re-sent on
    /// every pointer move. Behind an `Arc` so swapping clips never blocks the
    /// render thread on a deallocation.
    pub object_test_clip: Option<std::sync::Arc<crate::object_test::ObjectTestClip>>,

    /// Idle-feed arm generation for the speaker-test pane: 0 = off, and every
    /// arm message bumps it, so the decode loop can refresh its keepalive
    /// deadline on each re-arm even though the armed state itself does not
    /// change. While armed (and while either test runs), the decode loop
    /// fabricates silence input frames when no real input is flowing, keeping
    /// the whole output chain warm so a test is audible immediately. Serves the
    /// speaker test and the object test alike — the address keeps its original
    /// name, but the feed is not specific to either. Transient like
    /// `speaker_test`: never persisted, cleared on a fresh start.
    pub speaker_test_idle_feed_gen: u64,

    /// Room proportions `[width, length, height]` used to scale ADM coordinates
    /// before VBAP panning.  Updated live via `/omniphony/control/room_ratio`.
    pub room_ratio: [f32; 3],

    /// Rear depth ratio used by the non-linear depth warp (`depth < 0`) for object rendering.
    /// Updated live via `/omniphony/control/room_ratio_rear`.
    pub room_ratio_rear: f32,

    /// Lower height ratio used for negative Z coordinates.
    /// Updated live via `/omniphony/control/room_ratio_lower`.
    pub room_ratio_lower: f32,

    /// Blend position for depth warp center ratio (0.0 = rear, 1.0 = front).
    /// Updated live via `/omniphony/control/room_ratio_center_blend`.
    pub room_ratio_center_blend: f32,

    /// Raw dialogue_level value extracted from the bitstream (dBFS, e.g. −27).
    /// `None` until the first major_sync is decoded.
    /// Written by `SpatialRenderer::set_loudness`; read by the OSC sender
    /// to compute and broadcast the applied gain.
    pub dialogue_level: Option<i8>,

    /// Enable distance-based mirrored diffuse blending.
    ///
    /// When active, each object's VBAP gains are blended with the gains of a
    /// mirror image of its position, selected by `distance_diffuse_mirror_axes`.
    /// The mix is controlled by the ADM distance (pre-room_ratio):
    ///   - dist = 0  →  50 % direct + 50 % mirror  (iso-energy weights: √0.5 each)
    ///   - dist ≥ `distance_diffuse_threshold`  →  100 % direct
    pub use_distance_diffuse: bool,

    /// ADM distance at which the blend reaches 100 % direct.  Default: 1.0.
    pub distance_diffuse_threshold: f32,

    /// Curve exponent applied to the normalised distance before computing the
    /// blend weight.  1.0 = linear, < 1 = fast-near, > 1 = slow-near.  Default: 1.0.
    pub distance_diffuse_curve: f32,

    /// ADM axes negated to build the diffuse mirror image.  Default `xy`, the
    /// half-turn about the vertical axis the stage has always used; `y` alone
    /// mirrors front/back, `xyz` inverts through the origin.  Updated live via
    /// `/omniphony/control/distance_diffuse/mirror_axes`.
    pub distance_diffuse_mirror_axes: crate::spatial_vbap::MirrorAxes,

    /// Runtime tuning parameters for the hybrid backend.
    pub hybrid: HybridLiveParams,

    /// Binaural (headphone) output stage parameters. When
    /// `binaural.output_mode == OutputMode::Binaural`, the renderer bypasses the
    /// speaker/VBAP path and emits a 2-channel frame instead.
    pub binaural: BinauralLiveParams,

    /// How channel-based (non-object) content is rendered. Only consulted for
    /// streams that carry no spatial objects; object streams ignore it. Read
    /// identically by the CLI/spdif decode path and the embedded mpv host. This
    /// is an internal/host override, not a Studio or persistent live option.
    pub channel_render_mode: ChannelRenderMode,

    /// Where fixed channels go, per source family (consulted only when
    /// `channel_render_mode == Spatial`): each family's mode — sphere, room
    /// or manual — and its entries (`spatialize` virtual/direct, `gain_db`
    /// trim, and the pose in manual mode). See `crate::placement`.
    /// Live-tunable via the `placement` OSC controls.
    pub placement: crate::placement::PlacementState,
}

impl LiveParams {
    pub fn set_evaluation_mode(&mut self, mode: LiveEvaluationMode) {
        self.evaluation.mode = mode;
    }

    pub fn backend_id(&self) -> &str {
        self.backend_id.as_str()
    }

    pub fn requested_evaluation_mode(&self) -> LiveEvaluationMode {
        self.evaluation.mode
    }

    /// Whether the loudness correction assumes a dialogue level of the
    /// streams that state none.
    pub fn assumes_dialogue_level(&self) -> bool {
        self.options.use_loudness && self.options.assume_dialogue_level
    }

    /// The level it assumes of the one playing; `None` once it states its own.
    pub fn assumed_dialogue_level(&self) -> Option<f32> {
        (self.assumes_dialogue_level() && self.dialogue_level.is_none())
            .then_some(self.options.assumed_dialogue_level_db)
    }
}

/// The room warp a position goes through before it is panned: the ratios
/// the live params carry for it, taken together so a reader has one value
/// instead of four. Both ends of a render read the same one — the layout's
/// cartesian speakers are placed with it when a topology is built
/// ([`RenderTopology::room`]) and every object follows it per frame — so
/// the stage pans in one room. For the editable layout it is the live room;
/// for a BRIR set's loudspeakers, the measured room they stand in
/// ([`crate::binaural::brir::MeasuredRoom`]), which the user's room cannot
/// describe.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoomRatios {
    /// `[width, front, height]`.
    pub ratio: [f32; 3],
    pub rear: f32,
    pub lower: f32,
    pub center_blend: f32,
}

impl RoomRatios {
    /// The unit cube: no warp at all.
    pub const UNIT: Self = Self {
        ratio: [1.0, 1.0, 1.0],
        rear: 1.0,
        lower: 1.0,
        center_blend: 0.0,
    };

    /// The user's room, as the live params hold it.
    pub fn of_live(live: &LiveParams) -> Self {
        Self {
            ratio: live.room_ratio,
            rear: live.room_ratio_rear,
            lower: live.room_ratio_lower,
            center_blend: live.room_ratio_center_blend,
        }
    }

    /// Room warp of a normalized position
    /// ([`omniphony_geometry::f32::room_scaled_position`]).
    #[inline]
    pub fn scale(&self, position: [f32; 3]) -> [f32; 3] {
        omniphony_geometry::f32::room_scaled_position(
            position,
            self.ratio,
            self.rear,
            self.lower,
            self.center_blend,
        )
    }

    /// Inverse room warp of a real ADM position, clamped into the normalized
    /// cube ([`omniphony_geometry::f32::inverse_room_scaled_position`]).
    #[inline]
    pub fn inverse(&self, position: [f32; 3]) -> [f32; 3] {
        omniphony_geometry::f32::inverse_room_scaled_position(
            position,
            self.ratio,
            self.rear,
            self.lower,
            self.center_blend,
        )
    }

    /// Inverse room warp of a position that states a direction — a pose
    /// placed by angle — kept on that direction when it reaches past a wall
    /// of a room smaller than its radius, which the clamping [`Self::inverse`]
    /// would bend ([`omniphony_geometry::f32::inverse_room_scaled_direction`]).
    #[inline]
    pub fn inverse_direction(&self, position: [f32; 3]) -> [f32; 3] {
        omniphony_geometry::f32::inverse_room_scaled_direction(
            position,
            self.ratio,
            self.rear,
            self.lower,
            self.center_blend,
        )
    }
}

/// What the output in force does to a normalized position on its way to
/// the listener. A pose stated as an angle (a Sphere direction, a polar
/// placement entry) is stored as the position that comes out of it at that
/// angle, so it has to be the warp that is actually applied downstream:
/// pre-compensating a direct binaural pose for the live room left it warped,
/// `L` at −49° instead of −30° in the default room (#781), and a measured
/// room's pose for the user's room moved it off its loudspeaker (#803).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OutputWarp {
    /// The room warp of the speaker stage, which the cascaded binaural mode
    /// also pans through: the room `topology` pans in. The direct binaural
    /// path reads the direction straight off the position, in the unit cube:
    /// [`RoomRatios::UNIT`], no warp at all.
    Room(RoomRatios),
    /// The direct binaural path reading positions on the listener's sphere
    /// ([`BinauralLiveParams::reads_on_sphere`]).
    Sphere,
}

impl OutputWarp {
    /// No warp: the position is the direction.
    pub const NONE: Self = Self::Room(RoomRatios::UNIT);

    /// The warp of the output the live params select.
    pub fn for_output(live: &LiveParams, topology: &RenderTopology) -> Self {
        if live.binaural.reads_on_sphere() {
            Self::Sphere
        } else if live.binaural.renders_direct() {
            Self::NONE
        } else {
            Self::Room(topology.room)
        }
    }

    /// The normalized position that this warp brings out in the direction of
    /// `position`, a real ADM position stating a direction and a radius:
    /// [`RoomRatios::inverse_direction`] for a room,
    /// [`omniphony_geometry::f32::inverse_sphere_reading_direction`] for the
    /// sphere. Either way a radius that reaches past the room is drawn back
    /// into it along its direction.
    #[inline]
    pub fn inverse_direction(&self, position: [f32; 3]) -> [f32; 3] {
        match self {
            Self::Room(room) => room.inverse_direction(position),
            Self::Sphere => omniphony_geometry::f32::inverse_sphere_reading_direction(position),
        }
    }
}

impl From<RoomRatios> for OutputWarp {
    fn from(room: RoomRatios) -> Self {
        Self::Room(room)
    }
}

/// What a headphone render with a BRIR source pans onto
/// ([`RendererControl::brir_layout`]): the set's loudspeakers as a layout,
/// placed as fractions of the measured room, and that room as the stage's
/// warp.
#[derive(Clone, Debug, PartialEq)]
pub struct BrirLayout {
    pub layout: SpeakerLayout,
    pub room: RoomRatios,
    pub measured: crate::binaural::brir::MeasuredRoom,
}

/// Parse a `"width,length,height"` string into `[f32; 3]`.
/// Returns `[1.0, 1.0, 1.0]` on any parse error.
pub fn parse_room_ratio(s: &str) -> [f32; 3] {
    let parts: Vec<f32> = s.split(',').filter_map(|p| p.trim().parse().ok()).collect();
    if parts.len() == 3 {
        [parts[0], parts[1], parts[2]]
    } else {
        [1.0, 1.0, 1.0]
    }
}

#[derive(Debug, Clone, Copy)]
pub struct VbapModelRebuildParams {
    pub az_res_deg: i32,
    pub el_res_deg: i32,
    pub spread_resolution: f32,
    pub distance_max: f32,
    pub allow_negative_z: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct BackendRebuildParams {
    pub backend_id: &'static str,
    pub preferred_evaluation_mode: PreferredEvaluationMode,
    pub allow_negative_z: bool,
    pub vbap: Option<VbapModelRebuildParams>,
}

impl BackendRebuildParams {
    pub fn preferred_evaluation_mode(&self) -> PreferredEvaluationMode {
        self.preferred_evaluation_mode
    }
}

/// The evaluation layer's build config: the request template carries `room`,
/// the room the topology being planned pans in, so a sampled table reads
/// its positions in the room its speakers were placed in.
pub(crate) fn evaluation_build_config_from_live(
    live: &LiveParams,
    room: RoomRatios,
    allow_negative_z: bool,
) -> EvaluationBuildConfig {
    EvaluationBuildConfig {
        request_template: RenderRequest {
            adm_position: [0.0, 0.0, 0.0],
            event_size: [0.0, 0.0, 0.0],
            room_ratio: room.ratio,
            room_ratio_rear: room.rear,
            room_ratio_lower: room.lower,
            room_ratio_center_blend: room.center_blend,
            use_distance_diffuse: live.use_distance_diffuse,
            distance_diffuse_threshold: live.distance_diffuse_threshold,
            distance_diffuse_curve: live.distance_diffuse_curve,
            diffuse_mirror_axes: live.distance_diffuse_mirror_axes,
            distance_model: live.distance_model,
        },
        position_interpolation: live.evaluation.position_interpolation,
        cartesian: crate::render_backend::CartesianEvaluationConfig {
            x_size: live.evaluation.cartesian.x_size.max(1) + 1,
            y_size: live.evaluation.cartesian.y_size.max(1) + 1,
            z_size: live.evaluation.cartesian.z_size.max(1) + 1,
            z_neg_size: live.evaluation.cartesian.z_neg_size,
        },
        polar: crate::render_backend::PolarEvaluationConfig {
            azimuth_values: live.evaluation.polar.azimuth_values.max(2) as usize,
            elevation_values: live.evaluation.polar.elevation_values.max(2) as usize,
            distance_values: live.evaluation.polar.distance_res.max(1) as usize + 1,
            distance_max: live.evaluation.polar.distance_max.max(0.01),
            allow_negative_z,
        },
        distance_model_metric: live.distance_model_metric,
        distance_diffuse_metric: live.distance_diffuse_metric,
        object_size_intervals: live.evaluation.object_size_intervals,
        object_size_mode: live.size_to_spread_mode,
    }
}

/// The distance settings a topology's gain model and tables were built with:
/// the attenuation model and the metric it measures with, and the distance
/// diffuse with its own metric. The metrics are baked into the gain model,
/// while the model and the diffuse go on every request, so a request must
/// carry those of the topology whose gains evaluate it, and a band engine
/// is built with its topology's ([`Self::pin`]), not with the live params
/// as they stand when the worker gets to it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DistanceSettings {
    pub model: crate::spatial_vbap::DistanceModel,
    pub model_metric: crate::spatial_vbap::DistanceMetric,
    pub diffuse: bool,
    pub diffuse_threshold: f32,
    pub diffuse_curve: f32,
    pub diffuse_mirror_axes: crate::spatial_vbap::MirrorAxes,
    pub diffuse_metric: crate::spatial_vbap::DistanceMetric,
}

impl DistanceSettings {
    /// The settings `config` builds with.
    pub fn of(config: &EvaluationBuildConfig) -> Self {
        let request = &config.request_template;
        Self {
            model: request.distance_model,
            model_metric: config.distance_model_metric,
            diffuse: request.use_distance_diffuse,
            diffuse_threshold: request.distance_diffuse_threshold,
            diffuse_curve: request.distance_diffuse_curve,
            diffuse_mirror_axes: request.diffuse_mirror_axes,
            diffuse_metric: config.distance_diffuse_metric,
        }
    }

    /// Make `config` build with these settings.
    pub fn pin(self, config: &mut EvaluationBuildConfig) {
        let request = &mut config.request_template;
        request.distance_model = self.model;
        request.use_distance_diffuse = self.diffuse;
        request.distance_diffuse_threshold = self.diffuse_threshold;
        request.distance_diffuse_curve = self.diffuse_curve;
        request.diffuse_mirror_axes = self.diffuse_mirror_axes;
        config.distance_model_metric = self.model_metric;
        config.distance_diffuse_metric = self.diffuse_metric;
    }
}

/// Immutable render-time snapshot published atomically to the audio thread.
///
/// This is the only topology state the renderer should consume during a frame:
/// the speaker layout, the backend built for that layout, and the derived
/// mappings that tie both together.
pub struct RenderTopology {
    pub speaker_layout: SpeakerLayout,
    /// The backend built for `speaker_layout`. In a topology published on the
    /// control it samples no gain table (see
    /// [`crate::render_backend::wrap_unsampled_engine`]): it names the backend
    /// and the effective evaluation mode, and carries the decorated model a
    /// recompute reuses. Audio gains come from the speaker stage's band
    /// engines, each a topology of its own built with
    /// [`crate::backend_registry::TopologyBuildPlan::build_band_topology_reusing`].
    pub backend: Arc<PreparedRenderEngine>,
    pub backend_to_speaker_mapping: Option<Vec<usize>>,
    /// Per-label speaker lookup for the channel-routing table (re-resolved on
    /// every topology rebuild, so stored labels survive layout swaps).
    pub label_to_speaker: HashMap<bridge_api::RChannelLabel, usize>,
    pub num_speakers: usize,
    pub num_spatializable: usize,
    /// The `RendererControl::geometry_generation` this topology's gain models were
    /// built at. A recompute whose generation matches can reuse `backend`'s
    /// decorated model instead of re-triangulating. Defaults to 0 (initial build).
    pub geometry_generation: u64,
    /// The backend id whose plan built `backend`'s gain model. Reuse also
    /// requires it to match: the generation tracks geometry, not which backend
    /// is selected, so without it a backend switch that lands without a bump
    /// would re-wrap the previous backend's model. Empty until set by a plan.
    pub model_backend_id: String,
    /// `speaker_layout` is the resident BRIR set's virtual loudspeakers
    /// (`SpeakerLayout::from_brir_emitters`), not the editable layout: bus
    /// `n` is emitter `n`, and the editable layout's per-speaker rows (gain,
    /// mute, delay) do not apply to it.
    pub brir_layout: bool,
    /// The room the stage pans in on this topology: the one
    /// `speaker_layout`'s cartesian speakers were placed in when it was
    /// built, which every object follows per frame
    /// ([`OutputWarp::for_output`]). The live room for the editable layout,
    /// the measured room for a BRIR set's loudspeakers (`brir_layout`).
    pub room: RoomRatios,
    /// The distance settings its plan built the gain model and sampled its
    /// tables with. The speaker stage's band engines are built with their
    /// topology's, and every request carries those of the topology the
    /// installed bands were built for: a live change reaches the gains whole,
    /// when its bands land.
    pub distance: DistanceSettings,
    /// The measured room `room` was derived from, while `brir_layout`: the
    /// box in metres and whether it is the file's or an estimate, for the
    /// state. `None` on the editable layout.
    pub measured_room: Option<crate::binaural::brir::MeasuredRoom>,
    /// The grid this topology's evaluation was planned on; `None` for one
    /// built without a plan.
    pub grid: Option<crate::evaluation_grid::EvaluationGrid>,
    /// The grid request it answers ([`crate::evaluation_grid`]): the latest
    /// when its plan was prepared, or a later one that took it as it is.
    pub(crate) grid_generation: std::sync::atomic::AtomicU64,
}

impl RenderTopology {
    pub fn new(
        backend: Arc<PreparedRenderEngine>,
        speaker_layout: SpeakerLayout,
        distance: DistanceSettings,
    ) -> Result<Self> {
        let num_speakers = speaker_layout.num_speakers();
        let (_, spatializable_mapping) = speaker_layout.spatializable_positions();
        let num_spatializable = spatializable_mapping.len();
        let backend_speakers = backend.speaker_count();

        let backend_to_speaker_mapping = if backend_speakers == num_speakers {
            log::info!(
                "Render backend uses expanded speaker-domain format ({} speakers)",
                num_speakers
            );
            None
        } else if backend_speakers == num_spatializable {
            log::info!(
                "Render backend uses spatializable-domain format ({} spatializable of {} total) - using mapping",
                num_spatializable,
                num_speakers
            );
            Some(spatializable_mapping)
        } else {
            return Err(anyhow::anyhow!(
                "Render backend speaker mismatch: backend has {} speakers but layout has {} total ({} spatializable)",
                backend_speakers,
                num_speakers,
                num_spatializable
            ));
        };

        Ok(Self {
            label_to_speaker: speaker_layout.label_to_speaker_mapping(),
            num_speakers,
            num_spatializable,
            speaker_layout,
            backend,
            backend_to_speaker_mapping,
            geometry_generation: 0,
            model_backend_id: String::new(),
            brir_layout: false,
            // Every construction records the room it placed the speakers
            // in (`with_room`); the cube until then.
            room: RoomRatios::UNIT,
            distance,
            measured_room: None,
            grid: None,
            grid_generation: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Record the room this topology's speakers were placed in, which its
    /// objects pan in (chaining helper; see [`Self::room`]).
    pub fn with_room(mut self, room: RoomRatios) -> Self {
        self.room = room;
        self
    }

    /// Record the grid request this topology answers (chaining helper).
    pub fn with_grid(
        mut self,
        grid: Option<crate::evaluation_grid::EvaluationGrid>,
        generation: u64,
    ) -> Self {
        self.grid = grid;
        *self.grid_generation.get_mut() = generation;
        self
    }

    /// Record what this topology's gain model was built from: the geometry
    /// generation and the backend id (chaining helper). Both gate reuse in
    /// `TopologyBuildPlan::build_topology_reusing`.
    pub fn with_model_origin(mut self, generation: u64, backend_id: &str) -> Self {
        self.geometry_generation = generation;
        self.model_backend_id = backend_id.to_string();
        self
    }

    pub fn backend_speaker_index_for_layout_speaker(&self, speaker_index: usize) -> Option<usize> {
        match self.backend_to_speaker_mapping.as_ref() {
            None => {
                if speaker_index < self.num_speakers {
                    Some(speaker_index)
                } else {
                    None
                }
            }
            Some(mapping) => mapping.iter().position(|&mapped| mapped == speaker_index),
        }
    }
}

/// Shared control object held by both `SpatialRenderer` and `OscSender`.
///
/// The renderer loads `live` and the current immutable `RenderTopology`
/// lock-free. The OSC listener writes
/// `live`, edits the staging layout, rebuilds a new `RenderTopology` in the
/// background, then publishes it atomically.
/// One decoder bridge as a host reports it (`/omniphony/state/render/bridges`):
/// one that loaded, with the source families it declares, or one that was
/// asked for or found and did not, with why.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BridgeStatus {
    pub path: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub families: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The room a stand-in layout took the stage with: whether its section
/// stores a room scale, and the room as it then played (its ratios and the
/// stand-in's radius). The stand-in's radius is not the section's: over a
/// section that stores no scale, a save writes the room back as the section
/// stored it, in ratios alone, so the configured layout plays at its own
/// radius once it loads; unless the user changed the room in metres
/// meanwhile, a size that is theirs, written in metres.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StandInRoom {
    /// The section stores a room scale, which the stand-in was fitted to:
    /// its room is written in metres, as for any layout.
    pub scaled: bool,
    pub ratios: [f32; 3],
    pub rear: f32,
    pub lower: f32,
    pub radius_m: f32,
}

impl StandInRoom {
    /// Whether a room (ratios at a radius) is this one in metres: width,
    /// front, height, rear and lower each within a relative 1e-4. The
    /// Studio's room form re-bases the ratios on the width and sends the
    /// radius with them, which leaves the metres as they were.
    pub fn same_metres(&self, ratios: [f32; 3], rear: f32, lower: f32, radius_m: f32) -> bool {
        let metres = |[w, l, h]: [f32; 3], rear: f32, lower: f32, r: f32| {
            [2.0 * w * r, l * r, h * r, rear * r, lower * r]
        };
        let shown = metres(self.ratios, self.rear, self.lower, self.radius_m);
        let now = metres(ratios, rear, lower, radius_m);
        shown
            .iter()
            .zip(now)
            .all(|(a, b)| (a - b).abs() <= 1e-4 * a.abs().max(b.abs()).max(1e-3))
    }
}

/// The speaker layout a section is configured with, kept while the engine
/// runs on another one because that one did not load: a runtime that only
/// exists to report an error (`orender_engine::degraded`) comes up on the
/// next layout it finds, down to 7.1.4, rather than not at all.
///
/// It is a stand-in only where no layout of the section's own plays: the
/// 7.1.4 shown for a layout file that did not load over a section that
/// embeds none (a section that embeds a layout plays that one).
///
/// While [`RendererControl::layout_substitute`] holds one, the layout in
/// use is not configuration: whatever writes the live state (a Save, a
/// profile created from it, the handoff to the next instance) writes `link`
/// and no embedded layout in its place, so the configured layout is still
/// the one the next start loads.
#[derive(Debug, Clone, PartialEq)]
pub struct SubstituteLayout {
    /// The running section's `speaker_layout`, as the runtime found it: the
    /// file that did not load, or none (the host's own file did not).
    pub link: Option<std::path::PathBuf>,
    /// What did not load, and why, for the log.
    pub reason: String,
}

pub struct RendererControl {
    /// Transient measurement lease and prepared signals; never persisted.
    pub measurement: crate::measurement::MeasurementControl,

    /// Live-tunable parameters: read lock-free, written under a mutex that
    /// only writers take (see [`LiveCell`]).
    pub live: LiveCell<LiveParams>,

    /// Current render topology, shared between render thread (reads) and OSC
    /// listener (writes on recompute).  Lock-free: the render thread loads an
    /// `Arc` snapshot at the start of each frame; the OSC thread stores a new
    /// `Arc` when a recompute finishes.
    pub topology: ArcSwap<RenderTopology>,

    /// Editable speaker layout staged before publication into `topology`.
    pub editable_layout: Mutex<SpeakerLayout>,

    /// Parameters needed to recompute the VBAP table when speaker positions change.
    ///
    /// `None` when the renderer was constructed from a pre-loaded table (`from_vbap`),
    /// because recomputation is not supported in that case.
    pub backend_rebuild_params: RwLock<Option<BackendRebuildParams>>,

    /// `true` while a VBAP recompute is running in the background.
    pub recomputing: AtomicBool,
    /// A rebuild request arrived while `recomputing` was already true; the
    /// finishing recompute re-triggers once so the request is not dropped
    /// (a profile switch or layout edit during a running rebuild must still
    /// take effect).
    pub recompute_pending: AtomicBool,

    /// `true` when live params have been changed via OSC since the last save.
    /// Reset to `false` by a successful `/omniphony/control/save_config`.
    pub config_dirty: AtomicBool,

    /// What the last binaural HRIR grid build produced: the requested
    /// source, the one actually in use, and the error when they differ (a
    /// SOFA file that failed to load falls back to the embedded KEMAR set).
    /// Written by the renderer's rebuild worker, read by the state snapshot.
    pub binaural_hrir_status: ArcSwap<crate::binaural::HrirStatus>,

    /// What the last BRIR set load produced (the `brir` HRIR source): the
    /// file asked for, what is resident, or why it failed. Written by the
    /// BRIR stage's worker, read by the state snapshot.
    pub binaural_brir_status: ArcSwap<crate::binaural::BrirStatus>,

    /// What the head-tracker helper last reported (or the engine's own
    /// `off`, `missing`, failed start), with the helper it is about. Written
    /// by the engine's tracker supervisor on the helper's status lines, never
    /// per pose, and read by the snapshot, which shows it only under the
    /// options of that helper ([`HeadTrackerReport::shown_for`]).
    ///
    /// [`HeadTrackerReport::shown_for`]: crate::binaural::HeadTrackerReport::shown_for
    pub head_tracker_status: ArcSwap<crate::binaural::HeadTrackerReport>,

    /// What the output correction stage last prepared: per output, the
    /// filter file, its length, or why it plays unfiltered. Written by the
    /// stage's worker, read by the state snapshot.
    pub output_correction_status: ArcSwap<crate::output_correction::OutputCorrectionStatus>,
    /// Which filter set every output plays through alone
    /// (`output_correction::settled_key`), 0 while a change is still on its
    /// way. Written by the output correction stage on the audio thread, read
    /// by the measurement service before a sweep.
    pub output_correction_settled: Arc<std::sync::atomic::AtomicU64>,
    /// Bumped with every [`Self::set_binaural_brir_status`]: identifies the
    /// set a BRIR layout was derived from (never 0, which names the user's
    /// layout in [`Self::render_layout_key`]).
    brir_status_generation: std::sync::atomic::AtomicU64,
    /// Bumped when the file the HRIR stage reads, or would read again for a
    /// `Sofa` source, is replaced in the HRTF store (an upload over its
    /// name, or over the file an alias in the store leads to): the stage
    /// compares it with the name, so the next frame asks its worker for the
    /// new content. Here rather than in the live params, which a profile
    /// switch replaces: it only ever grows, so a stage that saw a value
    /// never sees it again. Never saved.
    pub hrir_file_generation: std::sync::atomic::AtomicU64,
    /// The same for the room response the BRIR stage reads. Apart from the
    /// HRIR one, so a replaced file reloads only the stage that reads it.
    pub brir_file_generation: std::sync::atomic::AtomicU64,
    /// Which layout the last prepared topology rebuild was for: 0 for the
    /// editable layout, else the BRIR status generation whose emitters it
    /// was built on. Compared by [`Self::render_layout_outdated`].
    render_layout_key: std::sync::atomic::AtomicU64,
    /// Width the speaker stage was opened with (0 until a renderer reports
    /// it): a BRIR layout wider than this cannot be installed.
    speaker_stage_width: std::sync::atomic::AtomicUsize,
    /// A host rebuilds the topology when [`Self::render_layout_outdated`]
    /// says so (the OSC listener, which also tells its clients). While
    /// `false`, the renderer's own layout follower does it.
    relayout_by_host: AtomicBool,

    /// Bumped whenever per-object live params change.
    /// Render sample rate, published so control-thread work that has to produce
    /// samples — loading a test clip, which is resampled once on the way in —
    /// can target the rate the render path actually runs at.
    pub sample_rate: std::sync::atomic::AtomicU32,

    pub object_params_generation: std::sync::atomic::AtomicU64,

    /// Bumped whenever per-speaker live params change.
    pub speaker_params_generation: std::sync::atomic::AtomicU64,

    /// Bumped whenever live state changes in a way clients should see without an
    /// explicit request (e.g. auto-gain lowering the master gain on the audio
    /// thread). The engine's OSC listener polls this and re-broadcasts the
    /// live-state bundle when it changes, coalesced to the listener's poll cadence.
    pub live_state_generation: std::sync::atomic::AtomicU64,

    /// Monotonic counter bumped whenever a change affects the backend *geometry*
    /// (speaker positions / triangulation or the decorator metrics) — as opposed
    /// to evaluation-only changes (mode, grid resolution). A topology records the
    /// generation it was built at; a recompute whose generation matches the active
    /// topology's reuses the existing gain models and rebuilds only the evaluation
    /// wrapper, avoiding re-triangulation. See `build_topology_reusing`.
    pub geometry_generation: std::sync::atomic::AtomicU64,

    /// Monotonic counter bumped whenever a live option flagged `REPLAN` in the
    /// declared registry ([`crate::options`]) changes. Plan signatures compare
    /// this single epoch instead of enumerating options field by field, so a
    /// new re-planning option cannot be forgotten in a signature.
    pub options_epoch: std::sync::atomic::AtomicU64,

    /// Set by the gain stage whenever output clipping is detected (peak > 0 dBFS),
    /// independently of whether auto-gain is enabled. Holds the index of the speaker
    /// channel that held the peak, or `-1` when no clip is pending. The OSC listener
    /// polls and clears it to emit a one-shot `/omniphony/state/clip <speaker_idx>`
    /// so clients can flash clip indicators. Coalesced: many clipping frames between
    /// polls collapse to one event carrying the most recent offending speaker.
    pub clip_pending: AtomicI32,

    /// Path of the active config file, used by the save-config handler.
    /// Set after construction via `set_config_path()`.
    /// Shared with this engine's [`StoreRoot`](crate::managed_files::StoreRoot)s.
    pub config_path: Arc<Mutex<Option<PathBuf>>>,

    /// Diagnostic: did the active config path actually load, or did the host
    /// silently fall back to defaults? One of "loaded"/"missing"/"parse_error",
    /// or `None` when no config path was provided (defaults by design). Set at
    /// construction; broadcast to Studio's About panel.
    pub config_status: Mutex<Option<String>>,

    /// Non-empty when the renderer is running in the degraded "no decoder" mode
    /// because the bridge could not be resolved/loaded. Broadcast over OSC so
    /// Studio can surface a red banner. `None`/empty in normal operation.
    pub bridge_error: Mutex<Option<String>>,

    /// C-ABI version pair of the FFI shim hosting this engine (liborender),
    /// set by the shim at session start. `None` for hosts that link the engine
    /// as a Rust crate (the orender CLI). Broadcast to Studio's About panel
    /// next to the build fingerprint.
    pub host_abi: Mutex<Option<(u32, u32)>>,

    /// Facts about the crossover bank the speaker stage is rendering with
    /// (engine, bands, cutoffs, taps, latency). Written when the stage
    /// installs a band set, broadcast in the `/state/renderer` snapshot so
    /// Studio can annotate the crossover control. `None` until the first
    /// build.
    crossover_info: Mutex<Option<CrossoverInfo>>,

    /// A band-build outcome of the speaker stage not broadcast yet: the
    /// reason its worker could not build the band engines for a topology or
    /// crossover change (the previous ones keep rendering), or an empty
    /// string once a later build went through. The OSC listener takes it and
    /// broadcasts it on the recompute-error address, where a failed topology
    /// rebuild is reported too. Coalesced: only the latest outcome is kept.
    band_build_error: Mutex<Option<String>>,

    /// Actual renderer input path used for this process.
    pub input_path: Mutex<Option<String>>,
    /// The decoder bridges asked for, in load order, to be persisted as
    /// `render.bridge_path(s)` (`RenderConfig::set_bridges`); empty for
    /// auto-discovery.
    pub bridge_paths: Mutex<Vec<PathBuf>>,
    /// The bridges the host loaded, then those that failed, as it reports
    /// them; empty before a load.
    pub bridges_status: Mutex<Vec<BridgeStatus>>,
    /// Supported DRC modes reported by the bridge.
    pub bridge_supported_drc_modes: Mutex<Vec<String>>,

    /// OSC meter cadence in Hz (`f32::to_bits`). Read lock-free by `AudioMeter`
    /// each poll; OSC-adjustable and persisted to config. The renderer is the
    /// source of truth (not the studio client).
    pub meter_rate_hz_bits: Arc<std::sync::atomic::AtomicU32>,
    /// OSC diag-publication cadence in Hz (`f32::to_bits`). Read lock-free by
    /// the diag publisher; OSC-adjustable and persisted to config.
    pub diag_rate_hz_bits: Arc<std::sync::atomic::AtomicU32>,
    /// This host's fallback cadences (`f32::to_bits`), used when the config
    /// declares none.
    ///
    /// They are host policy, not config: the embedded host publishes slower
    /// than the CLI, which drives Studio's meters and plots. Recorded here at
    /// boot so every later re-seed — a live profile switch replays the whole
    /// runtime seed — falls back to the value this host chose, instead of
    /// whichever literal the shared seed happened to carry.
    meter_rate_default_hz_bits: std::sync::atomic::AtomicU32,
    diag_rate_default_hz_bits: std::sync::atomic::AtomicU32,

    /// Available render backends, queried by `prepare_topology_rebuild_for_layout`
    /// to build the active backend by id. Defaults to the built-ins; a host
    /// registers extra backends at startup via [`RendererControl::register_backend`].
    /// Behind a lock because registration happens after construction (the control
    /// is already shared); only read off the audio hot path (topology rebuild).
    backend_registry: RwLock<BackendRegistry>,
    /// Where the band builds put the gain tables they sample, for a host that
    /// writes them to a file ([`Self::set_table_recorder`]).
    table_recorder: RwLock<Option<Arc<crate::gain_tables::TableRecorder>>>,
    /// The file the band builds take their gain tables from
    /// ([`Self::set_table_file`]).
    table_file: RwLock<Option<Arc<crate::gain_tables::TableFile>>>,
    /// See [`Self::set_file_config`].
    file_config: RwLock<Option<Arc<FileConfig>>>,
    /// See [`Self::set_handed_over`].
    handed_over: Mutex<Option<Box<crate::config::RenderConfig>>>,
    /// Backends the host was built without, as `(id, why)`
    /// ([`RendererControl::declare_absent_backend`]).
    absent_backends: RwLock<Vec<(&'static str, &'static str)>>,

    /// Every plugin's host-set parameter values — backends, object generators,
    /// the phantom-extraction stage — keyed by kind, plugin id, then param key
    /// (see [`crate::plugin`]). Generic so a plugin's params need no typed field
    /// here. Read by a backend at topology-build time and by a synthesizing
    /// stage when [`plugin_params_generation`](Self::plugin_params_generation)
    /// moves, never on the audio hot path.
    plugin_params: RwLock<crate::plugin::PluginParams>,

    /// Bumped by every write to `plugin_params`, so a stage that applies its
    /// parameters can tell with one atomic load per frame that none changed.
    plugin_params_generation: std::sync::atomic::AtomicU64,

    /// The listings (`id`, label, declared params) of the bed→height object
    /// generators and of the phantom-extraction stage, set by the engine from
    /// its registry (which lives in `orender_engine` and so can't be held here
    /// as a typed registry). Published to Studio so host-registered
    /// (out-of-tree) generators appear too, and used to read an incoming value
    /// in the type its parameter declares. Empty until the engine sets them.
    object_generator_listings: RwLock<Vec<crate::plugin::PluginListing>>,
    phantom_listing: RwLock<Option<crate::plugin::PluginListing>>,

    /// Canonical fixed-channel editor catalogue supplied by the engine. Kept as
    /// JSON because the canonical poses live in `orender_engine`, above this
    /// crate in the dependency graph.
    fixed_channel_catalog: RwLock<String>,

    /// The current stream's channel tags (`FormatBridge::channel_tags`) as a
    /// JSON array, supplied by the engine when they change: Studio shows the
    /// dialogue level only while a stream tags dialogue.
    channel_tags: RwLock<String>,

    /// What becomes of the `object_curves` option, an [`ObjectCurvesState`]:
    /// supplied by the engine before each packet.
    object_curves_state: AtomicU8,

    /// Current fixed-channel/synthesized-object applicability state supplied by
    /// the engine on declaration/topology/option changes (never per sample).
    fixed_channel_processing: RwLock<String>,

    /// Named config profiles as seen by clients: active name + full name list
    /// (see docs/config-profiles.md). Seeded from the config at boot and
    /// updated by the OSC profile operations; read by the state snapshot.
    /// Control-plane only, never touched on the audio path.
    /// `None` until a host sets it: a control nobody seeded runs no profile
    /// of its own ([`RendererControl::running_profile`]).
    profiles_info: Mutex<Option<ProfilesInfo>>,
    /// Counts what replaced the profiles view or the state behind it
    /// ([`Self::move_profile_generation`]); wraps. Moved under
    /// `profiles_info`'s lock where the view changes, so that the pair is
    /// read whole ([`Self::profiles_view`]).
    profile_generation: AtomicU32,
    /// The OSC listener's instance epoch (what its heartbeat acknowledgement
    /// carries), published beside the profile generation: a client holds the
    /// pair a guard names (`osc_contract::CONTROL_GUARD`) from one message.
    /// 0 until a listener starts.
    instance_epoch: AtomicI32,
    /// Why the layout this host was given explicitly did not load, when a
    /// runtime came up without it ([`Self::set_host_layout_unavailable`]).
    host_layout_unavailable: Mutex<Option<String>>,
    /// Set while the layout in use stands in for the configured one, which
    /// did not load ([`SubstituteLayout`]).
    layout_substitute: Mutex<Option<SubstituteLayout>>,
    /// The room a stand-in took the stage with ([`Self::record_stand_in_room`]).
    stand_in_room: Mutex<Option<StandInRoom>>,

    /// Where the evaluation grid stands: the latest grid request, the hints
    /// the active bridge offers, the grid the speaker stage installed (see
    /// [`crate::evaluation_grid`]).
    pub(crate) grid: crate::evaluation_grid::GridRequests,
}

/// Client-visible view of the named config profiles (active + names).
#[derive(Debug, Clone)]
pub struct ProfilesInfo {
    pub active: String,
    pub names: Vec<String>,
}

impl Default for ProfilesInfo {
    fn default() -> Self {
        Self {
            active: crate::config::DEFAULT_PROFILE.to_string(),
            names: vec![crate::config::DEFAULT_PROFILE.to_string()],
        }
    }
}

/// A generation that tells readers the live params changed must be bumped
/// once they are published, not while the write guard is still held.
#[track_caller]
fn debug_assert_bumped_after_publish() {
    debug_assert!(
        !crate::live_cell::write_held_on_this_thread(),
        "live params generation bumped while their write guard is held: drop it first"
    );
}

/// The live cell's publish hook ([`LiveCell::with_publish_hook`]): when a
/// write changes the head-tracking stream (`HeadTracking::same_stream`),
/// forget its samples in the same publication, whichever path the option
/// was written by; when it changes the sensor (`HeadTracking::same_sensor`),
/// also retire the pose the sensor of before left. The new one may never
/// send a pose (a helper may not find its device), and nothing
/// else would bring the head back to the front. A pose set by hand, before
/// or in this write (`BinauralLiveParams::set_manual_pose`), is not the
/// stream's and stays; the same sensor read in another format keeps its
/// pose, which its next packet corrects.
///
/// It also keeps the tracker helper's counters
/// (`HeadTracking::helper_selection`, `helper_session`): the selection moves
/// when a write changes the helper the options call for, also to the one of
/// before, and the sessions ended stay ended whatever replaced the params.
///
/// Runs on the writer's thread, after the clone of the whole params a
/// write costs anyway.
pub fn note_tracking_writes(base: &LiveParams, draft: &mut LiveParams) {
    let reselected = base.binaural.wanted_helper() != draft.binaural.wanted_helper();
    draft.binaural.tracking.helper_selection =
        base.binaural.tracking.helper_selection + u64::from(reselected);
    draft.binaural.tracking.helper_session = base
        .binaural
        .tracking
        .helper_session
        .max(draft.binaural.tracking.helper_session);
    let (old, new) = (&base.binaural.tracking, &draft.binaural.tracking);
    if !old.same_sensor(new) {
        if new.pose_from_stream {
            draft.binaural.head_pose = crate::binaural::HeadPose::identity();
        }
        draft.binaural.tracking.pose_from_stream = false;
    }
    if !base.binaural.tracking.same_stream(&draft.binaural.tracking) {
        draft.binaural.tracking.forget_samples();
    }
}

impl RendererControl {
    /// Create a new `RendererControl` and wrap it in an `Arc`.
    ///
    /// * `live`                – initial live parameters.
    /// * `initial_topology`    – the initial coherent render topology.
    /// * `layout`              – editable speaker layout staging area for OSC mutations.
    /// * `vbap_rebuild_params` – see field docs; `None` for pre-loaded tables.
    pub fn new(
        live: LiveParams,
        initial_topology: RenderTopology,
        editable_layout: SpeakerLayout,
        backend_rebuild_params: Option<BackendRebuildParams>,
    ) -> Arc<Self> {
        Arc::new(Self {
            measurement: crate::measurement::MeasurementControl::default(),
            live: LiveCell::with_publish_hook(live, note_tracking_writes),
            topology: ArcSwap::new(Arc::new(initial_topology)),
            editable_layout: Mutex::new(editable_layout),
            backend_rebuild_params: RwLock::new(backend_rebuild_params),
            recomputing: AtomicBool::new(false),
            recompute_pending: AtomicBool::new(false),
            config_dirty: AtomicBool::new(false),
            binaural_hrir_status: ArcSwap::from_pointee(crate::binaural::HrirStatus::default()),
            binaural_brir_status: ArcSwap::from_pointee(crate::binaural::BrirStatus::default()),
            head_tracker_status: ArcSwap::from_pointee(
                crate::binaural::HeadTrackerReport::default(),
            ),
            output_correction_status: ArcSwap::from_pointee(
                crate::output_correction::OutputCorrectionStatus::default(),
            ),
            output_correction_settled: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            brir_status_generation: std::sync::atomic::AtomicU64::new(0),
            hrir_file_generation: std::sync::atomic::AtomicU64::new(0),
            brir_file_generation: std::sync::atomic::AtomicU64::new(0),
            render_layout_key: std::sync::atomic::AtomicU64::new(0),
            speaker_stage_width: std::sync::atomic::AtomicUsize::new(0),
            relayout_by_host: AtomicBool::new(false),
            object_params_generation: std::sync::atomic::AtomicU64::new(1),
            speaker_params_generation: std::sync::atomic::AtomicU64::new(1),
            live_state_generation: std::sync::atomic::AtomicU64::new(0),
            geometry_generation: std::sync::atomic::AtomicU64::new(0),
            options_epoch: std::sync::atomic::AtomicU64::new(0),
            clip_pending: AtomicI32::new(-1),
            config_path: Arc::new(Mutex::new(None)),
            config_status: Mutex::new(None),
            bridge_error: Mutex::new(None),
            host_abi: Mutex::new(None),
            crossover_info: Mutex::new(None),
            band_build_error: Mutex::new(None),
            input_path: Mutex::new(None),
            bridge_paths: Mutex::new(Vec::new()),
            bridges_status: Mutex::new(Vec::new()),
            bridge_supported_drc_modes: Mutex::new(Vec::new()),
            // Seeded by the renderer at construction; 48 kHz until then.
            sample_rate: std::sync::atomic::AtomicU32::new(48_000),
            // Seeded from config (or a host default) after construction.
            meter_rate_hz_bits: Arc::new(std::sync::atomic::AtomicU32::new(50.0_f32.to_bits())),
            diag_rate_hz_bits: Arc::new(std::sync::atomic::AtomicU32::new(50.0_f32.to_bits())),
            meter_rate_default_hz_bits: std::sync::atomic::AtomicU32::new(50.0_f32.to_bits()),
            diag_rate_default_hz_bits: std::sync::atomic::AtomicU32::new(50.0_f32.to_bits()),
            backend_registry: RwLock::new(BackendRegistry::builtin()),
            table_recorder: RwLock::new(None),
            table_file: RwLock::new(None),
            file_config: RwLock::new(None),
            handed_over: Mutex::new(None),
            absent_backends: RwLock::new(Vec::new()),
            plugin_params: RwLock::new(Default::default()),
            plugin_params_generation: std::sync::atomic::AtomicU64::new(0),
            object_generator_listings: RwLock::new(Vec::new()),
            phantom_listing: RwLock::new(None),
            fixed_channel_catalog: RwLock::new("[]".to_string()),
            channel_tags: RwLock::new("[]".to_string()),
            object_curves_state: AtomicU8::new(ObjectCurvesState::default() as u8),
            fixed_channel_processing: RwLock::new(
                r#"{"stream":"idle","labels":[],"phantom":"no_stream","height":"no_stream"}"#
                    .to_string(),
            ),
            profiles_info: Mutex::new(None),
            profile_generation: AtomicU32::new(0),
            instance_epoch: AtomicI32::new(0),
            host_layout_unavailable: Mutex::new(None),
            layout_substitute: Mutex::new(None),
            stand_in_room: Mutex::new(None),
            grid: Default::default(),
        })
    }

    /// Set the client-visible profiles view (boot seed and OSC profile ops),
    /// whose active name is the profile this engine runs
    /// ([`RendererControl::running_profile`]). Moves the profile generation:
    /// every path that changes the profile or the list goes through here.
    pub fn set_profiles_info(&self, info: ProfilesInfo) {
        let mut view = self.profiles_info.lock();
        *view = Some(info);
        self.move_profile_generation();
    }

    /// Say that what a client validated an edit against is gone though the
    /// profiles view may read the same: a guarded edit made before is
    /// refused (`osc_contract::CONTROL_GUARD`).
    pub fn move_profile_generation(&self) {
        self.profile_generation.fetch_add(1, Ordering::Relaxed);
    }

    pub fn profile_generation(&self) -> u32 {
        self.profile_generation.load(Ordering::Relaxed)
    }

    /// The profiles view with its generation.
    pub fn profiles_view(&self) -> (ProfilesInfo, u32) {
        let view = self.profiles_info.lock();
        (view.clone().unwrap_or_default(), self.profile_generation())
    }

    /// Set by the OSC listener when it starts.
    pub fn set_instance_epoch(&self, epoch: i32) {
        self.instance_epoch.store(epoch, Ordering::Relaxed);
    }

    /// See the field.
    pub fn instance_epoch(&self) -> i32 {
        self.instance_epoch.load(Ordering::Relaxed)
    }

    /// Drop every host-set plugin parameter. The live profile switch calls
    /// this before replaying the incoming profile's param keys: the replay
    /// only inserts, so without the clear the outgoing profile's keys would
    /// survive the switch and be committed into the incoming profile by the
    /// next save.
    pub fn clear_plugin_params(&self) {
        *self.plugin_params.write() = Default::default();
        self.plugin_params_generation
            .fetch_add(1, Ordering::Release);
    }

    /// Current client-visible profiles view (active name + name list).
    pub fn profiles_info(&self) -> ProfilesInfo {
        self.profiles_info.lock().clone().unwrap_or_default()
    }

    /// The profile this engine runs: the one the config its live state was
    /// last seeded from names active (a start, a restored live handoff, a
    /// standby resume, a reload, a profile switch), which the file may no
    /// longer have active. Every write a running engine makes lands in it
    /// (docs/persistence-policy.md). `None` on a control no host seeded: its
    /// writes follow the file's active profile.
    pub fn running_profile(&self) -> Option<String> {
        self.profiles_info
            .lock()
            .as_ref()
            .map(|info| info.active.clone())
    }

    /// Register an additional render backend. Call at startup, before audio runs;
    /// a later registration with the same id overrides the earlier one. Selecting
    /// the backend by its id (`LiveParams::backend_id`) then routes a topology
    /// rebuild through it.
    pub fn register_backend(&self, factory: Box<dyn crate::backend_registry::BackendFactory>) {
        self.backend_registry.write().register(factory);
    }

    /// Declare a backend this build leaves out, with the reason a user reads.
    /// A config that names it is then reported, and a save keeps the name for
    /// a build that has the backend. Call at startup, where
    /// [`Self::register_backend`] would have registered it.
    pub fn declare_absent_backend(&self, id: &'static str, reason: &'static str) {
        self.absent_backends.write().push((id, reason));
    }

    /// Why this build has no backend `id`, if it declared so.
    pub fn absent_backend(&self, id: &str) -> Option<&'static str> {
        self.absent_backends
            .read()
            .iter()
            .find(|(absent, _)| *absent == id)
            .map(|(_, reason)| *reason)
    }

    /// Set the object-generator listings (called by the engine from its
    /// registry, so any host-registered out-of-tree generators are included)
    /// and read the values already stored for them in their declared types.
    pub fn set_object_generator_listings(&self, listings: Vec<crate::plugin::PluginListing>) {
        self.plugin_params
            .write()
            .canonicalize(crate::plugin::PluginKind::ObjectGenerator, &listings);
        *self.object_generator_listings.write() = listings;
        self.plugin_params_generation
            .fetch_add(1, Ordering::Release);
    }

    /// The object-generator listings (empty until the engine sets them).
    pub fn object_generator_listings(&self) -> Vec<crate::plugin::PluginListing> {
        self.object_generator_listings.read().clone()
    }

    /// Set the phantom-extraction stage's listing (called by the engine) and
    /// read the values already stored for it in their declared types.
    pub fn set_phantom_listing(&self, listing: crate::plugin::PluginListing) {
        self.plugin_params.write().canonicalize(
            crate::plugin::PluginKind::PhantomExtract,
            std::slice::from_ref(&listing),
        );
        *self.phantom_listing.write() = Some(listing);
        self.plugin_params_generation
            .fetch_add(1, Ordering::Release);
    }

    /// The phantom-extraction stage's listing (`None` until the engine sets it).
    pub fn phantom_listing(&self) -> Option<crate::plugin::PluginListing> {
        self.phantom_listing.read().clone()
    }

    /// The published generator listings as the JSON `/state/object_generators`
    /// carries.
    pub fn object_generators_json(&self) -> String {
        serde_json::to_string(&*self.object_generator_listings.read())
            .unwrap_or_else(|_| "[]".to_string())
    }

    /// The phantom stage's listing as the JSON `/state/phantom` carries
    /// (`null` until the engine sets it).
    pub fn phantom_json(&self) -> String {
        serde_json::to_string(&*self.phantom_listing.read()).unwrap_or_else(|_| "null".to_string())
    }

    /// Have every band built from now on put the gain table it samples in
    /// `recorder` too, for a file (`orender generate-vbap`). `None`: no more.
    pub fn set_table_recorder(&self, recorder: Option<Arc<crate::gain_tables::TableRecorder>>) {
        *self.table_recorder.write() = recorder;
    }

    /// Have every band built from now on take its gain table from `file` when
    /// the file holds the one it would sample (`render.vbap_table`). `None`:
    /// sample them all.
    pub fn set_table_file(&self, file: Option<Arc<crate::gain_tables::TableFile>>) {
        *self.table_file.write() = file;
    }

    /// The file the band builds take their gain tables from, if any.
    pub fn table_file(&self) -> Option<Arc<crate::gain_tables::TableFile>> {
        self.table_file.read().clone()
    }

    /// The config of a gain table file this renderer runs on, if any: what a
    /// Save then leaves as the device has it
    /// ([`crate::gain_tables::file_config::FileConfig::keep_own`]).
    pub fn set_file_config(&self, config: Option<Arc<FileConfig>>) {
        *self.file_config.write() = config;
    }

    /// The section another instance handed over to this one, until it is saved:
    /// the config file does not have all of it, and what this renderer does not
    /// play of it is nowhere else.
    pub fn set_handed_over(&self, section: Option<Box<crate::config::RenderConfig>>) {
        *self.handed_over.lock() = section;
    }

    pub fn handed_over(&self) -> Option<Box<crate::config::RenderConfig>> {
        self.handed_over.lock().clone()
    }

    pub fn file_config(&self) -> Option<Arc<FileConfig>> {
        self.file_config.read().clone()
    }

    /// The declared parameter `key` of plugin `id`, if the plugin is known
    /// and declares it. A backend's static schema only: a dynamic one (the
    /// scriptable backend's) is not known before its build.
    pub fn plugin_param_spec(
        &self,
        kind: crate::plugin::PluginKind,
        id: &str,
        key: &str,
    ) -> Option<crate::backend_params::ParamSpec> {
        use crate::plugin::PluginKind;
        match kind {
            PluginKind::Backend => self
                .backend_registry
                .read()
                .get(id)?
                .param_schema()
                .into_iter()
                .find(|spec| spec.key == key),
            PluginKind::ObjectGenerator => self
                .object_generator_listings
                .read()
                .iter()
                .find(|listing| listing.id == id)?
                .spec(key)
                .cloned(),
            PluginKind::PhantomExtract => self
                .phantom_listing
                .read()
                .as_ref()
                .filter(|listing| listing.id == id)?
                .spec(key)
                .cloned(),
        }
    }

    pub fn set_fixed_channel_catalog(&self, json: String) {
        *self.fixed_channel_catalog.write() = json;
    }

    pub fn fixed_channel_catalog(&self) -> String {
        self.fixed_channel_catalog.read().clone()
    }

    /// Publish the stream's channel tags only when they actually changed.
    pub fn set_channel_tags(&self, json: String) {
        let mut current = self.channel_tags.write();
        if *current != json {
            *current = json;
            drop(current);
            self.bump_live_state();
        }
    }

    pub fn channel_tags(&self) -> String {
        self.channel_tags.read().clone()
    }

    /// Publish what becomes of the `object_curves` option, only when it
    /// changed: once per packet, a load otherwise.
    pub fn set_object_curves_state(&self, state: ObjectCurvesState) {
        if self.object_curves_state.load(Ordering::Relaxed) != state as u8 {
            self.object_curves_state
                .store(state as u8, Ordering::Relaxed);
            self.bump_live_state();
        }
    }

    pub fn object_curves_state(&self) -> ObjectCurvesState {
        let state = self.object_curves_state.load(Ordering::Relaxed);
        ObjectCurvesState::ALL
            .into_iter()
            .find(|candidate| *candidate as u8 == state)
            .unwrap_or_default()
    }

    /// Publish a new applicability snapshot only when it actually changed.
    pub fn set_fixed_channel_processing(&self, json: String) {
        let mut current = self.fixed_channel_processing.write();
        if *current != json {
            *current = json;
            drop(current);
            self.bump_live_state();
        }
    }

    pub fn fixed_channel_processing(&self) -> String {
        self.fixed_channel_processing.read().clone()
    }

    /// Whether a backend with this id is registered (built-in or host-registered).
    pub fn has_backend(&self, id: &str) -> bool {
        self.backend_registry.read().get(id).is_some()
    }

    /// Id + label of every registered backend, for the host to publish so the UI
    /// can list the selectable backends (built-in and contributor-registered).
    pub fn available_backends(&self) -> Vec<crate::plugin::PluginListing> {
        // Resolve dynamic schemas (e.g. the scriptable backend's, which depends
        // on its selected file) against the current param store, with File-kind
        // handles resolved to absolute renderer paths so the schema reader can open
        // the file. Hybrid composes the other backends, so it is forced to the end
        // of the selection combo regardless of registration order (see `hybrid_last`).
        let registry = self.backend_registry.read();
        let resolved = self.resolved_backend_params(&registry);
        let listings = registry.listings_with(&resolved);
        crate::backend_registry::hybrid_last(listings)
    }

    /// Resolve File-kind param handles to absolute renderer paths so backend
    /// factories read a real path (see [`crate::backend_files`]). Takes the
    /// already-held registry guard to avoid re-locking it.
    fn resolved_backend_params(&self, registry: &BackendRegistry) -> crate::plugin::ParamBag {
        let config_dir = self
            .config_path()
            .and_then(|path| path.parent().map(|dir| dir.to_path_buf()));
        let raw = self.plugin_params.read();
        crate::backend_files::resolve_file_params(
            raw.bag(crate::plugin::PluginKind::Backend),
            config_dir.as_deref(),
            |backend_id, key| {
                registry
                    .get(backend_id)
                    .map(|factory| {
                        factory.param_schema().iter().any(|spec| {
                            spec.key == key
                                && matches!(
                                    spec.kind,
                                    crate::backend_params::ParamKind::File { .. }
                                )
                        })
                    })
                    .unwrap_or(false)
            },
        )
    }

    /// Set one plugin parameter value (host/OSC), in the type the parameter
    /// declares when it is known ([`ParamSpec::coerce`]). Returns `false`,
    /// storing nothing, when a declared parameter cannot read the value; an
    /// undeclared key is stored as it comes (a dynamic schema is not known
    /// before its build). A backend reads it at the next topology rebuild, a
    /// stage on its next frame.
    ///
    /// [`ParamSpec::coerce`]: crate::backend_params::ParamSpec::coerce
    pub fn set_plugin_param(
        &self,
        kind: crate::plugin::PluginKind,
        id: &str,
        key: &str,
        value: crate::backend_params::ParamValue,
    ) -> bool {
        let value = match self.plugin_param_spec(kind, id, key) {
            Some(spec) => match spec.coerce(&value) {
                Some(value) => value,
                None => return false,
            },
            None => value,
        };
        self.plugin_params.write().set(kind, id, key, value);
        self.plugin_params_generation
            .fetch_add(1, Ordering::Release);
        true
    }

    /// Set one backend parameter value — [`set_plugin_param`] for a backend.
    ///
    /// [`set_plugin_param`]: Self::set_plugin_param
    pub fn set_backend_param(
        &self,
        backend_id: &str,
        key: &str,
        value: crate::backend_params::ParamValue,
    ) -> bool {
        self.set_plugin_param(crate::plugin::PluginKind::Backend, backend_id, key, value)
    }

    /// A clone of one kind's stored values (`plugin id -> key -> value`), for
    /// the host to publish alongside the schemas.
    pub fn plugin_param_bag(&self, kind: crate::plugin::PluginKind) -> crate::plugin::ParamBag {
        self.plugin_params.read().bag(kind).clone()
    }

    /// The backend-param store (`backend_id -> key -> value`).
    pub fn all_backend_params(&self) -> crate::plugin::ParamBag {
        self.plugin_param_bag(crate::plugin::PluginKind::Backend)
    }

    /// Merge values read from a config ([`PluginParams::from_config`]) into
    /// the store, each in its parameter's declared type when the plugin is
    /// already known. Never drops a value: one a declared parameter cannot
    /// read is kept as the file had it, and the plugin falls back to its
    /// default for it.
    ///
    /// [`PluginParams::from_config`]: crate::plugin::PluginParams::from_config
    pub fn seed_plugin_params(&self, mut incoming: crate::plugin::PluginParams) {
        use crate::plugin::PluginKind;
        incoming.canonicalize(
            PluginKind::Backend,
            &self.backend_registry.read().listings(),
        );
        incoming.canonicalize(
            PluginKind::ObjectGenerator,
            &self.object_generator_listings.read(),
        );
        if let Some(listing) = self.phantom_listing.read().as_ref() {
            incoming.canonicalize(PluginKind::PhantomExtract, std::slice::from_ref(listing));
        }
        let mut store = self.plugin_params.write();
        for kind in PluginKind::ALL {
            for (id, values) in incoming.bag_mut(kind).drain() {
                store.bag_mut(kind).entry(id).or_default().extend(values);
            }
        }
        drop(store);
        self.plugin_params_generation
            .fetch_add(1, Ordering::Release);
    }

    /// A clone of every stored plugin value, for the host to persist to config.
    pub fn plugin_params(&self) -> crate::plugin::PluginParams {
        self.plugin_params.read().clone()
    }

    /// Run `f` on the stored plugin values under one read lock, without
    /// cloning them — how a stage applies its parameters.
    pub fn with_plugin_params<R>(&self, f: impl FnOnce(&crate::plugin::PluginParams) -> R) -> R {
        f(&self.plugin_params.read())
    }

    /// Bumped on every plugin-parameter write (see `plugin_params_generation`).
    pub fn plugin_params_generation(&self) -> u64 {
        self.plugin_params_generation.load(Ordering::Acquire)
    }

    /// Shared meter-cadence atomic (Hz bits) for `AudioMeter::new_with_rate_atomic`.
    pub fn meter_rate_atomic(&self) -> Arc<std::sync::atomic::AtomicU32> {
        Arc::clone(&self.meter_rate_hz_bits)
    }
    /// Current meter cadence in Hz.
    pub fn meter_rate_hz(&self) -> f32 {
        f32::from_bits(self.meter_rate_hz_bits.load(Ordering::Relaxed))
    }
    /// Set the meter cadence (Hz), clamped to `[1, 1000]`.
    pub fn set_meter_rate_hz(&self, hz: f32) {
        self.meter_rate_hz_bits
            .store(hz.clamp(1.0, 1000.0).to_bits(), Ordering::Relaxed);
    }
    /// Shared diag-cadence atomic (Hz bits) for the diag publisher.
    pub fn diag_rate_atomic(&self) -> Arc<std::sync::atomic::AtomicU32> {
        Arc::clone(&self.diag_rate_hz_bits)
    }
    /// Current diag-publication cadence in Hz.
    pub fn diag_rate_hz(&self) -> f32 {
        f32::from_bits(self.diag_rate_hz_bits.load(Ordering::Relaxed))
    }
    /// Set the diag-publication cadence (Hz), clamped to `[1, 1000]`.
    pub fn set_diag_rate_hz(&self, hz: f32) {
        self.diag_rate_hz_bits
            .store(hz.clamp(1.0, 1000.0).to_bits(), Ordering::Relaxed);
    }

    /// Record that the layout this host was given explicitly did not load
    /// and that the runtime came up without it (only one that exists to
    /// report an error does: a real start fails), with the reason. For as
    /// long as the runtime lives, a profile that has no layout of its own
    /// plays on a stand-in for that layout, not on a layout to save.
    pub fn set_host_layout_unavailable(&self, reason: String) {
        *self.host_layout_unavailable.lock() = Some(reason);
    }

    /// Why the host's explicit layout is not there, if it did not load.
    pub fn host_layout_unavailable(&self) -> Option<String> {
        self.host_layout_unavailable.lock().clone()
    }

    /// Mark the layout in use as a stand-in for the configured one, which
    /// did not load, or (`None`) as the configured one again: a layout that
    /// loaded (a reload, a profile switch).
    pub fn set_layout_substitute(&self, substitute: Option<SubstituteLayout>) {
        *self.layout_substitute.lock() = substitute;
        *self.stand_in_room.lock() = None;
    }

    /// Record the room the layout in use took the stage with, once the
    /// section it plays for is in place (its live room seeded, the layout
    /// fitted): `scaled` says whether that section stores a room scale.
    /// Nothing when the layout in use is the section's own.
    pub fn record_stand_in_room(&self, scaled: bool) {
        let standing_in = self.layout_substitute.lock().is_some();
        let room = standing_in.then(|| {
            let radius_m = self.editable_layout.lock().radius_m;
            let live = self.live.read();
            StandInRoom {
                scaled,
                ratios: live.room_ratio,
                rear: live.room_ratio_rear,
                lower: live.room_ratio_lower,
                radius_m,
            }
        });
        *self.stand_in_room.lock() = room;
    }

    /// The room the layout in use took the stage with, while it stands in
    /// for the configured one ([`Self::record_stand_in_room`]).
    pub fn stand_in_room(&self) -> Option<StandInRoom> {
        let room = *self.stand_in_room.lock();
        room.filter(|_| self.layout_substitute.lock().is_some())
    }

    /// The configured layout the one in use stands in for, if it is a
    /// stand-in ([`SubstituteLayout`]).
    pub fn layout_substitute(&self) -> Option<SubstituteLayout> {
        self.layout_substitute.lock().clone()
    }

    /// The user made the layout in use their own (an edit of its speakers,
    /// their trims or filters, another layout put in its place): it is no
    /// stand-in any more, and is saved like any layout.
    pub fn adopt_layout_in_use(&self) {
        if self.layout_substitute.lock().take().is_some() {
            log::info!("the stand-in speaker layout was edited: it is saved from here on");
        }
    }

    /// Record this host's fallback cadences, once, at boot.
    ///
    /// See [`seed_cadences_from_config`](Self::seed_cadences_from_config) for
    /// what they are for.
    pub fn set_cadence_defaults_hz(&self, meter_hz: f32, diag_hz: f32) {
        self.meter_rate_default_hz_bits
            .store(meter_hz.clamp(1.0, 1000.0).to_bits(), Ordering::Relaxed);
        self.diag_rate_default_hz_bits
            .store(diag_hz.clamp(1.0, 1000.0).to_bits(), Ordering::Relaxed);
    }

    /// This host's fallback meter cadence in Hz.
    pub fn meter_rate_default_hz(&self) -> f32 {
        f32::from_bits(self.meter_rate_default_hz_bits.load(Ordering::Relaxed))
    }

    /// This host's fallback diag cadence in Hz.
    pub fn diag_rate_default_hz(&self) -> f32 {
        f32::from_bits(self.diag_rate_default_hz_bits.load(Ordering::Relaxed))
    }

    /// Apply the config's cadences, falling back to this host's defaults.
    ///
    /// The fallback has to come from the host and not from the caller, because
    /// the callers are not all the host: boot passes the config it loaded, but
    /// so does the live profile switch, which runs inside the OSC dispatcher
    /// and has no idea which host it is serving. Resolving it here is what
    /// stops a profile switch from quietly re-seeding a CLI session at the
    /// embedded host's slower cadence.
    pub fn seed_cadences_from_config(&self, meter_hz: Option<f32>, diag_hz: Option<f32>) {
        self.set_meter_rate_hz(meter_hz.unwrap_or_else(|| self.meter_rate_default_hz()));
        self.set_diag_rate_hz(diag_hz.unwrap_or_else(|| self.diag_rate_default_hz()));
    }

    /// Store the active config file path so the save-config OSC handler can use it.
    /// Made absolute here, once: a relative `--config` names a file where it
    /// was given, and this engine's stores stay next to it whatever the
    /// process's working directory becomes.
    pub fn set_config_path(&self, path: PathBuf) {
        let path = std::path::absolute(&path).unwrap_or(path);
        *self.config_path.lock() = Some(path);
    }

    /// The active config file path, if one was resolved at construction. `None`
    /// means the renderer is running on built-in defaults (no config loaded) —
    /// the very condition Studio surfaces in About to diagnose CLI-vs-host
    /// config mismatches.
    pub fn config_path(&self) -> Option<PathBuf> {
        self.config_path.lock().clone()
    }

    /// Where this engine's stores are: next to its config, whenever that is
    /// set, and only this engine's.
    pub fn stores(&self) -> crate::managed_files::StoreRoot {
        crate::managed_files::StoreRoot::following(Arc::clone(&self.config_path))
    }

    /// Record whether the active config path actually loaded (see field docs).
    pub fn set_config_status(&self, status: Option<String>) {
        *self.config_status.lock() = status;
    }

    pub fn config_status(&self) -> Option<String> {
        self.config_status.lock().clone()
    }

    /// Record the degraded "no decoder" bridge error (see field docs).
    pub fn set_bridge_error(&self, message: Option<String>) {
        *self.bridge_error.lock() = message;
    }

    pub fn bridge_error(&self) -> Option<String> {
        self.bridge_error.lock().clone()
    }

    /// Record the hosting FFI shim's C-ABI version (liborender only; Rust-linked
    /// hosts never call this).
    pub fn set_host_abi(&self, major: u32, minor: u32) {
        *self.host_abi.lock() = Some((major, minor));
    }

    /// Publish the crossover bank the speaker stage just installed. Bumps the
    /// live-state generation only when the facts actually changed, so an
    /// install can call this unconditionally without re-broadcast churn (a
    /// bank swap is rare: topology or engine flip).
    pub fn set_crossover_info(&self, info: CrossoverInfo) {
        self.exchange_crossover_info(&mut Some(info));
    }

    /// Return displaced or duplicate facts to the caller for reclamation.
    pub(crate) fn exchange_crossover_info(&self, info: &mut Option<CrossoverInfo>) {
        self.publish_crossover(self.crossover_info.lock(), info);
    }

    /// Reserve both publications before installing a finished band set. A
    /// control reader can be descheduled while it holds either lock.
    /// On contention leave both facts and the active bank unchanged.
    pub(crate) fn try_band_publication(
        &self,
        grid: Option<crate::evaluation_grid::EvaluationGrid>,
    ) -> Option<impl FnOnce(&mut Option<CrossoverInfo>) + '_> {
        let crossover = self.crossover_info.try_lock()?;
        let installed = if grid.is_some() {
            Some(self.grid.installed.try_lock()?)
        } else {
            None
        };
        Some(move |info: &mut Option<CrossoverInfo>| {
            if let Some(mut slot) = installed {
                *slot = grid;
            }
            self.publish_crossover(crossover, info);
        })
    }

    fn publish_crossover(
        &self,
        mut guard: parking_lot::MutexGuard<'_, Option<CrossoverInfo>>,
        info: &mut Option<CrossoverInfo>,
    ) {
        if info.is_some() && *guard != *info {
            std::mem::swap(&mut *guard, info);
            drop(guard);
            self.bump_live_state();
        }
    }

    /// Facts about the crossover bank in use (see [`CrossoverInfo`]).
    pub fn crossover_info(&self) -> Option<CrossoverInfo> {
        self.crossover_info.lock().clone()
    }

    /// Record why the speaker stage could not build its band engines, for
    /// the OSC listener to broadcast; an empty string clears the error on
    /// the clients. See the field.
    pub fn report_band_build_error(&self, message: String) {
        *self.band_build_error.lock() = Some(message);
    }

    /// Take the band-build outcome reported since the last call, if any.
    pub fn take_band_build_error(&self) -> Option<String> {
        self.band_build_error.lock().take()
    }

    pub fn host_abi(&self) -> Option<(u32, u32)> {
        *self.host_abi.lock()
    }

    pub fn active_topology(&self) -> Arc<RenderTopology> {
        self.topology.load_full()
    }

    pub fn active_layout(&self) -> SpeakerLayout {
        self.active_topology().speaker_layout.clone()
    }

    pub fn editable_layout(&self) -> SpeakerLayout {
        self.editable_layout.lock().clone()
    }

    pub fn with_editable_layout<R>(&self, f: impl FnOnce(&mut SpeakerLayout) -> R) -> R {
        let mut layout = self.editable_layout.lock();
        f(&mut layout)
    }

    /// Publish `topology` whatever the grid requests say (the build itself,
    /// an offline render settling on the calling thread). A rebuild that a
    /// later grid request may have overtaken publishes through
    /// [`Self::publish_topology_if_current`] instead.
    pub fn publish_topology(&self, topology: RenderTopology) {
        self.forget_grid_pair();
        self.topology.store(Arc::new(topology));
    }

    pub fn backend_rebuild_params(&self) -> Option<BackendRebuildParams> {
        *self.backend_rebuild_params.read()
    }

    pub fn set_backend_rebuild_params(&self, params: Option<BackendRebuildParams>) {
        *self.backend_rebuild_params.write() = params;
    }

    /// Tell the render thread the per-object live params changed. Call it
    /// after the write guard is dropped: the render thread loads the live
    /// params after this generation, so a bump it sees comes with the data
    /// (see [`LiveCell`]).
    pub fn mark_object_params_dirty(&self) {
        debug_assert_bumped_after_publish();
        self.object_params_generation
            .fetch_add(1, Ordering::Release);
    }

    /// [`mark_object_params_dirty`](Self::mark_object_params_dirty) for the
    /// per-speaker live params.
    pub fn mark_speaker_params_dirty(&self) {
        debug_assert_bumped_after_publish();
        self.speaker_params_generation
            .fetch_add(1, Ordering::Release);
    }

    /// The last binaural HRIR build's outcome (see the field).
    pub fn binaural_hrir_status(&self) -> Arc<crate::binaural::HrirStatus> {
        self.binaural_hrir_status.load_full()
    }

    /// The last BRIR set load's outcome (see the field).
    pub fn binaural_brir_status(&self) -> Arc<crate::binaural::BrirStatus> {
        self.binaural_brir_status.load_full()
    }

    /// Record a BRIR load's outcome (the BRIR stage's status sink). A loaded
    /// set changes the layout a headphone render pans onto: hosts notice it
    /// through [`Self::render_layout_outdated`].
    pub fn set_binaural_brir_status(&self, status: crate::binaural::BrirStatus) {
        self.binaural_brir_status.store(Arc::new(status));
        self.brir_status_generation.fetch_add(1, Ordering::Release);
        self.bump_live_state();
    }

    /// The head-tracker helper's last status and the helper it is about
    /// (see the field).
    pub fn head_tracker_status(&self) -> Arc<crate::binaural::HeadTrackerReport> {
        self.head_tracker_status.load_full()
    }

    /// Record a head-tracker status about no helper in particular (`off`,
    /// the engine's own failures) and get it broadcast, when it differs.
    pub fn set_head_tracker_status(&self, status: crate::binaural::HeadTrackerStatus) {
        let selection = self.live.read().binaural.tracking.helper_selection;
        let report = crate::binaural::HeadTrackerReport {
            status,
            about: None,
            selection,
        };
        if **self.head_tracker_status.load() == report {
            return;
        }
        self.head_tracker_status.store(Arc::new(report));
        self.bump_live_state();
    }

    /// Record the status of the helper `about` names, as reported for the
    /// selection `selection` (the
    /// [`HeadTracking::helper_selection`](crate::binaural::HeadTracking::helper_selection)
    /// its producer was started under), and get it broadcast, only when it
    /// differs, so a helper repeating itself costs nothing.
    ///
    /// A report that is not about what the options call for now is refused
    /// (`false`) and replaces nothing: another helper's, or the same
    /// helper's from before it was left and chosen again, delivered late.
    pub fn set_head_tracker_status_about(
        &self,
        status: crate::binaural::HeadTrackerStatus,
        about: crate::binaural::HelperSpec,
        selection: u64,
    ) -> bool {
        // Checked against the report it replaces, and again if another was
        // recorded meanwhile: a change of the options followed by the
        // engine's own status (about no helper) must not be overwritten by a
        // report that was current when it arrived.
        let mut replaced = self.head_tracker_status.load_full();
        loop {
            {
                let live = self.live.read();
                if live.binaural.wanted_helper() != Some(about)
                    || selection != live.binaural.tracking.helper_selection
                {
                    return false;
                }
            }
            if replaced.status == status
                && replaced.about == Some(about)
                && replaced.selection == selection
            {
                return true;
            }
            let report = Arc::new(crate::binaural::HeadTrackerReport {
                status: status.clone(),
                about: Some(about),
                selection,
            });
            let previous = self.head_tracker_status.compare_and_swap(&replaced, report);
            if Arc::ptr_eq(&previous, &replaced) {
                break;
            }
            replaced = Arc::clone(&previous);
        }
        self.bump_live_state();
        true
    }

    /// The last filter set the output correction stage prepared.
    pub fn output_correction_status(
        &self,
    ) -> Arc<crate::output_correction::OutputCorrectionStatus> {
        self.output_correction_status.load_full()
    }

    /// Record a prepared filter set (the stage's status sink) and get it
    /// broadcast.
    pub fn set_output_correction_status(
        &self,
        status: crate::output_correction::OutputCorrectionStatus,
    ) {
        self.output_correction_status.store(Arc::new(status));
        self.bump_live_state();
    }

    /// Whether a host follows [`Self::render_layout_outdated`] itself (see
    /// the field). The OSC listener claims it while it runs.
    pub fn set_relayout_by_host(&self, on: bool) {
        self.relayout_by_host.store(on, Ordering::Release);
    }

    pub fn relayout_by_host(&self) -> bool {
        self.relayout_by_host.load(Ordering::Acquire)
    }

    /// What [`Self::render_layout_outdated`] depends on that can move without
    /// the live params changing: the BRIR status generation, the layout the
    /// last rebuild was for, and whether a host follows it. The render thread
    /// compares it each frame (three loads) and only then asks the question.
    pub fn render_layout_fingerprint(&self) -> (u64, u64, bool) {
        (
            self.brir_status_generation.load(Ordering::Acquire),
            self.render_layout_key.load(Ordering::Acquire),
            self.relayout_by_host(),
        )
    }

    /// Record the width the speaker stage was opened with (see the field).
    pub fn set_speaker_stage_width(&self, width: usize) {
        self.speaker_stage_width.store(width, Ordering::Relaxed);
    }

    /// Width of the running speaker stage; zero until a renderer reports it.
    pub fn speaker_stage_width(&self) -> usize {
        self.speaker_stage_width.load(Ordering::Relaxed)
    }

    /// The layout a headphone render with a BRIR source pans onto, when one
    /// applies, and the room it pans in: the output is binaural, the source
    /// is a BRIR set, and that file's set is resident. The room is the
    /// measured one the set's loudspeakers stand in
    /// ([`crate::binaural::brir::MeasuredRoom`]), with the user's front/rear
    /// blend, which is a panning policy rather than a room; the loudspeakers
    /// are placed in it as fractions, so the stage's warp returns each to
    /// its measured position and an object is panned among them in the
    /// room's own metric, not the user's room's (#803). `Ok(None)` otherwise
    /// (the editable layout applies, in the live room); `Err` when the set's
    /// layout cannot be used (too wide for the speaker stage, or not a valid
    /// layout), which also falls back to the editable one.
    pub fn brir_layout(&self) -> Result<Option<BrirLayout>, String> {
        let Some((loaded, center_blend)) =
            self.brir_set_in_use(|loaded, live| (loaded.clone(), live.room_ratio_center_blend))
        else {
            return Ok(None);
        };
        let measured = crate::binaural::brir::MeasuredRoom::of(
            &loaded.emitter_positions,
            loaded.room_corners_m,
        );
        let room = measured.ratios(center_blend);
        let layout = SpeakerLayout::from_brir_emitters(
            &loaded.emitter_positions,
            &room,
            measured.radius_m(),
        )
        .map_err(|e| e.to_string())?;
        let width = self.speaker_stage_width.load(Ordering::Relaxed);
        if !Self::brir_layout_fits(&loaded.emitter_positions, width) {
            return Err(format!(
                "the BRIR set needs {} virtual speakers (with the LFE) but the renderer \
                 was opened with {width}; it renders on the speaker layout instead",
                layout.num_speakers()
            ));
        }
        Ok(Some(BrirLayout {
            layout,
            room,
            measured,
        }))
    }

    /// Whether the layout of a set's `emitters` - its panned loudspeakers
    /// and the LFE bus ([`crate::binaural::brir::measured_room_buses`]) -
    /// fits a speaker stage of `width` (0: not reported yet, assumed to fit).
    fn brir_layout_fits(emitters: &[[f32; 3]], width: usize) -> bool {
        width == 0 || crate::binaural::brir::measured_room_buses(emitters) <= width
    }

    /// `f` of the resident BRIR set and the live params when a headphone
    /// render uses the set.
    fn brir_set_in_use<R>(
        &self,
        f: impl FnOnce(&crate::binaural::BrirSummary, &LiveParams) -> R,
    ) -> Option<R> {
        let status = self.binaural_brir_status();
        let loaded = status.loaded.as_ref()?;
        let live = self.live.read();
        let in_use = live.binaural.output_mode == OutputMode::Binaural
            && matches!(
                &live.binaural.hrir_source,
                crate::binaural::HrirSource::Brir(path) if **path == *status.path
            );
        in_use.then(|| f(loaded, &live))
    }

    /// The [`Self::render_layout_key`] a rebuild prepared now would record:
    /// the BRIR status generation while a set's layout applies, else 0.
    /// Builds no layout.
    fn wanted_render_layout_key(&self) -> u64 {
        // Read before the status: a load landing in between then reads as
        // outdated once more, never as current with the older set.
        let generation = self.brir_status_generation.load(Ordering::Acquire);
        let width = self.speaker_stage_width.load(Ordering::Relaxed);
        match self
            .brir_set_in_use(|loaded, _| Self::brir_layout_fits(&loaded.emitter_positions, width))
        {
            Some(true) => generation,
            _ => 0,
        }
    }

    /// `true` when the published topology was not prepared for the layout
    /// the render should pan onto: a BRIR set landed or went away, or the
    /// output switched between speakers and headphones with one selected.
    /// Hosts poll it and rebuild the topology
    /// ([`Self::prepare_topology_rebuild`] picks the layout). Cheap: no
    /// layout is built unless a BRIR set is in use.
    pub fn render_layout_outdated(&self) -> bool {
        self.wanted_render_layout_key() != self.render_layout_key.load(Ordering::Acquire)
    }

    /// Signal that live state changed and should be re-broadcast to clients.
    pub fn bump_live_state(&self) {
        self.live_state_generation.fetch_add(1, Ordering::Relaxed);
    }

    pub fn live_state_generation(&self) -> u64 {
        self.live_state_generation.load(Ordering::Relaxed)
    }

    /// Bump the geometry generation: the next recompute will rebuild the gain
    /// models from scratch (used for changes that alter triangulation / metrics).
    pub fn bump_geometry_generation(&self) {
        self.geometry_generation.fetch_add(1, Ordering::Relaxed);
    }

    pub fn geometry_generation(&self) -> u64 {
        self.geometry_generation.load(Ordering::Relaxed)
    }

    /// Bump the options epoch: a `REPLAN`-flagged live option changed, so the
    /// synthesized-object plan signatures must invalidate (see [`crate::options`]).
    /// Like the params generations, bumped after the write guard is dropped
    /// and read before the live params are loaded.
    pub fn bump_options_epoch(&self) {
        debug_assert_bumped_after_publish();
        self.options_epoch.fetch_add(1, Ordering::Release);
    }

    pub fn options_epoch(&self) -> u64 {
        self.options_epoch.load(Ordering::Acquire)
    }

    /// Flag that output clipping was detected this frame on `speaker_idx`
    /// (lock-free, audio-thread safe).
    pub fn note_clip(&self, speaker_idx: usize) {
        self.clip_pending
            .store(speaker_idx as i32, Ordering::Relaxed);
    }

    /// Atomically read and clear the clip flag. Returns `Some(speaker_idx)` if
    /// clipping was flagged since the last call, else `None`.
    pub fn take_clip_pending(&self) -> Option<usize> {
        let idx = self.clip_pending.swap(-1, Ordering::Relaxed);
        (idx >= 0).then_some(idx as usize)
    }

    /// Plan a rebuild of the render topology on the layout the render pans
    /// onto: the resident BRIR set's emitters while a headphone render uses
    /// one ([`Self::brir_layout`]), the editable layout otherwise. Records
    /// which, for [`Self::render_layout_outdated`], and invalidates the gain
    /// model when that is another layout than the last rebuild's: whatever
    /// asked for the rebuild (an evaluation-only edit reuses the model), the
    /// previous layout's triangulation cannot serve this one.
    pub fn prepare_topology_rebuild(&self) -> Option<TopologyBuildPlan> {
        let key = self.wanted_render_layout_key();
        // Recorded whatever comes of it: a set whose layout cannot be built
        // falls back to the editable layout once, not on every poll.
        let previous = self.render_layout_key.swap(key, Ordering::AcqRel);
        if previous != key {
            // Before the plan below captures the generation.
            self.bump_geometry_generation();
        }
        let brir = if key == 0 {
            None
        } else {
            self.brir_layout().unwrap_or_else(|e| {
                log::warn!("BRIR layout not used: {e}");
                None
            })
        };
        let (layout, room, measured_room) = match brir {
            Some(brir) => (brir.layout, brir.room, Some(brir.measured)),
            None => (
                self.editable_layout(),
                RoomRatios::of_live(&self.live.read()),
                None,
            ),
        };
        let mut plan = self.prepare_topology_rebuild_for_layout(layout, room)?;
        plan.brir_layout = measured_room.is_some();
        plan.measured_room = measured_room;
        Some(plan)
    }

    /// Plan a rebuild of the render topology on `layout`, panning in `room`:
    /// the live room for the editable layout and its bands, a measured room
    /// for a BRIR set's loudspeakers ([`Self::prepare_topology_rebuild`]
    /// picks both). The plan places the layout's cartesian speakers in it
    /// and the built topology records it for its objects
    /// ([`RenderTopology::room`]).
    pub fn prepare_topology_rebuild_for_layout(
        &self,
        layout: SpeakerLayout,
        room: RoomRatios,
    ) -> Option<TopologyBuildPlan> {
        let live = self.live.read();
        // Negative z is a live setting (the bridge's hint, or the user's in
        // a forced grid), not the build's fact: the gain models and the
        // polar grid take it from the live params.
        let allow_negative_z = live.evaluation.allow_negative_z;
        let backend_rebuild_params = self.backend_rebuild_params().map(|mut params| {
            params.allow_negative_z = allow_negative_z;
            if let Some(vbap) = params.vbap.as_mut() {
                vbap.allow_negative_z = allow_negative_z;
            }
            params
        });
        let evaluation_build_config =
            evaluation_build_config_from_live(&live, room, allow_negative_z);
        let grid = crate::evaluation_grid::EvaluationGrid::of_live(
            &live,
            backend_rebuild_params
                .map(|params| params.preferred_evaluation_mode())
                .unwrap_or(PreferredEvaluationMode::PrecomputedCartesian),
        );
        // Read before the geometry: a request made meanwhile then reads as
        // newer than this plan.
        let grid_generation = self.grid_generation();
        let geometry_generation = self.geometry_generation();
        let registry = self.backend_registry.read();
        // File-kind handles are resolved to absolute renderer paths here too, so
        // the backend's `build_plan` opens a real path (mirrors `available_backends`).
        let backend_params = self.resolved_backend_params(&registry);
        prepare_topology_build_plan(
            &registry,
            layout,
            &live,
            room,
            backend_rebuild_params,
            &backend_params,
            evaluation_build_config,
        )
        .map(|mut plan| {
            plan.geometry_generation = geometry_generation;
            plan.grid = Some(grid);
            plan.grid_generation = grid_generation;
            plan.table_recorder = self.table_recorder.read().clone();
            plan.table_file = self.table_file();
            plan
        })
    }

    /// Build a band-aware speaker gain table and serialize it for transfer.
    ///
    /// For each crossover band (`compute_bands`), builds the band-restricted
    /// topology as `BandRenderer` does, one or two speakers included, and
    /// samples it over the SAME cartesian grid as the full table,
    /// scattering band-local gains into full speaker-index order. Layouts with no
    /// crossover yield a single band (= the full layout). The result is cached raw
    /// and serialized per speaker for transfer (see [`crate::band_gaintable`]).
    pub fn build_band_gaintable_full(
        &self,
    ) -> anyhow::Result<crate::band_gaintable::BandGaintableFull> {
        use rayon::prelude::*;

        let topology = self.active_topology();
        let layout = topology.speaker_layout.clone();
        let speaker_count = layout.speakers.len();

        // Every band's gains are kept, so all of them count in the budget.
        let bands = crate::crossover::compute_bands(&layout);

        // Same cartesian grid the full gain table uses.
        let (x_positions, y_positions, z_positions, template) = {
            let live = self.live.read();
            // The published topology's room: the bands are built from its
            // layout, so the table reads positions in the room its speakers
            // were placed in. Its distance settings too, which its bands
            // render with (`DistanceSettings`).
            let mut config = evaluation_build_config_from_live(
                &live,
                topology.room,
                live.evaluation.allow_negative_z,
            );
            topology.distance.pin(&mut config);
            // The axes below are as long as the sizes asked for: refuse a
            // grid past the table budget before allocating them.
            let c = &config.cartesian;
            crate::render_backend::check_table_budget(
                "cartesian",
                &[
                    c.x_size.max(2),
                    c.y_size.max(2),
                    c.z_size.max(2).saturating_add(c.z_neg_size),
                ],
                speaker_count,
                bands.len(),
            )?;
            (
                crate::render_backend::evenly_spaced_axis(
                    config.cartesian.x_size.max(2),
                    -1.0,
                    1.0,
                ),
                crate::render_backend::evenly_spaced_axis(
                    config.cartesian.y_size.max(2),
                    -1.0,
                    1.0,
                ),
                crate::render_backend::cartesian_z_axis(
                    config.cartesian.z_size.max(2),
                    config.cartesian.z_neg_size,
                ),
                config.request_template,
            )
        };
        let (nx, ny, nz) = (x_positions.len(), y_positions.len(), z_positions.len());
        let cell_count = nx * ny * nz;

        let mut band_meta: Vec<(f32, f32)> = Vec::with_capacity(bands.len());
        let mut band_gains_all: Vec<Vec<f32>> = Vec::with_capacity(bands.len());
        for band in &bands {
            band_meta.push((band.low_hz, band.high_hz));
            let indices = band.speaker_indices.clone();
            let n = indices.len();
            let mut gains = vec![0.0f32; cell_count * speaker_count];
            // Every band with a speaker has an engine, as `BandRenderer`
            // builds it: one or two speakers have no triangle, but their
            // engine still attenuates with distance and pans between two.
            if n > 0 {
                let band_layout = crate::speaker_layout::SpeakerLayout {
                    radius_m: layout.radius_m,
                    speakers: indices
                        .iter()
                        .map(|&i| layout.speakers[i].clone())
                        .collect(),
                };
                let mut plan = self
                    .prepare_topology_rebuild_for_layout(band_layout, topology.room)
                    .ok_or_else(|| anyhow::anyhow!("failed to prepare band topology"))?;
                topology.distance.pin(&mut plan.evaluation_build_config);
                let band_topology = plan.build_band_topology_reusing(None)?;
                // The band's own gains, one row of `n` per cell, then scattered
                // to the layout's speakers.
                let backend = &band_topology.backend;
                let mut per_cell = vec![0.0f32; cell_count * n];
                crate::background_pool::install(|| {
                    per_cell.par_chunks_mut(n).enumerate().for_each_init(
                        || backend.new_scratch(),
                        |scratch, (idx, cell)| {
                            let xi = idx % nx;
                            let yi = (idx / nx) % ny;
                            let zi = idx / (nx * ny);
                            let mut req = template;
                            req.adm_position = [
                                x_positions[xi] as f64,
                                y_positions[yi] as f64,
                                z_positions[zi] as f64,
                            ];
                            backend.compute_gains(&req, scratch, cell);
                        },
                    )
                });
                for (idx, cell) in per_cell.chunks_exact(n).enumerate() {
                    let base = idx * speaker_count;
                    for (gi, &g) in cell.iter().enumerate() {
                        gains[base + indices[gi]] = g;
                    }
                }
            }
            band_gains_all.push(gains);
        }

        let band_fields = band_meta
            .into_iter()
            .zip(band_gains_all)
            .map(
                |((low_hz, high_hz), gains)| crate::band_gaintable::BandField {
                    low_hz,
                    high_hz,
                    gains,
                },
            )
            .collect();
        // Speaker positions ride along for the centroid-jump derived field —
        // already in the same normalised [-1, 1] cube as the grid.
        let speaker_positions = layout.speakers.iter().map(|s| [s.x, s.y, s.z]).collect();
        Ok(crate::band_gaintable::BandGaintableFull {
            x_positions,
            y_positions,
            z_positions,
            speaker_count,
            speaker_positions,
            bands: band_fields,
        })
    }

    /// Mark live params as dirty: changed since they were last saved to (or
    /// loaded from) the config file. Clients learn it from
    /// `/state/config/saved`.
    pub fn mark_dirty(&self) {
        self.config_dirty.store(true, Ordering::Relaxed);
    }

    /// Mark live params as clean: they match the config file (just saved, or
    /// just adopted from it).
    pub fn mark_clean(&self) {
        self.config_dirty.store(false, Ordering::Relaxed);
    }

    pub fn set_input_path(&self, input_path: Option<String>) {
        *self.input_path.lock() = input_path;
    }

    pub fn input_path(&self) -> Option<String> {
        self.input_path.lock().clone()
    }

    pub fn set_bridge_paths(&self, paths: Vec<PathBuf>) {
        *self.bridge_paths.lock() = paths;
    }

    pub fn bridge_paths(&self) -> Vec<PathBuf> {
        self.bridge_paths.lock().clone()
    }

    pub fn set_bridges_status(&self, status: Vec<BridgeStatus>) {
        *self.bridges_status.lock() = status;
    }

    pub fn bridges_status(&self) -> Vec<BridgeStatus> {
        self.bridges_status.lock().clone()
    }

    /// The first bridge asked for, for clients that only know one.
    pub fn first_bridge_path(&self) -> Option<PathBuf> {
        self.bridge_paths.lock().first().cloned()
    }

    pub fn set_bridge_supported_drc_modes(&self, modes: Vec<String>) {
        *self.bridge_supported_drc_modes.lock() = modes;
    }

    pub fn bridge_supported_drc_modes(&self) -> Vec<String> {
        self.bridge_supported_drc_modes.lock().clone()
    }
}

#[cfg(test)]
mod tracking_write_tests {
    use crate::binaural::HeadTrackingSource;

    /// Every way to change where poses come from drops the samples of the
    /// stream before, and the other options keep them.
    #[test]
    fn a_change_of_stream_forgets_the_samples_of_the_one_before() {
        use crate::binaural::{CalibrationStep, HeadPose, HeadTracking, HeadTrackingFormat};
        let control = crate::test_support::fixture_control();
        let write = |f: &dyn Fn(&mut HeadTracking)| f(&mut control.live.write().binaural.tracking);
        let captured = || {
            let live = control.live.read();
            let t = &live.binaural.tracking;
            (t.last_raw.is_some(), t.calibration.step())
        };
        let feed = || {
            write(&|t| {
                t.ingest(
                    HeadPose::from_euler_deg(90.0, 0.0, 0.0),
                    HeadPose::identity(),
                    std::time::Instant::now(),
                );
                t.calibrate(CalibrationStep::Front).unwrap();
            });
            assert_eq!(captured(), (true, 1));
        };
        let changes: [&dyn Fn(&mut HeadTracking); 5] = [
            &|t| t.address = Some("/rot".into()),
            &|t| t.format = HeadTrackingFormat::Euler,
            &|t| t.source = HeadTrackingSource::Sony,
            &|t| t.sony_port = 4251,
            &|t| t.source = HeadTrackingSource::Nx,
        ];
        for (i, change) in changes.iter().enumerate() {
            feed();
            write(change);
            assert_eq!(captured(), (false, 0), "change {i}");
            let reference = control.live.read().binaural.tracking.reference;
            write(&|t| assert!(t.recenter().is_err(), "change {i}"));
            let live = control.live.read();
            assert_eq!(live.binaural.tracking.reference, reference, "change {i}");
        }
        // An unrelated write shares the address with the copy it started from.
        let address = || {
            control
                .live
                .read()
                .binaural
                .tracking
                .address
                .clone()
                .unwrap()
        };
        let before = address();
        control.live.write().master_gain = 0.25;
        assert!(std::sync::Arc::ptr_eq(&before, &address()));
        // Nx reads neither the port nor the OSC options.
        feed();
        write(&|t| {
            t.sony_port = 4243;
            t.address = None;
            t.smoothing = 0.5;
            t.invert = true;
        });
        assert_eq!(captured(), (true, 1));
    }
    /// A change of sensor retires the pose the sensor of before left: the
    /// new one may never send any, and nothing else would bring the head
    /// back. A pose set by hand is not the stream's, and stays, also when it
    /// is the very value the stream left.
    #[test]
    fn a_change_of_stream_retires_the_pose_of_the_one_before() {
        use crate::binaural::{HeadPose, HeadTracking, HeadTrackingFormat};
        let turned = HeadPose::from_euler_deg(90.0, 0.0, 0.0);
        let by_hand = HeadPose::from_euler_deg(-30.0, 0.0, 0.0);
        type Change<'a> = &'a dyn Fn(&mut HeadTracking);
        let changes: [Change; 4] = [
            &|t| t.source = HeadTrackingSource::Nx,
            &|t| t.source = HeadTrackingSource::Sony,
            &|t| t.address = Some("/other".into()),
            &|t| t.address = None,
        ];
        let tracked = || HeadTracking {
            address: Some("/rot".into()),
            smoothing: 0.0,
            ..HeadTracking::default()
        };
        for (i, change) in changes.iter().enumerate() {
            let control = crate::test_support::fixture_control();
            let pose = || control.live.read().binaural.head_pose;
            let feed = || {
                let mut live = control.live.write();
                let current = live.binaural.head_pose;
                live.binaural.head_pose =
                    live.binaural
                        .tracking
                        .ingest(turned, current, std::time::Instant::now());
            };
            // The stream's pose goes with the stream…
            control.live.write().binaural.tracking = tracked();
            feed();
            assert_eq!(pose(), turned.conjugate(), "change {i}");
            change(&mut control.live.write().binaural.tracking);
            assert_eq!(pose(), HeadPose::identity(), "change {i}");
            // …one set by hand after it stays, its value the stream's
            // included, and so does one set in the same write as the change.
            for manual in [by_hand, turned.conjugate()] {
                control.live.write().binaural.tracking = tracked();
                feed();
                control.live.write().binaural.set_manual_pose(manual);
                change(&mut control.live.write().binaural.tracking);
                assert_eq!(pose(), manual, "by hand, change {i}");
            }
            control.live.write().binaural.tracking = tracked();
            feed();
            {
                let mut live = control.live.write();
                change(&mut live.binaural.tracking);
                live.binaural.set_manual_pose(by_hand);
            }
            assert_eq!(pose(), by_hand, "same write, change {i}");
        }
        // What leaves the sensor as it is leaves the pose: the other
        // options, and the same sensor read in another format.
        let control = crate::test_support::fixture_control();
        control.live.write().binaural.tracking = tracked();
        {
            let mut live = control.live.write();
            let current = live.binaural.head_pose;
            live.binaural.head_pose =
                live.binaural
                    .tracking
                    .ingest(turned, current, std::time::Instant::now());
        }
        control.live.write().binaural.tracking.smoothing = 0.5;
        control.live.write().binaural.tracking.invert = true;
        control.live.write().master_gain = 0.5;
        control.live.write().binaural.tracking.format = HeadTrackingFormat::Euler;
        assert_eq!(control.live.read().binaural.head_pose, turned.conjugate());
    }
}

#[cfg(test)]
mod helper_selection_tests {
    use crate::binaural::HeadTrackingSource;

    /// A helper source left and chosen again is another selection: what was
    /// recorded for the first one (a device, a battery, a state) is not
    /// shown for the second, and a report of the first delivered late is
    /// refused. Every way to call for another helper counts, and nothing
    /// else does.
    #[test]
    fn the_helper_selection_counts_the_changes_of_helper() {
        use crate::binaural::{HeadTrackerStatus, HelperSpec, HelperState};
        let control = crate::test_support::fixture_control();
        control.live.write().binaural.output_mode = super::OutputMode::Binaural;
        control.live.write().binaural.tracking.source = HeadTrackingSource::Sony;
        let spec = || HelperSpec::from_tracking(&control.live.read().binaural.tracking).unwrap();
        let selection = || control.live.read().binaural.tracking.helper_selection;
        let receiving = |device: &str| HeadTrackerStatus {
            state: HelperState::Receiving,
            device: Some(device.into()),
            battery: Some(80.0),
            message: None,
        };
        let shown = || {
            let live = control.live.read();
            let binaural = live.binaural.output_mode == super::OutputMode::Binaural;
            control
                .head_tracker_status()
                .shown_for(&live.binaural.tracking, binaural)
                .and_then(|status| status.device.clone())
        };
        let first = spec();
        let start = selection();
        assert!(control.set_head_tracker_status_about(receiving("old"), first, start));
        assert_eq!(shown().as_deref(), Some("old"));

        // Writes the helper does not depend on keep the selection.
        control.live.write().binaural.tracking.smoothing = 0.5;
        control.live.write().binaural.tracking.helper_selection = 0;
        control.live.write().master_gain = 0.5;
        assert_eq!(selection(), start);
        assert_eq!(shown().as_deref(), Some("old"));

        // Each round trip ends on the same options, which call for the same
        // helper, and on another selection.
        type Write<'a> = &'a dyn Fn(&mut super::LiveParams);
        let trips: [(Write, Write); 4] = [
            (&|l| l.binaural.tracking.sony_port = 5000, &|l| {
                l.binaural.tracking.sony_port = crate::binaural::DEFAULT_SONY_PORT
            }),
            (
                &|l| l.binaural.tracking.source = HeadTrackingSource::Osc,
                &|l| l.binaural.tracking.source = HeadTrackingSource::Sony,
            ),
            (
                &|l| l.binaural.tracking.source = HeadTrackingSource::Nx,
                &|l| l.binaural.tracking.source = HeadTrackingSource::Sony,
            ),
            (
                &|l| l.binaural.output_mode = super::OutputMode::SpeakerArray,
                &|l| l.binaural.output_mode = super::OutputMode::Binaural,
            ),
        ];
        let mut last = start;
        for (i, (away, back)) in trips.iter().enumerate() {
            away(&mut control.live.write());
            assert_eq!(shown(), None, "away {i}");
            // Its producer still reports while the options are elsewhere.
            let state = control.live_state_generation();
            assert!(!control.set_head_tracker_status_about(receiving("late"), first, last));
            back(&mut control.live.write());
            assert_eq!(spec(), first, "trip {i}");
            assert!(selection() > last, "trip {i}");
            // The report of before is not shown again, and one held back
            // from that selection is refused: it replaces nothing.
            assert_eq!(shown(), None, "back {i}");
            assert!(!control.set_head_tracker_status_about(receiving("late"), first, last));
            assert_eq!(shown(), None, "late {i}");
            assert_eq!(control.live_state_generation(), state, "late {i}");
            // The producer started for the new selection is taken.
            last = selection();
            assert!(control.set_head_tracker_status_about(receiving("new"), first, last));
            assert_eq!(shown().as_deref(), Some("new"), "trip {i}");
            assert!(control.live_state_generation() > state, "broadcast {i}");
        }
        // The same status under the same selection is recorded once.
        let state = control.live_state_generation();
        assert!(control.set_head_tracker_status_about(receiving("new"), first, last));
        assert_eq!(control.live_state_generation(), state);
        // Away and back within one write is no other helper.
        {
            let mut live = control.live.write();
            live.binaural.tracking.source = HeadTrackingSource::Nx;
            live.binaural.tracking.source = HeadTrackingSource::Sony;
        }
        assert_eq!(selection(), last);
        assert_eq!(shown().as_deref(), Some("new"));

        // Another helper's late report does not displace the current one's.
        control.live.write().binaural.tracking.source = HeadTrackingSource::Nx;
        let nx = spec();
        let now = selection();
        assert!(control.set_head_tracker_status_about(receiving("nx"), nx, now));
        for stale in [last, now] {
            assert!(!control.set_head_tracker_status_about(receiving("late"), first, stale));
        }
        assert!(!control.set_head_tracker_status_about(receiving("late"), nx, last));
        assert_eq!(shown().as_deref(), Some("nx"));
        // One about no helper in particular always is.
        control.set_head_tracker_status(HeadTrackerStatus::engine(HelperState::Error, None));
        assert_eq!(control.head_tracker_status().state, HelperState::Error);
    }

    /// The helper sessions ended stay ended when the params are replaced
    /// whole (a profile applied to the running engine starts from the
    /// defaults): a pose of an ended session is not accepted again.
    #[test]
    fn the_ended_helper_sessions_survive_a_replacement_of_the_params() {
        let control = crate::test_support::fixture_control();
        let session = || control.live.read().binaural.tracking.helper_session;
        control
            .live
            .write()
            .binaural
            .tracking
            .end_helper_sessions(5);
        assert_eq!(session(), 5);
        *control.live.write() = super::LiveParams::default();
        assert_eq!(session(), 5, "replaced by the defaults");
        control.live.write().binaural.tracking = Default::default();
        assert_eq!(session(), 5, "the tracking block replaced");
        control.live.write().binaural.tracking.helper_session = 2;
        assert_eq!(session(), 5, "never lowered");
        control
            .live
            .write()
            .binaural
            .tracking
            .end_helper_sessions(4);
        assert_eq!(session(), 5, "a late call for an older session");
        control
            .live
            .write()
            .binaural
            .tracking
            .end_helper_sessions(6);
        assert_eq!(session(), 6);
    }
}

#[cfg(test)]
mod gain_ceiling_tests {
    use super::*;

    /// One gain ceiling, linear and in dB: a layout's `gain_db` never turns
    /// into more than a control may set.
    #[test]
    fn every_gain_representation_shares_one_ceiling() {
        assert!((20.0 * MAX_LINEAR_GAIN.log10() - MAX_GAIN_DB).abs() < 1e-3);
        assert!(is_settable_gain(MAX_LINEAR_GAIN));
        for refused in [MAX_LINEAR_GAIN + 0.01, -0.1, f32::NAN, f32::INFINITY] {
            assert!(!is_settable_gain(refused), "{refused}");
        }
        assert!(speaker_gain_linear(60.0) <= MAX_LINEAR_GAIN);
        assert!(speaker_gain_linear(MAX_GAIN_DB) <= MAX_LINEAR_GAIN);
        assert!((speaker_gain_linear(6.0) - 1.995).abs() < 1e-2);
    }
}

#[cfg(test)]
mod stand_in_room_tests {
    use super::StandInRoom;

    /// The Studio's room form re-bases the ratios on the width and sends
    /// the radius with them: the same room in metres. A depth, a height, a
    /// rear or lower extent, or a radius changed alone is another.
    #[test]
    fn a_room_is_compared_in_metres() {
        let room = StandInRoom {
            scaled: false,
            ratios: [2.0, 3.0, 1.0],
            rear: 1.5,
            lower: 0.5,
            radius_m: 1.0,
        };
        assert!(room.same_metres([2.0, 3.0, 1.0], 1.5, 0.5, 1.0));
        assert!(
            room.same_metres([1.0, 1.5, 0.5], 0.75, 0.25, 2.0),
            "re-based"
        );
        for (what, ratios, rear, lower, radius) in [
            ("front", [2.0, 4.0, 1.0], 1.5, 0.5, 1.0),
            ("height", [2.0, 3.0, 1.2], 1.5, 0.5, 1.0),
            ("rear", [2.0, 3.0, 1.0], 2.0, 0.5, 1.0),
            ("lower", [2.0, 3.0, 1.0], 1.5, 0.6, 1.0),
            ("radius", [2.0, 3.0, 1.0], 1.5, 0.5, 1.5),
            ("width", [1.0, 1.5, 0.5], 0.75, 0.25, 1.0),
        ] {
            assert!(!room.same_metres(ratios, rear, lower, radius), "{what}");
        }
    }
}
