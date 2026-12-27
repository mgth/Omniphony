//! Spatial audio renderer using VBAP
//!
//! This module handles rendering spatial object audio to speaker channels
//! using Vector-Based Amplitude Panning (VBAP).
//!
//! # Architecture
//!
//! 1. **Initialization**: Create `SpatialRenderer` with speaker layout
//! 2. **Per-Frame Rendering**: For each decoded audio frame with spatial metadata:
//!    - Extract object positions from metadata
//!    - Convert ADM coordinates to spherical (az/el)
//!    - Get VBAP gains for each object
//!    - Mix object audio into speaker channels
//! 3. **Output**: Return speaker-rendered audio samples
//!
//! # Example
//!
//! ```ignore
//! use omniphony_renderer::spatial_renderer::{RendererSpec, SpatialRenderer};
//! use omniphony_renderer::speaker_layout::SpeakerLayout;
//! use omniphony_renderer::spatial_vbap::{DistanceModel, VbapTableMode};
//!
//! // Load speaker layout
//! let layout = SpeakerLayout::preset("7.1.4")?;
//!
//! // Create renderer with VBAP configuration (see `RendererSpec` for each field)
//! let renderer = SpatialRenderer::new(RendererSpec {
//!     speaker_layout: layout,
//!     sample_rate: 48000,
//!     az_res_deg: 1,
//!     el_res_deg: 1,
//!     table_mode: VbapTableMode::Polar,
//!     // …
//! })?;
//!
//! // Render objects for a frame (in decode loop)
//! let speaker_samples = renderer.render_frame(
//!     &decoded_access_unit,
//!     &spatial_metadata,
//!     bed_channel_count,
//! )?;
//! ```

use crate::live_params::{RampMode, RendererControl};
use crate::ramp_strategy::{PositionRampStrategy, RampContext, RampRenderParams, RampStrategy};

use crate::dsp::db::{db_to_linear, linear_to_db};
use crate::dsp::ensure_denormals_flushed;
use crate::spatial_vbap::DistanceModel;
use anyhow::Result;
use std::sync::Arc;

mod cascade;
mod components;
mod construction;
mod layout_follower;
mod schedule;
pub use construction::{RendererBuild, RendererSpec};
mod speaker_stage;
use components::ChannelState;
pub use components::{GAIN_DB_NEG_INF, RenderedFrame, SpatialChannelEvent, gain_db_to_linear};
use speaker_stage::SpeakerRenderStage;

/// Snapshot of `LiveParams` taken at the start of each render frame.
///
/// Holding this snapshot (rather than keeping the `RwLock` locked) allows the
/// OSC listener to write new values at any time without blocking the render
/// thread between samples.
struct LiveSnapshot<'a> {
    master_gain: f32,
    object_params: &'a [crate::live_params::ObjectLiveParams],
    /// The source box, `None` while it mutes nothing.
    source_bounds: Option<crate::live_params::SourceBounds>,
    /// "Mute static objects" in this block; `None` while it is off.
    static_mute: Option<StaticMute>,
    ramp_mode: RampMode,
    sample_ramp_stride: usize,
    use_loudness: bool,
    auto_gain: bool,
    auto_gain_ceiling_db: f32,
    speaker_params: &'a [crate::live_params::SpeakerLiveParams],
    /// Running speaker test, `None` in normal operation.
    speaker_test: Option<crate::live_params::SpeakerTest>,
    /// Running object test, `None` in normal operation.
    object_test: Option<crate::live_params::ObjectTest>,
    /// Orbit applied to it. Inert at diameter 0.
    object_test_rotation: crate::live_params::ObjectTestRotation,
    /// The room the objects pan in: the published topology's, in which its
    /// speakers were placed (`RenderTopology::room`), not the live params'
    /// — the two only agree on the editable layout once a room edit's
    /// rebuild has landed, and never on a BRIR set's loudspeakers, which
    /// stand in their measured room.
    room_ratio: [f32; 3],
    room_ratio_rear: f32,
    room_ratio_lower: f32,
    room_ratio_center_blend: f32,
    /// The distance diffuse and the distance model: those of the topology
    /// the installed bands were built for, which built them with these and
    /// with the metrics that go with them ([`RenderTopology::distance`]).
    /// Not the live params', nor the published topology's: a model changed
    /// with its metric would be applied with the old one until the new bands
    /// land, or for good if they could not be built.
    use_distance_diffuse: bool,
    distance_diffuse_threshold: f32,
    distance_diffuse_curve: f32,
    diffuse_mirror_axes: crate::spatial_vbap::MirrorAxes,
    distance_model: DistanceModel,
}

/// "Mute static objects" in a block: every input channel that is not moving
/// on its first sample is muted, and every fixed channel, which never moves.
#[derive(Clone, Copy, Debug)]
struct StaticMute {
    /// The block's first sample, on the renderer's clock.
    now: u64,
    /// How long, in samples, a channel still moves after its last move ends.
    hold: u64,
    /// The fixed channels, routed direct or virtualized, are the first
    /// `fixed` (the routing names one per fixed channel, and no other):
    /// a new placement of one is no motion.
    fixed: usize,
}

impl StaticMute {
    /// Whether it mutes input channel `channel`, whose state is `state`
    /// (`None`: no event has reached it yet).
    #[inline]
    fn mutes(self, channel: usize, state: Option<&ChannelState>) -> bool {
        channel < self.fixed
            || !state.is_some_and(|state| state.motion.is_moving(self.now, self.hold))
    }
}

/// What [`SpatialRenderer::update_metadata`] found in a block's events.
#[derive(Default)]
struct MetadataUpdate {
    /// An event was scheduled for a later sample.
    scheduled: bool,
    /// An event was dated a second or more past its block.
    far: bool,
}

/// A speaker for a log line: its layout name, or `#index` when the index is
/// outside the layout. Formats in place, so naming a speaker allocates
/// nothing.
struct SpeakerName<'a>(Option<&'a str>, usize);

impl std::fmt::Display for SpeakerName<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(name) => f.write_str(name),
            None => write!(f, "#{}", self.1),
        }
    }
}

/// Spatial audio renderer using VBAP
/// Time for a full-scale (0 → unity) gain change to complete, in seconds.
/// Every per-channel gain step is slewed at this constant rate so metadata
/// jumps, mute toggles and channel-plan transitions never click
/// (`docs/channel-object-contract.md`, phase 2b).
pub const GAIN_SLEW_SECS: f32 = 0.02;

/// Bits of [`SpatialRenderer::reset_requested`]: drop the per-stream state,
const RESET: u8 = 1;
/// and the sound the speaker path still holds.
const FLUSH: u8 = 2;

/// Per-input-channel routing decision, in the layout-independent label
/// language of `docs/channel-object-contract.md`: a `Direct` channel is
/// one-hot routed to the speaker its label resolves to in the active topology
/// (skipped when the layout has none); a `Virtual` channel renders through
/// the VBAP/object path from its metadata events.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ChannelRoute {
    Direct(bridge_api::RChannelLabel),
    Virtual,
}

/// The two stages that render headphones, each with histories of its own.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HeadphoneStage {
    Hrtf,
    Brir,
}

/// How the headphones are rendered: through the virtual room or not, and by
/// which stage. Each way is a chain of its own, so a change between two is
/// faded like a change of output mode ([`OutputModeFade`]).
#[derive(Clone, Copy, PartialEq, Eq)]
struct HeadphonePath {
    cascaded: bool,
    stage: HeadphoneStage,
}

/// Cross-fade covering a live output-mode change, or a change of
/// [`HeadphonePath`].
///
/// Switching between the binaural and speaker paths swaps two independent DSP
/// chains mid-sample, which steps the waveform and clicks. The switch is
/// therefore deferred: the old mode keeps rendering while it ramps to zero, the
/// mode changes at the bottom, and the new one ramps back up. Both halves use
/// the same length.
struct OutputModeFade {
    /// Samples left in the current ramp, and before it: more than `total`
    /// while an incoming path is still silent.
    remaining: usize,
    /// Ramp length, so a partial frame can compute its gain.
    total: usize,
    /// Ramping the outgoing mode down; otherwise ramping the incoming one up.
    fading_out: bool,
}

pub struct SpatialRenderer {
    /// Number of output speakers (total, including non-spatialized like LFE)
    num_speakers: usize,

    /// The mode actually being rendered, which lags the live one across a
    /// cross-fade. Everything the host derives from the output — the channel
    /// count, the metering route — follows this rather than the live flag, so a
    /// pending switch never describes samples that have not been produced yet.
    active_output_mode: crate::live_params::OutputMode,

    /// In-flight output-mode cross-fade, `None` in steady state.
    mode_fade: Option<OutputModeFade>,

    /// Ramp length in samples for [`Self::mode_fade`], from the sample rate.
    mode_fade_samples: usize,

    /// Whether any frame has been emitted yet. Before the first one there is no
    /// discontinuity to hide, so a mode change is adopted outright instead of
    /// fading in from silence and clipping the opening block.
    has_rendered_frame: bool,
    /// Whether the speaker path was held silent last frame because the
    /// installed bands are headphone-only: when they make way for the
    /// speaker layout's, the speakers fade in rather than start at full level.
    speaker_path_held: bool,

    /// Spread resolution for multi-table VBAP (0.0 = single table)
    spread_resolution: f32,

    /// Bed channel IDs in PCM order (e.g. [3, 0, 1, 2, ...]).
    /// Updated when format metadata changes and read lock-free in the audio thread.
    channel_routing: arc_swap::ArcSwap<Vec<ChannelRoute>>,

    /// Flag for first render (for detailed logging)
    first_render: std::sync::atomic::AtomicBool,

    /// Frame counter for periodic logging
    frame_counter: std::sync::atomic::AtomicU64,

    /// Per-channel state (movement detection + gain ramping)
    /// Per-channel state, indexed by channel. A plain `Vec` owned by `&mut
    /// self`: `render_frame` takes `&mut self`, so the audio path needs no
    /// lock and no hashing. Grown only when the channel count rises, never
    /// per block.
    channel_states: Vec<ChannelState>,
    /// Set by [`Self::reset_runtime_state`] from other threads and consumed by
    /// `render_frame`. An atomic flag replaces the mutex that used to guard
    /// `channel_states`: the reset is the only cross-thread access, and making
    /// it a flag keeps the render path lock-free.
    ///
    /// 0, or [`RESET`], with [`FLUSH`] when the sound breaks off there: one
    /// word, so that a request is never read without the other's half.
    reset_requested: std::sync::atomic::AtomicU8,

    /// The renderer's sample clock: samples rendered so far, which is where
    /// the next block starts. Scheduled object events wait on it
    /// (`schedule.rs`).
    rendered_samples: u64,

    /// Some channel may hold a scheduled event: the per-block pass over the
    /// schedules runs only then, so a stream whose events all land on their
    /// block's first sample (DTS, PCM, the virtual bed) never pays for it.
    schedule_active: bool,

    /// "Mute static objects" as the last block took it; `None` while it is
    /// off. Read by [`Self::channel_muted_as_static`].
    static_mute: Option<StaticMute>,

    /// An event dated a second or more past its block was taken for a broken
    /// clock and applied at once: said once.
    far_event_warned: bool,

    /// Sample rate for ramp time calculations
    sample_rate: u32,

    /// Enable detailed logging of object positions (ramping and movement)
    log_object_positions: bool,

    /// Dialog normalization gain in linear (1.0 = no normalization)
    /// Set dynamically when dialogue_level is received from the stream
    loudness_gain: std::sync::atomic::AtomicU32,

    /// `true` once auto-gain has lowered the master gain at least once this
    /// session. The reduction itself lives in `LiveParams::master_gain`; this
    /// flag only gates the end-of-stream summary.
    auto_gain_triggered: std::sync::atomic::AtomicBool,

    /// Shared live parameters + speaker layout + pending VBAP swap.
    control: Arc<RendererControl>,

    /// Per-layout speaker rendering state (band engines, crossover, delay
    /// lines, per-layout scratch). Extracted so the cascaded binaural mode can
    /// later run a second stage against a virtual layout. Its band engines are
    /// built by the first frame (or [`Self::prepare_speaker_stage`]), once the
    /// host has seeded the control from its config.
    speaker_stage: SpeakerRenderStage,

    /// How many band sets (gain tables, crossover bank, unified table) the
    /// speaker stage installed, built on the render thread or by its worker.
    /// Read by [`Self::speaker_stage_builds`].
    speaker_stage_builds: u32,

    /// Scratch snapshot of live per-object params, indexed by input channel.
    object_params_buf: Vec<crate::live_params::ObjectLiveParams>,

    /// Scratch snapshot of live per-speaker params, indexed by output speaker.
    speaker_params_buf: Vec<crate::live_params::SpeakerLiveParams>,

    /// Last integrated generation for per-object live params.
    object_params_generation_seen: u64,

    /// Last integrated generation for per-speaker live params.
    speaker_params_generation_seen: u64,

    /// Optional contributor-provided ramp strategy override.
    ramp_strategy_override: Option<Arc<dyn RampStrategy>>,

    /// Independent binaural (headphone) output stage. Used only when
    /// `LiveParams::binaural.output_mode == OutputMode::Binaural`; otherwise the
    /// classic VBAP path runs and this holds no live state.
    ///
    /// Boxed: at some 22 KB it was most of the renderer, which is moved by
    /// value on its way out of construction, once per frame of a debug
    /// build: that alone filled the 1 MiB main-thread stack of Windows.
    binaural: Box<crate::binaural::BinauralRenderer>,
    /// The BRIR stage of the cascaded path, used while the HRIR source is a
    /// room response ([`crate::binaural::HrirSource::Brir`]).
    brir: crate::binaural::BrirStage,
    /// Per-output FIR correction of the speaker feeds
    /// ([`crate::output_correction`]), run on the speaker path only.
    output_correction: crate::output_correction::OutputCorrectionStage,
    /// Rebuilds the topology on a BRIR set's loudspeakers (or back) for a
    /// real-time host that does not ([`layout_follower`]).
    layout_follower: layout_follower::LayoutFollower,
    /// Whether the two stages above build on the render thread — see
    /// [`Self::set_synchronous_stage_builds`]. Kept here so a sample-rate
    /// change, which rebuilds them, carries it over.
    synchronous_stage_builds: bool,

    /// Interleaved virtual-speaker bus of the cascaded binaural mode
    /// (`binaural.mode == Cascaded`), which the binaural stage consumes as its
    /// PCM input. Reused every frame; exposed to the host for virtual metering
    /// ([`Self::virtual_bus`]). Empty until the mode is used.
    virtual_bus: Vec<f32>,

    /// Speaker width of the stage that ran the previous frame's mix pass.
    /// `RampMode::Interp` caches layout-sized gains in the shared
    /// `ChannelState`s; a width change (speaker↔cascade switch, cascade
    /// layout change, main relayout) must clear them or stale entries would
    /// index out of the new width. 0 until the first mix pass.
    last_mix_num_speakers: usize,

    /// Constant DSP latency of the render path the LAST frame actually took,
    /// in samples (see [`Self::output_latency_samples`]). Cached at render
    /// time rather than recomputed in the accessor so the reported value can
    /// never disagree with the path that produced the samples (the live
    /// output-mode flag can flip between a render and a host query).
    last_output_latency: usize,

    /// The headphone path being rendered, `None` on the speaker path. It lags
    /// the live choice across a cross-fade, as [`Self::active_output_mode`]
    /// does. A stage that is not in use is not called, so it keeps what it
    /// held then: it is silenced on the frame that takes it up again.
    headphone_path: Option<HeadphonePath>,
    /// The last frame ended at the bottom of a fade-out with the output mode
    /// unchanged: the next one may take up another [`Self::headphone_path`].
    headphone_path_released: bool,

    /// EMA of the crossover stage's duty cycle (see
    /// [`crate::metering::DutyEma`]): integrates across the FIR bank's
    /// 1024-sample burst cycle so `crossover_time_ms` means the same thing at
    /// every host frame size. Updated only when the breakdown is measured
    /// (metering on); holds its last value otherwise.
    crossover_duty_ema: crate::metering::DutyEma,

    /// Scratch per-channel world positions for the binaural path (reused).
    binaural_pos_buf: Vec<[f64; 3]>,

    /// Scratch per-channel gain ramps for the binaural path (reused).
    binaural_gain_buf: Vec<crate::binaural::ChannelGain>,

    /// Scratch per-channel feeds for the binaural path (reused): beds mapped
    /// to a `spatialize: false` speaker feed both ears equally instead of
    /// being HRTF-spatialized, the LFE low-passed and at its level, any
    /// other dry.
    binaural_direct_buf: Vec<crate::binaural::ChannelFeed>,

    /// Signal source for the object test. Owned here rather than by the speaker
    /// stage because both output paths draw from it: the speaker stage pans the
    /// block, the binaural stage feeds it to an HRIR pair, and one generator is
    /// what keeps the level contract and the restart behaviour identical
    /// between them.
    object_test_source: crate::object_test::ObjectTestSource,
    /// The block of a bass-managed measurement sweep, placed as a source
    /// ([`crate::measurement::MeasurementControl::render_with_source`]).
    /// Grown by the first such signal, then reused.
    measurement_source: Vec<f32>,
}

/// Fold one frame's measured crossover time into the duty-cycle EMA and
/// return the smoothed per-frame-equivalent cost in milliseconds (duty ×
/// this frame's audio duration). Free-standing (borrows only the EMA field)
/// so it composes with the `LiveSnapshot` borrows held across the render
/// arms. `measured` is false when the breakdown was not collected this frame
/// (no metering client): the EMA then holds its last value instead of
/// decaying on a cost that was paid but not timed.
fn smoothed_crossover_time_ms(
    duty_ema: &mut crate::metering::DutyEma,
    elapsed: std::time::Duration,
    sample_length: usize,
    sample_rate: u32,
    measured: bool,
) -> f32 {
    let frame_ms = sample_length as f32 * 1000.0 / sample_rate.max(1) as f32;
    if measured {
        duty_ema.update(elapsed.as_secs_f32() * 1000.0, frame_ms)
    } else {
        duty_ema.value_for(frame_ms)
    }
}

impl SpatialRenderer {
    /// Whether auto-gain has lowered the master gain at least once this session.
    pub fn auto_gain_triggered(&self) -> bool {
        self.auto_gain_triggered
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Set loudness metadata correction gain based on `dialogue_level` from the stream.
    ///
    /// The reference level is -31 dBFS. The gain is calculated as:
    /// gain_db = -31 - dialogue_level
    ///
    /// For example:
    /// - dialogue_level = -27 dBFS → gain = -4 dB
    /// - dialogue_level = -31 dBFS → gain = 0 dB (reference)
    /// - dialogue_level = -24 dBFS → gain = -7 dB
    pub fn set_loudness(&self, dialogue_level: i8) {
        const REFERENCE_LEVEL: i32 = -31;
        let gain_db = REFERENCE_LEVEL - (dialogue_level as i32);
        let gain_linear = db_to_linear(gain_db as f32);
        self.loudness_gain
            .store(gain_linear.to_bits(), std::sync::atomic::Ordering::Relaxed);
        self.control.live.write().dialogue_level = Some(dialogue_level);
        log::info!(
            "Dialog normalization: dialogue_level={} dBFS → gain={} dB (linear: {:.4})",
            dialogue_level,
            gain_db,
            gain_linear
        );
    }

    /// Drop the loudness correction: unity gain and no dialogue level, as
    /// before any stream sent one. For an input that carries no level (plain
    /// PCM) taking over from one that did. True when a level was set.
    pub fn clear_loudness(&self) -> bool {
        if self.control.live.read().dialogue_level.is_none() {
            return false;
        }
        self.loudness_gain
            .store(1.0_f32.to_bits(), std::sync::atomic::Ordering::Relaxed);
        self.control.live.write().dialogue_level = None;
        log::info!("Dialog normalization: no dialogue level, gain=0 dB");
        true
    }

    /// Set the bed channel IDs in PCM channel order.
    ///
    /// Must be called once when the first metadata arrives, before any call to `render_frame`.
    /// The mapping is stable for the lifetime of the stream.
    pub fn configure_channel_routing(&self, routes: &[ChannelRoute]) {
        self.channel_routing
            .store(std::sync::Arc::new(routes.to_vec()));
        log::debug!("Renderer channel routing configured: {:?}", routes);
    }

    /// Return the shared `RendererControl` Arc so that `OscSender` can hold it.
    pub fn renderer_control(&self) -> Arc<RendererControl> {
        Arc::clone(&self.control)
    }

    /// Hand a consumed [`RenderedFrame`] back: its metering lists
    /// (`object_gains`, `object_band_gains`, `object_band_sq`) return to the
    /// renderer, which refills them in place on the next metered frame, and
    /// its sample buffer is returned for the caller to donate to the next
    /// [`Self::render_frame`].
    ///
    /// Optional: a frame that is simply dropped costs the next metered frame
    /// fresh allocations, nothing else. A host that meters every frame
    /// (Studio connected) recycles them to keep the render allocation-free.
    pub fn recycle_frame(&mut self, frame: RenderedFrame) -> Vec<f32> {
        let RenderedFrame {
            samples,
            object_gains,
            object_band_gains,
            object_band_sq,
            ..
        } = frame;
        self.speaker_stage
            .meter_buffers
            .reclaim(speaker_stage::MeterBuffers {
                object_gains,
                object_band_gains,
                object_band_sq,
            });
        samples
    }

    /// Build the speaker stage's band engines (per-band gain tables, crossover
    /// bank, unified table) for the active topology and the live options now,
    /// instead of on the first [`Self::render_frame`], on the calling thread
    /// even when the stage otherwise builds on its worker. A no-op when they
    /// are already up to date.
    ///
    /// Construction does not build them: the hosts seed the backend, its
    /// params and the crossover engine from their config only after the
    /// renderer exists, so a build at construction would sample every band
    /// table on the defaults and the first frame would sample them again. A
    /// host that wants the cost off its first frame calls this once its seed
    /// is done; tests call it to inspect the stage.
    ///
    /// With headphone output it also builds the HRIR set the seed asks for
    /// (source, head radius, diffuse-field EQ) here, when it is not the one
    /// construction built on the defaults: otherwise the first frames would
    /// play the default set while the worker builds the configured one.
    pub fn prepare_speaker_stage(&mut self) -> Result<()> {
        if self.synchronous_stage_builds {
            self.settle_brir_layout()?;
        }
        self.settle_binaural_grid();
        let topology = self.control.active_topology();
        // Before the first frame the requested mode is adopted outright, with
        // no fade to keep: nothing to hold a band switch for.
        self.speaker_stage.hold_band_switch = self.has_rendered_frame
            && self.active_output_mode != self.control.live.read().binaural.output_mode;
        // Here, unlike a frame, the build may hold the caller.
        let synchronous = self.speaker_stage.builds_synchronously();
        self.speaker_stage.set_synchronous_builds(true);
        let refreshed = self
            .speaker_stage
            .refresh_for_topology(&self.control, &topology);
        self.speaker_stage.set_synchronous_builds(synchronous);
        if refreshed? {
            self.speaker_stage_builds += 1;
        }
        Ok(())
    }

    /// Build the HRIR set the live parameters ask for on the calling thread,
    /// when the output is headphones and it is not the current one: a no-op
    /// otherwise, and on a set that is already up to date.
    fn settle_binaural_grid(&mut self) {
        let g = self.control.live.read();
        if g.binaural.output_mode != crate::live_params::OutputMode::Binaural {
            return;
        }
        let synchronous = self.synchronous_stage_builds;
        let started = std::time::Instant::now();
        self.binaural.set_synchronous_builds(true);
        let generation = self.binaural.grid_generation();
        self.binaural.ensure_source(
            &g.binaural.hrir_source,
            g.binaural.head_radius_m,
            g.binaural.diffuse_field_eq,
            self.control
                .hrir_file_generation
                .load(std::sync::atomic::Ordering::Acquire),
        );
        self.binaural.set_synchronous_builds(synchronous);
        if self.binaural.grid_generation() != generation {
            log::info!(
                "binaural: configured HRIR set built before the first frame in {:.0} ms",
                started.elapsed().as_secs_f64() * 1e3
            );
        }
    }

    /// With synchronous builds (offline renders): load the BRIR set a
    /// headphone render asks for, then rebuild the topology on the layout it
    /// pans onto ([`RendererControl::prepare_topology_rebuild`]) when that
    /// changed, or on the grid a new stream's bridge hints, all on the
    /// calling thread. A few compares when nothing changed.
    fn settle_brir_layout(&mut self) -> Result<()> {
        {
            let g = self.control.live.read();
            if g.binaural.output_mode == crate::live_params::OutputMode::Binaural
                && let crate::binaural::HrirSource::Brir(path) = &g.binaural.hrir_source
            {
                let opts = cascade::brir_load_options(&g.binaural);
                let buses = self.control.active_topology().speaker_layout.num_speakers();
                self.brir.ensure_loaded(
                    path,
                    &opts,
                    self.control
                        .brir_file_generation
                        .load(std::sync::atomic::Ordering::Acquire),
                    buses,
                );
            }
        }
        // A new stream's grid, settled here too (`crate::evaluation_grid`).
        let grid_rebuild = self.control.bridge_grid_pending()
            && self.control.take_bridge_grid()
            && self.control.request_live_grid() == crate::evaluation_grid::GridDecision::Rebuild;
        if (grid_rebuild || self.control.render_layout_outdated())
            && let Some(plan) = self.control.prepare_topology_rebuild()
        {
            let current = self.control.active_topology();
            let topology = plan.build_topology_reusing(Some(&current))?;
            self.control.publish_topology(topology);
        }
        Ok(())
    }

    /// Number of band sets the speaker stage has installed since the renderer
    /// was constructed: one per start-up, one per topology or crossover change
    /// after that, once its worker has built it. Diagnostics and tests (the start-up
    /// regression this guards built them twice).
    pub fn speaker_stage_builds(&self) -> u32 {
        self.speaker_stage_builds
    }

    /// `true` while a band set for a new topology or crossover setting has
    /// been asked of the speaker stage's worker and not answered yet: frames
    /// rendered meanwhile still use the previous bands. Like
    /// [`Self::binaural_rebuild_pending`], for callers that need the change
    /// in effect; once it clears, [`Self::speaker_stage_rebuild_failed`]
    /// tells whether the set was installed.
    pub fn speaker_stage_rebuild_pending(&self) -> bool {
        self.speaker_stage.rebuild_pending()
    }

    /// `true` when the speaker stage's worker could not build the band set
    /// the current topology and crossover setting need: the previous bands
    /// keep rendering, and the reason is in the log and broadcast to the
    /// clients. Cleared when the setting moves on or a set is installed.
    pub fn speaker_stage_rebuild_failed(&self) -> bool {
        self.speaker_stage.rebuild_failed()
    }

    /// `true` while a requested binaural HRIR source change has been handed to
    /// the rebuild worker but not yet swapped into the render path.
    ///
    /// The swap is deliberately asynchronous so a source change never blocks
    /// the audio thread (issue #153), which means frames rendered right after
    /// the request still carry the *previous* HRIR set. Callers that need the
    /// requested set to actually be in effect — offline renders, and any
    /// measurement that attributes its result to a specific set — must drive
    /// frames until this returns `false`.
    pub fn binaural_rebuild_pending(&self) -> bool {
        self.binaural.rebuild_pending()
    }

    /// Index, in the resident BRIR set, of the head orientation whose
    /// responses are being convolved; `None` without a set. For the tests
    /// that wait for a bank to land.
    #[doc(hidden)]
    pub fn brir_bank_orientation(&self) -> Option<usize> {
        self.brir.bank_orientation()
    }

    /// Build the binaural stages' data (the HRIR grid, the BRIR set and its
    /// orientation banks) on the render thread, so a change takes effect on
    /// the frame that asks for it rather than whenever a worker finishes.
    ///
    /// Offline renders turn this on: with the asynchronous swap the grid
    /// lands at a timing-dependent block, and two renders of the same file
    /// differ. Live hosts leave it off (the default) — the builds allocate
    /// and read files, which the audio thread must never wait for. It costs
    /// nothing per frame either way. Set it before the first frame.
    pub fn set_synchronous_stage_builds(&mut self, on: bool) {
        self.synchronous_stage_builds = on;
        self.speaker_stage.set_synchronous_builds(on);
        self.binaural.set_synchronous_builds(on);
        self.brir.set_synchronous_builds(on);
        self.output_correction.set_synchronous_builds(on);
    }

    pub fn set_ramp_strategy(&mut self, strategy: Arc<dyn RampStrategy>) {
        self.ramp_strategy_override = Some(strategy);
        self.begin_segment();
    }

    pub fn clear_ramp_strategy(&mut self) {
        self.ramp_strategy_override = None;
        self.begin_segment();
    }

    fn ramp_context(&self, live: &LiveSnapshot<'_>) -> RampContext {
        RampContext::new(RampRenderParams {
            room_ratio: live.room_ratio,
            room_ratio_rear: live.room_ratio_rear,
            room_ratio_lower: live.room_ratio_lower,
            room_ratio_center_blend: live.room_ratio_center_blend,
            use_distance_diffuse: live.use_distance_diffuse,
            distance_diffuse_threshold: live.distance_diffuse_threshold,
            distance_diffuse_curve: live.distance_diffuse_curve,
            diffuse_mirror_axes: live.diffuse_mirror_axes,
            distance_model: live.distance_model,
        })
    }

    /// Clear cached per-channel spatial/ramp state after a decoder reset or
    /// stream restart so stale object positions cannot leak into subsequent
    /// rendering.
    /// Borrow a channel's state, growing the backing `Vec` if the stream just
    /// widened. Growth happens only when the channel count rises — never per
    /// block — so the render path stays allocation-free in steady state.
    fn state_mut(states: &mut Vec<ChannelState>, channel_idx: usize) -> &mut ChannelState {
        if channel_idx >= states.len() {
            states.resize_with(channel_idx + 1, ChannelState::default);
        }
        &mut states[channel_idx]
    }

    /// Whether "mute static objects" muted input channel `channel_idx` in
    /// the last rendered block: it is on, and the channel was not moving on
    /// the block's first sample — a fixed channel never does. The decision
    /// the block's audio took, which is what a client greys out.
    pub fn channel_muted_as_static(&self, channel_idx: usize) -> bool {
        self.static_mute
            .is_some_and(|mute| mute.mutes(channel_idx, self.channel_states.get(channel_idx)))
    }

    /// Whether "mute static objects" was on in the last block: it then mutes
    /// every fixed channel.
    pub fn static_mute_active(&self) -> bool {
        self.static_mute.is_some()
    }

    /// Where input channel `channel_idx` sits, for the source box: a directly
    /// routed channel at the speaker its label maps to, any other at the
    /// position its metadata last set — what a client shows, and known before
    /// the block's ramp has moved the object there.
    fn source_position(
        channel_idx: usize,
        state: &ChannelState,
        channel_routing: &[ChannelRoute],
        label_to_speaker: &std::collections::HashMap<bridge_api::RChannelLabel, usize>,
        layout: &crate::speaker_layout::SpeakerLayout,
    ) -> [f32; 3] {
        if let Some(ChannelRoute::Direct(label)) = channel_routing.get(channel_idx)
            && let Some(s) = label_to_speaker
                .get(label)
                .and_then(|&idx| layout.speakers.get(idx))
        {
            return [s.x, s.y, s.z];
        }
        let [x, y, z] = state.ramp.target_position;
        [x as f32, y as f32, z as f32]
    }

    /// The sound breaks off here (a seek, a stream lost or replaced): from
    /// the next frame on, nothing of the previous stream is left in the
    /// channels' ramps, the rooms, the speakers' crossover and delays or the
    /// correction filters.
    pub fn reset_runtime_state(&self) {
        self.request_reset(RESET | FLUSH);
    }

    /// The stream goes on in another format from here: as
    /// [`Self::reset_runtime_state`], but the speakers still play what their
    /// crossover, delays and correction filters hold. A linear-phase filter
    /// delays the sound by half its length, and dropping that would leave a
    /// gap as long.
    pub fn begin_segment(&self) {
        self.request_reset(RESET);
    }

    /// Added to what was requested since the last frame: a segment starting
    /// right after a seek does not take its flush back.
    fn request_reset(&self, what: u8) {
        self.reset_requested
            .fetch_or(what, std::sync::atomic::Ordering::Release);
        self.first_render
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Update channel states from format-agnostic spatial events.
    ///
    /// Called internally from `render_frame` when pending events are present.
    /// The `channel_idx` and `is_bed` fields of each event must already be
    /// resolved by the caller (see `SpatialChannelEvent`).
    /// Takes `&mut Vec<ChannelState>` rather than `&mut self` so the caller can
    /// split the borrow: `render_frame` holds an immutable snapshot of other
    /// fields while this mutates channel state.
    ///
    /// `block_start` is the first sample of the block the events come with,
    /// on the renderer's clock. An object event on that sample is applied
    /// now; one dated later in the block, or past it, is scheduled on its
    /// channel for its sample (`schedule.rs`) — as is one on that sample when
    /// the channel already holds an earlier one, so each channel's events
    /// still take effect in order. A bed event is applied now: it only
    /// carries a gain, and a bridge dates it on its frame's first sample.
    #[allow(clippy::too_many_arguments)]
    fn update_metadata(
        states: &mut Vec<ChannelState>,
        log_object_positions: bool,
        sample_rate: u32,
        events: &[SpatialChannelEvent],
        fixed_channels: usize,
        block_start: u64,
        strategy: &dyn RampStrategy,
        ctx: &RampContext,
    ) -> Result<MetadataUpdate> {
        // Past a second, an offset is a broken clock, not a schedule: the
        // event is applied at once, as every event used to be.
        let max_lead = u64::from(sample_rate.max(1));
        let mut update = MetadataUpdate::default();
        for event in events {
            if event.channel_idx >= components::MAX_EVENT_CHANNELS {
                continue;
            }
            let state = Self::state_mut(states, event.channel_idx);

            // A gain no linear factor stands for (NaN, +inf, past ~770 dB) is
            // a broken event, not an instruction: the channel keeps the gain it
            // had. -inf is the mute it means (see `gain_db_to_linear`).
            let gain_db = event
                .gain_db
                .filter(|&g| components::gain_db_to_linear(g).is_finite());

            // Beds are routed directly to speakers — no position state needed.
            if event.is_bed {
                state.initialized = true;
                if let Some(gain) = gain_db {
                    state.gain_db = gain;
                }
                if let Some(ramp_length) = event.ramp_length {
                    state.ramp.ramp_length = ramp_length as u64;
                }
                continue;
            }

            let mut offset = event.sample_pos.unwrap_or(0);
            if offset >= max_lead {
                update.far = true;
                offset = 0;
            }
            // Motion is judged on the positions the stream states, in stream
            // order, and counts once the move is due: from the block holding
            // its sample (the mute lifts under the first of it), to the end of
            // its ramp. A fixed channel never moves, whatever places it; an
            // object handed a channel takes it over with no history.
            if state.motion.claim(event.object_id) {
                state.schedule.forget_moves();
            }
            // A claim and nothing else (a declaration handing the channel
            // over): the new occupant has no motion, so "mute static
            // objects" mutes it until it moves; the rest of the channel's
            // state is left as it is, as a declaration change always did.
            // One naming no object releases the channel (a declaration
            // dropped it).
            if event.position.is_none()
                && event.gain_db.is_none()
                && event.size.is_none()
                && event.ramp_length.is_none()
            {
                if event.object_id.is_none() {
                    state.motion.release();
                    state.schedule.forget_moves();
                }
                continue;
            }
            let moves = event.channel_idx >= fixed_channels
                && event.position.is_some_and(|p| state.motion.restate(p));
            if log_object_positions
                && let Some(target_position) = event.position
                && state.ramp.target_position != target_position
            {
                log::info!(
                    "  Obj ch{:2}: sample_pos +{} remaining {} - Ramp over {} samples (~{}ms)",
                    event.channel_idx,
                    offset,
                    state.ramp.remaining_ramp_units.unwrap_or(0),
                    event.ramp_length.map_or(state.ramp.ramp_length, u64::from),
                    event.ramp_length.map_or(state.ramp.ramp_length, u64::from) as f32
                        / sample_rate as f32
                        * 1000.0
                );
            }

            let (gain_db, ramp_length, size, position, moves) =
                if offset == 0 && state.schedule.is_empty() {
                    (
                        gain_db,
                        event.ramp_length,
                        event.size,
                        event.position,
                        moves,
                    )
                } else {
                    update.scheduled = true;
                    let pushed_out = state.schedule.push(schedule::ScheduledEvent {
                        at: block_start.saturating_add(offset),
                        gain_db,
                        ramp_length: event.ramp_length,
                        size: event.size,
                        position: event.position,
                        moves,
                    });
                    // A full schedule hands its earliest event back: it
                    // waits no longer.
                    match pushed_out {
                        Some(early) => (
                            early.gain_db,
                            early.ramp_length,
                            early.size,
                            early.position,
                            early.moves,
                        ),
                        None => continue,
                    }
                };
            if moves {
                let ramp = ramp_length.map_or(state.ramp.ramp_length, u64::from);
                state.motion.moved(block_start.saturating_add(ramp));
            }
            state.initialized = true;
            if let Some(gain) = gain_db {
                state.gain_db = gain;
            }
            schedule::apply_move(
                &mut state.ramp,
                ramp_length,
                size,
                position,
                block_start,
                strategy,
                ctx,
            );
        }

        Ok(update)
    }

    /// At the start of a block (after [`Self::update_metadata`]), what the
    /// scheduled events due in it set for the whole block: the channel comes
    /// alive and takes their gains, in time order, so the gain slew computed
    /// for the block already ramps to them. Their moves are left to the ramp
    /// drivers, which start each one on its sample. A move due before the
    /// block, on a channel no driver advanced (one the block's PCM does not
    /// carry), starts now. Returns whether any channel still holds an event.
    fn start_scheduled_block(
        states: &mut [ChannelState],
        block_start: u64,
        block_end: u64,
        strategy: &dyn RampStrategy,
        ctx: &RampContext,
    ) -> bool {
        let mut held = false;
        for state in states.iter_mut() {
            if state.schedule.is_empty() {
                continue;
            }
            if state.schedule.next_at() < block_start {
                schedule::start_due_moves(
                    &mut state.ramp,
                    &mut state.schedule,
                    block_start - 1,
                    strategy,
                    ctx,
                );
            }
            for event in state.schedule.due_before_mut(block_end) {
                state.initialized = true;
                if let Some(gain) = event.gain_db.take() {
                    state.gain_db = gain;
                }
                // Its move counts from this block, as its gain does.
                if std::mem::take(&mut event.moves) {
                    let ramp = event.ramp_length.map_or(state.ramp.ramp_length, u64::from);
                    state.motion.moved(event.at.saturating_add(ramp));
                }
            }
            held |= !state.schedule.is_empty();
        }
        held
    }

    /// Render audio objects to speaker channels for a single frame
    ///
    /// This function takes the raw PCM data from the decoder (bed + objects),
    /// separates the object channels based on bed_indices, applies VBAP panning
    /// to object channels, and routes bed channels directly to speakers.
    ///
    /// # Arguments
    ///
    /// * `pcm_data` - Decoded PCM samples `[sample_idx][channel_idx]`
    /// * `metadata` - Spatial object metadata (positions, gains, etc.)
    /// * `total_channels` - Total number of channels in pcm_data (bed + objects)
    /// * `bed_indices` - Indices of channels that are bed channels (e.g., `[3]` for LFE only)
    ///
    /// # Returns
    ///
    /// Interleaved speaker samples: `[sample_idx][speaker_idx]`
    ///
    /// # Notes
    ///
    /// - Channels in `bed_indices` are copied directly to corresponding speakers
    /// - All other channels are treated as objects and spatialized with VBAP
    /// - Output has self.num_speakers channels
    /// - MAX_CHANNELS is 16 (decoder maximum)
    /// Render a frame of spatial audio into a pre-allocated output buffer.
    ///
    /// The caller provides `samples_buf` — a `Vec<f32>` that will be cleared,
    /// resized to `sample_length × num_speakers`, and filled with interleaved
    /// speaker audio.  Passing back the `RenderedFrame::samples` from the
    /// *previous* call eliminates the per-frame heap allocation after warm-up:
    ///
    /// ```ignore
    /// let mut buf = Vec::new();
    /// loop {
    ///     let frame = renderer.render_frame(pcm, channels, events, buf)?;
    ///     // … consume frame.samples …
    ///     buf = frame.samples; // donate back for next iteration
    /// }
    /// ```
    pub fn render_frame(
        &mut self,
        input_pcm: &[f32],
        input_channel_count: usize,
        pending_events: &[SpatialChannelEvent],
        samples_buf: Vec<f32>,
        measure_breakdown: bool,
    ) -> Result<RenderedFrame> {
        // The render thread belongs to the host (mpv's decode thread, the CLI
        // engine, …), so the FP environment is claimed here, at the DSP entry
        // point, rather than at thread creation.
        ensure_denormals_flushed();

        // Consume a reset requested from another thread (decoder reset, stream
        // restart). Clearing here rather than under a lock in
        // `reset_runtime_state` is what keeps the render path lock-free; the
        // capacity is retained so the regrowth costs no allocation.
        let reset = self
            .reset_requested
            .swap(0, std::sync::atomic::Ordering::Acquire);
        if reset != 0 {
            self.channel_states.clear();
            self.schedule_active = false;
            self.speaker_stage.drop_gain_carries();
            // The rooms too: the reflections, reverb and BRIR tails of the
            // previous stream would otherwise ring on into the next one.
            self.binaural.clear_history();
            self.brir.clear_history();
            // And what the speaker path holds, unless the sound goes on.
            if reset & FLUSH != 0 {
                self.speaker_stage.clear_history();
                self.output_correction.clear_history();
            }
        }

        // Offline, a BRIR set's loudspeakers replace the layout on the frame
        // that selects them (a live host rebuilds the topology off the audio
        // thread instead, when `render_layout_outdated` tells it to).
        if self.synchronous_stage_builds {
            self.settle_brir_layout()?;
        }

        // ── 0. Independent binaural (headphone) path ─────────────────────────
        // When headphone output is selected, bypass the entire VBAP / crossover /
        // speaker chain and emit a 2-channel frame. The branch is taken below,
        // after `update_metadata` has applied the pending events (new ramp
        // targets); the branch itself advances each object's position ramp for
        // the block. Flag it here.
        let (requested_output_mode, cascade_active, brir_source) = {
            let g = self.control.live.read();
            // A room response is rendered through the virtual-speaker path
            // whatever the binaural mode says (`cascade_active`).
            (
                g.binaural.output_mode,
                g.binaural.cascade_active(),
                matches!(g.binaural.hrir_source, crate::binaural::HrirSource::Brir(_)),
            )
        };
        // A real-time host without a relayout of its own: the follower asks
        // its worker when the layout to pan onto changed (offline renders
        // settled it above).
        if !self.synchronous_stage_builds {
            self.layout_follower.poll(
                &self.control,
                requested_output_mode == crate::live_params::OutputMode::Binaural,
                brir_source,
            );
        }
        // A mode change does not take effect here: it arms a cross-fade and the
        // OLD mode keeps rendering until the ramp reaches zero (see
        // `apply_output_mode_fade`). Rendering the branch that is on its way out
        // is the whole point — swapping chains mid-sample is what clicks.
        if requested_output_mode != self.active_output_mode {
            if !self.has_rendered_frame {
                // Nothing emitted yet: there is no discontinuity to hide, and
                // fading in here would just clip the opening block.
                self.active_output_mode = requested_output_mode;
            } else if self.mode_fade.is_none() {
                self.mode_fade = Some(OutputModeFade {
                    remaining: self.mode_fade_samples,
                    total: self.mode_fade_samples,
                    fading_out: true,
                });
            }
        }
        self.has_rendered_frame = true;
        let binaural_active = matches!(
            self.active_output_mode,
            crate::live_params::OutputMode::Binaural
        );

        // ── 1. Load the current immutable render topology and keep band engines in sync ──
        self.speaker_stage.hold_band_switch = requested_output_mode != self.active_output_mode;
        let topology_guard = self.control.active_topology();
        let topology = &*topology_guard;
        self.speaker_stage.note_input(
            &self.channel_routing.load(),
            input_channel_count,
            input_pcm
                .len()
                .checked_div(input_channel_count)
                .unwrap_or(0),
        );
        // BRIR source: track the file and options (one compare per frame;
        // the load itself runs on the stage's worker) and find out whether a
        // set is resident. Until it is — or if it failed — the cascade runs
        // on the HRTF stage, so the listener hears the room-less fallback
        // rather than silence, and the status says why.
        let brir_ready = if binaural_active && brir_source {
            let g = self.control.live.read();
            if let crate::binaural::HrirSource::Brir(path) = &g.binaural.hrir_source {
                let opts = cascade::brir_load_options(&g.binaural);
                self.brir.ensure_loaded(
                    path,
                    &opts,
                    self.control
                        .brir_file_generation
                        .load(std::sync::atomic::Ordering::Acquire),
                    topology.speaker_layout.num_speakers(),
                );
            }
            self.brir.is_ready()
        } else {
            false
        };

        // Neither does a change of headphone path: the old one renders on to
        // the bottom of its own fade-out, on the bands it has, and the new
        // one is taken up on the frame after. It starts from silence (the
        // ends of what it played when it was last in use are not this
        // programme's), so the ramp up waits for its latency.
        let released = std::mem::take(&mut self.headphone_path_released);
        let wanted_path = binaural_active.then_some(HeadphonePath {
            cascaded: cascade_active,
            stage: if brir_ready && cascade_active {
                HeadphoneStage::Brir
            } else {
                HeadphoneStage::Hrtf
            },
        });
        self.speaker_stage.hold_bands = false;
        // The latency of the stage taken up, for the ramp up set once the
        // bands it plays through are known; and whether those start afresh.
        let mut taken_up = None;
        let mut bus_restarts = false;
        if wanted_path != self.headphone_path {
            // A room given up has nothing left to fade out.
            let can_hold = self.mode_fade_samples > 0
                && self
                    .headphone_path
                    .is_some_and(|path| path.stage == HeadphoneStage::Hrtf || self.brir.is_ready());
            if wanted_path.is_some() && can_hold && !released {
                self.speaker_stage.hold_bands = true;
                if self.mode_fade.is_none() {
                    self.mode_fade = Some(OutputModeFade {
                        remaining: self.mode_fade_samples,
                        total: self.mode_fade_samples,
                        fading_out: true,
                    });
                }
            } else {
                if let Some(path) = wanted_path {
                    let silent = match path.stage {
                        HeadphoneStage::Hrtf => {
                            self.binaural.clear_history();
                            self.binaural.latency_samples()
                        }
                        HeadphoneStage::Brir => {
                            self.brir.clear_history();
                            self.brir.latency_samples()
                        }
                    };
                    if let Some(left) = self.headphone_path {
                        // The direct path does without the speaker stage.
                        if path.cascaded && !left.cascaded {
                            self.speaker_stage.clear_history();
                            bus_restarts = true;
                        }
                        // The speakers' own fade-out goes on.
                        if self.mode_fade.as_ref().is_none_or(|f| !f.fading_out) {
                            taken_up = Some(silent);
                        }
                    }
                } else if self.headphone_path.is_some_and(|left| !left.cascaded) {
                    // Back on the speakers, whose stage did not run either.
                    self.speaker_stage.clear_history();
                    bus_restarts = true;
                    taken_up = Some(0);
                }
                self.headphone_path = wanted_path;
            }
        }
        let cascade_active = self.headphone_path.is_some_and(|path| path.cascaded);
        let brir_in_use = self
            .headphone_path
            .is_some_and(|path| path.stage == HeadphoneStage::Brir);

        let bank_serial = self.speaker_stage.bank_serial();
        if self
            .speaker_stage
            .refresh_for_topology(&self.control, &topology_guard)?
        {
            self.speaker_stage_builds += 1;
        }
        // The bands of the path fading out go with the layout they index.
        let held_topology = self
            .speaker_stage
            .hold_bands
            .then(|| self.speaker_stage.installed_topology().cloned())
            .flatten();
        let topology = held_topology.as_deref().unwrap_or(topology);

        // The path taken up fades in where its sound starts: past its stage's
        // latency, and past the crossover's if that starts afresh. Its bands
        // may still land during the wait, which then starts again on theirs.
        // On the speaker path only the return from the direct headphones waits.
        bus_restarts |= self.speaker_stage.bank_serial() != bank_serial;
        let on_speaker_stage = cascade_active || !binaural_active;
        if taken_up.is_none()
            && on_speaker_stage
            && bus_restarts
            && self
                .mode_fade
                .as_ref()
                .is_some_and(|fade| !fade.fading_out && fade.remaining > fade.total)
        {
            taken_up = Some(if brir_in_use {
                self.brir.latency_samples()
            } else if cascade_active {
                self.binaural.latency_samples()
            } else {
                0
            });
        }
        if let Some(stage_latency) = taken_up {
            let bus_latency = if on_speaker_stage && bus_restarts {
                self.speaker_stage
                    .crossover_filter_bank
                    .as_ref()
                    .map_or(0, |bank| bank.latency_samples())
            } else {
                0
            };
            self.mode_fade = Some(OutputModeFade {
                remaining: stage_latency + bus_latency + self.mode_fade_samples,
                total: self.mode_fade_samples,
                fading_out: false,
            });
        }
        // The distance settings every request carries: those the installed
        // bands were built with, from the topology they were built for —
        // the published one, or the one before it while the worker builds
        // the bands of a change, or for good if it could not. The published
        // one's before the first build, which has none.
        let distance = self
            .speaker_stage
            .installed_topology()
            .map_or(topology, |installed| &**installed)
            .distance;

        // Bands built for a BRIR set's virtual loudspeakers, or for the
        // virtual room without the speakers' bass limits, are only ever
        // meant for the headphones. While a switch back to the speakers waits
        // for the bands of the speaker layout, their channels would land on
        // the wrong physical speakers (a full-range bus on a subwoofer
        // output), or bass below a speaker's `freq_low` would reach it, so
        // the speaker path stays silent until then.
        let headphone_bands_installed = self.speaker_stage.virtual_room_bands_installed()
            || self
                .speaker_stage
                .installed_topology()
                .is_some_and(|t| t.brir_layout);
        // The output-mode fade-in has usually run its 5 ms on that silence
        // already, so the speaker bands landing get one of their own — unless
        // the user flipped back and the speakers are fading out again, or the
        // ramp still waits for the crossover's latency.
        if self.speaker_path_held
            && !headphone_bands_installed
            && self
                .mode_fade
                .as_ref()
                .is_none_or(|fade| !fade.fading_out && fade.remaining <= fade.total)
        {
            self.mode_fade = Some(OutputModeFade {
                remaining: self.mode_fade_samples,
                total: self.mode_fade_samples,
                fading_out: false,
            });
        }
        self.speaker_path_held = headphone_bands_installed && !binaural_active;

        // Output correction follows the live filters on the speaker path; the
        // headphone paths leave it (its filters belong to the room's speakers).
        if binaural_active {
            self.output_correction.deactivate();
        } else {
            let g = self.control.live.read();
            // A measurement session may hold the filters off: the same
            // identity bank as the option off, so the latency stays.
            let enabled = g.options.output_correction
                && !self
                    .control
                    .measurement
                    .filters_bypassed(std::time::Instant::now);
            self.output_correction.ensure(
                &g.output_filters,
                enabled,
                self.speaker_stage.num_speakers,
            );
        }

        // Latency of the path this frame takes: the speaker path and the
        // cascaded binaural path both mix through the main speaker stage
        // (crossover included); the plain binaural path bypasses the
        // crossover entirely; either headphone stage adds the wait for the
        // LFE's low-pass, the BRIR stage its block on top, and the output
        // correction its own on the speaker path. Cached for
        // [`Self::output_latency_samples`].
        let hrtf_stage_latency = self.binaural.latency_samples();
        self.last_output_latency = if binaural_active && !cascade_active {
            hrtf_stage_latency
        } else {
            self.speaker_stage
                .crossover_filter_bank
                .as_ref()
                .map_or(0, |b| b.latency_samples())
                + if brir_in_use {
                    self.brir.latency_samples()
                } else if binaural_active {
                    hrtf_stage_latency
                } else {
                    0
                }
                + self.output_correction.latency_samples()
        };

        // ── 1. Snapshot the live params this frame needs (a lock-free read) ──
        let live_position_interpolation;
        let live = {
            // The generations first, then the params: a writer bumps them
            // once its write is published, so a generation seen here comes
            // with its data. The other order could record a new generation
            // over params loaded just before the write, and the caches
            // would keep them until the next change.
            let object_params_generation = self
                .control
                .object_params_generation
                .load(std::sync::atomic::Ordering::Acquire);
            let speaker_params_generation = self
                .control
                .speaker_params_generation
                .load(std::sync::atomic::Ordering::Acquire);
            let g = self.control.live.read();
            live_position_interpolation = g.evaluation.position_interpolation;

            if self.object_params_generation_seen != object_params_generation {
                if self.object_params_buf.len() < input_channel_count {
                    self.object_params_buf.resize(
                        input_channel_count,
                        crate::live_params::ObjectLiveParams::default(),
                    );
                }
                for params in self.object_params_buf.iter_mut().take(input_channel_count) {
                    *params = crate::live_params::ObjectLiveParams::default();
                }
                for (&idx, params) in &g.objects {
                    if idx >= self.object_params_buf.len() {
                        self.object_params_buf
                            .resize(idx + 1, crate::live_params::ObjectLiveParams::default());
                    }
                    self.object_params_buf[idx] = params.clone();
                }
                self.object_params_generation_seen = object_params_generation;
            } else if self.object_params_buf.len() < input_channel_count {
                self.object_params_buf.resize(
                    input_channel_count,
                    crate::live_params::ObjectLiveParams::default(),
                );
            }

            if self.speaker_params_generation_seen != speaker_params_generation {
                if self.speaker_params_buf.len() < self.num_speakers {
                    self.speaker_params_buf.resize(
                        self.num_speakers,
                        crate::live_params::SpeakerLiveParams::default(),
                    );
                }
                for params in self.speaker_params_buf.iter_mut().take(self.num_speakers) {
                    *params = crate::live_params::SpeakerLiveParams::default();
                }
                for (&idx, params) in &g.speakers {
                    if idx < self.speaker_params_buf.len() {
                        self.speaker_params_buf[idx] = params.clone();
                    }
                }
                self.speaker_params_generation_seen = speaker_params_generation;
            }
            LiveSnapshot {
                master_gain: g.master_gain,
                object_params: &self.object_params_buf[..input_channel_count],
                source_bounds: g.source_bounds.is_active().then_some(g.source_bounds),
                static_mute: g.static_objects.enabled.then(|| StaticMute {
                    now: self.rendered_samples,
                    hold: (self.sample_rate as f32 * g.static_objects.hold_secs) as u64,
                    fixed: self.channel_routing.load().len(),
                }),
                ramp_mode: g.options.ramp_mode,
                sample_ramp_stride: g.options.sample_ramp_stride,
                use_loudness: g.options.use_loudness,
                auto_gain: g.options.auto_gain,
                auto_gain_ceiling_db: g.options.auto_gain_ceiling_db,
                speaker_params: &self.speaker_params_buf[..self.num_speakers],
                speaker_test: g.speaker_test,
                object_test: g.object_test,
                object_test_rotation: g.object_test_rotation,
                room_ratio: topology.room.ratio,
                room_ratio_rear: topology.room.rear,
                room_ratio_lower: topology.room.lower,
                room_ratio_center_blend: topology.room.center_blend,
                use_distance_diffuse: distance.diffuse,
                distance_diffuse_threshold: distance.diffuse_threshold,
                distance_diffuse_curve: distance.diffuse_curve,
                diffuse_mirror_axes: distance.diffuse_mirror_axes,
                distance_model: distance.model,
            }
        };
        self.speaker_stage
            .sync_position_interpolation(live_position_interpolation);
        self.static_mute = live.static_mute;

        // The clip is kept out of `LiveSnapshot` — that struct is copied around
        // the render path and an `Arc` in it would be cloned on every hop. Taken
        // only while a test is running, so an idle renderer pays nothing.
        let object_test_clip = if live.object_test.is_some() {
            self.control.live.read().object_test_clip.clone()
        } else {
            None
        };

        let ramp_context = self.ramp_context(&live);
        let ramp_strategy_override = self.ramp_strategy_override.clone();
        // The ramp always interpolates the object POSITION across the block; the
        // `position_interpolation` flag now only selects how the table is read at
        // that position — nearest cell (1 lookup) vs trilinear (8 lookups) — via
        // the evaluator's `interpolate` flag, which tracks the live boolean
        // (toggling it triggers a layout recompute). The old GainTable strategy
        // (frozen position + a per-sample gain lerp the render path never read)
        // is gone.
        static POSITION_STRATEGY: PositionRampStrategy = PositionRampStrategy;
        let ramp_strategy: &dyn RampStrategy = if let Some(ref strategy) = ramp_strategy_override {
            strategy.as_ref()
        } else {
            &POSITION_STRATEGY
        };

        // Derive sample count from slice length and channel count.
        let sample_length = if input_channel_count > 0 {
            input_pcm.len() / input_channel_count
        } else {
            0
        };

        // This block on the renderer's clock, which the scheduled events wait
        // on. Advanced here, before any branch, so every path counts it once.
        let block_start = self.rendered_samples;
        let block_end = block_start.saturating_add(sample_length as u64);
        self.rendered_samples = block_end;

        if !pending_events.is_empty() {
            let update = Self::update_metadata(
                &mut self.channel_states,
                self.log_object_positions,
                self.sample_rate,
                pending_events,
                live.static_mute.map_or(0, |mute| mute.fixed),
                block_start,
                ramp_strategy,
                &ramp_context,
            )?;
            self.schedule_active |= update.scheduled;
            if update.far && !std::mem::replace(&mut self.far_event_warned, true) {
                log::warn!(
                    "An object event is dated a second or more past its block: \
                     applied at once (the stream's clock looks broken)"
                );
            }
        }
        if self.schedule_active {
            self.schedule_active = Self::start_scheduled_block(
                &mut self.channel_states,
                block_start,
                block_end,
                ramp_strategy,
                &ramp_context,
            );
        }

        // Snapshot the routing once for this frame via ArcSwap: no mutex and no
        // Vec clone.
        let channel_routing = self.channel_routing.load_full();
        let active_layout = &topology.speaker_layout;
        let active_label_to_speaker = &topology.label_to_speaker;

        // ── Binaural branch ──────────────────────────────────────────────────
        // Build per-channel world positions (beds → speaker direction, objects →
        // ramp position) and gains, then render to interleaved stereo. Bypasses
        // the entire speaker/VBAP path below.
        if binaural_active {
            let (binaural_params, ears, reads_on_sphere) = {
                let g = self.control.live.read();
                // Compare against the live source in place; any rebuild is
                // pushed to the worker inside `ensure_source`. A path fading
                // out keeps the set it plays.
                if !self.speaker_stage.hold_bands {
                    self.binaural.ensure_source(
                        &g.binaural.hrir_source,
                        g.binaural.head_radius_m,
                        g.binaural.diffuse_field_eq,
                        self.control
                            .hrir_file_generation
                            .load(std::sync::atomic::Ordering::Acquire),
                    );
                }
                // As `reads_on_sphere()`, on the path being rendered.
                let reads_on_sphere = g.binaural.sphere_coordinates && !cascade_active;
                // The LFE's level over the mains, for both stages (the BRIR
                // one renders in cascaded mode).
                self.binaural
                    .set_lfe_gain_db(g.options.binaural_lfe_gain_db);
                self.brir.set_lfe_gain_db(g.options.binaural_lfe_gain_db);
                (
                    crate::binaural::BinauralFrameParams {
                        head_pose: g.binaural.head_pose,
                        unit_scale_m: g.binaural.unit_scale_m,
                        head_radius_m: g.binaural.head_radius_m,
                        reflections: g.binaural.reflections.clone(),
                        reverb: g.binaural.reverb.clone(),
                        air_absorption: g.binaural.air_absorption,
                        hrir_update_lattice: g.binaural.hrir_update_lattice,
                        cue_distance: if reads_on_sphere {
                            crate::binaural::CueDistance::Sphere
                        } else {
                            crate::binaural::CueDistance::Cube
                        },
                    },
                    g.binaural.ears,
                    reads_on_sphere,
                )
            };
            // Where the direct path hears a position: in the room cube as it
            // is, or on the listener's sphere (#773). The reading returns the
            // point in the heard direction whose radius is the position's
            // distance to the room's surface (the surface is the unit sphere,
            // #892), and the stage's cues measure that radius
            // (`CueDistance::Sphere`). A pose stated as an angle was
            // stored as the reading's inverse (`OutputWarp::Sphere`) and comes
            // out on its angle.
            let heard_position = |position: [f64; 3]| -> [f64; 3] {
                if reads_on_sphere {
                    omniphony_geometry::f64::sphere_reading(position)
                } else {
                    position
                }
            };
            // A bed routed straight to an output speaker is heard at that
            // speaker's own coordinates, not read on the sphere. Its distance
            // stays the cube's (`|p|∞`, 1 on the room's surface), so with the
            // sphere metric in force it is handed down at that radius, in its
            // own direction.
            let speaker_position = |position: [f64; 3]| -> [f64; 3] {
                if !reads_on_sphere {
                    return position;
                }
                let cube = position[0]
                    .abs()
                    .max(position[1].abs())
                    .max(position[2].abs());
                let radius = (position[0] * position[0]
                    + position[1] * position[1]
                    + position[2] * position[2])
                    .sqrt();
                if radius > 1e-12 {
                    position.map(|v| v * cube / radius)
                } else {
                    position
                }
            };
            let mut output = samples_buf;
            output.clear();
            output.resize(sample_length * 2, 0.0);
            // Pulled once per frame, before the two arms: the generator advances
            // with the clock, so drawing it twice (or not at all) would break the
            // signal's continuity. Which arm consumes it differs — cascaded mode
            // pans it onto the virtual speakers, direct mode gives it its own
            // HRIR pair — but both are the same block.
            // The orbit is drawn in the frame this path reads positions in:
            // the virtual room's speakers pan inside the room, the direct path
            // hears a circle as a circle, past the walls and on the sphere
            // too (#892).
            let orbit_frame = if cascade_active {
                crate::live_params::OrbitFrame::Room
            } else if reads_on_sphere {
                crate::live_params::OrbitFrame::Sphere
            } else {
                crate::live_params::OrbitFrame::Cube
            };
            let object_test_block = self.object_test_source.next_block_in(
                live.object_test,
                live.object_test_rotation,
                orbit_frame,
                object_test_clip.as_deref(),
                self.sample_rate,
                sample_length,
            );
            let object_test_position = object_test_block.as_ref().map(|b| b.position);
            let object_test_level = object_test_block
                .as_ref()
                .map(|b| (b.peak_dbfs, b.rms_dbfs));
            let mut cascade_diag = None;
            if cascade_active {
                // Cascaded mode: the MAIN speaker stage renders the app layout
                // as a virtual room, then the fixed virtual speakers are
                // binauralised.
                cascade::reseed_interp_on_width_change(
                    &mut self.channel_states,
                    &mut self.last_mix_num_speakers,
                    self.speaker_stage.num_speakers,
                );
                let is_first = self
                    .first_render
                    .swap(false, std::sync::atomic::Ordering::Relaxed);
                let diag = cascade::render_cascade_frame(
                    &mut self.virtual_bus,
                    &mut self.speaker_stage,
                    &mut self.channel_states,
                    &mut self.binaural,
                    brir_in_use.then_some(&mut self.brir),
                    speaker_stage::SpeakerStageFrame {
                        input_pcm,
                        input_channel_count,
                        sample_length,
                        channel_routing: &channel_routing,
                        label_to_speaker: active_label_to_speaker,
                        layout: active_layout,
                        object_params: live.object_params,
                        source_bounds: live.source_bounds,
                        static_mute: live.static_mute,
                        ramp_mode: live.ramp_mode,
                        sample_ramp_stride: live.sample_ramp_stride,
                        ramp_strategy,
                        ramp_context: &ramp_context,
                        block_start,
                        log_object_positions: self.log_object_positions,
                        is_first,
                        measure_breakdown,
                    },
                    live.speaker_params,
                    &binaural_params,
                    live.object_test,
                    object_test_block.as_ref(),
                    &mut output,
                );
                cascade_diag = Some(diag);
            } else {
                // The ramps advance below, without the speaker stage.
                self.speaker_stage.drop_gain_carries();
                self.binaural_pos_buf.clear();
                self.binaural_pos_buf
                    .resize(input_channel_count, [0.0, 1.0, 0.0]);
                self.binaural_gain_buf.clear();
                self.binaural_gain_buf
                    .resize(input_channel_count, crate::binaural::ChannelGain::flat(0.0));
                self.binaural_direct_buf.clear();
                self.binaural_direct_buf
                    .resize(input_channel_count, Default::default());
                let num_routed = channel_routing.len();
                {
                    let states = &mut self.channel_states;
                    for c in 0..input_channel_count {
                        // Object-level mute as a 0/1 factor (per-object output gain was
                        // removed; only mute remains live-tunable), the
                        // source box, which mutes a channel outside it alike,
                        // and "mute static objects", anything not moving.
                        let muted = matches!(self.object_params_buf.get(c), Some(o) if o.muted);
                        let still = live
                            .static_mute
                            .is_some_and(|mute| mute.mutes(c, states.get(c)));
                        let outside = live.source_bounds.is_some_and(|bounds| {
                            states.get(c).is_some_and(|state| {
                                !bounds.admits(Self::source_position(
                                    c,
                                    state,
                                    &channel_routing,
                                    active_label_to_speaker,
                                    active_layout,
                                ))
                            })
                        });
                        let obj_gain = if muted || outside || still { 0.0 } else { 1.0 };
                        // Stream metadata gain, same semantics as the VBAP path:
                        // silent (−inf floor) until the first metadata arrives.
                        let gain_db = states
                            .get(c)
                            .filter(|s| s.initialized)
                            .map(|s| s.gain_db)
                            .unwrap_or(components::GAIN_DB_NEG_INF);
                        let gain_linear = components::gain_db_to_linear(gain_db);
                        // Slewed like the VBAP path, and handed down as the
                        // ramp so the binaural stage applies it per sample
                        // rather than stepping the block-end value.
                        let ramp_samples = self.sample_rate as f32 * GAIN_SLEW_SECS;
                        if let Some(state) = states.get_mut(c) {
                            let (start, step) = state.slew_gain(
                                obj_gain * gain_linear,
                                sample_length,
                                ramp_samples,
                            );
                            self.binaural_gain_buf[c] =
                                crate::binaural::ChannelGain { start, step };
                        } else {
                            self.binaural_gain_buf[c] = crate::binaural::ChannelGain::flat(0.0);
                        }
                        // Same direct/virtual split as the VBAP path.
                        let direct_label = match channel_routing.get(c) {
                            Some(ChannelRoute::Direct(label)) if c < num_routed => Some(*label),
                            _ => None,
                        };
                        if let Some(label) = direct_label {
                            // Direct channel: place it at its resolved speaker's
                            // direction. A channel routed to a non-spatialized
                            // speaker keeps the direct-routing intent in
                            // headphone mode too: fed to both ears equally, no
                            // HRTF (issue #156). Only the LFE itself gets the
                            // LFE's low-pass and level (#891): a main bed kept
                            // on a "fixed bed" speaker plays dry, full band.
                            if let Some(&spk) = active_label_to_speaker.get(&label) {
                                if let Some(s) = active_layout.speakers.get(spk) {
                                    self.binaural_pos_buf[c] =
                                        speaker_position([s.x as f64, s.y as f64, s.z as f64]);
                                    self.binaural_direct_buf[c] =
                                        crate::binaural::ChannelFeed::for_speaker(
                                            s.spatialize,
                                            matches!(
                                                label,
                                                bridge_api::RChannelLabel::LFE
                                                    | bridge_api::RChannelLabel::LFE2
                                            ),
                                        );
                                }
                            }
                        } else if let Some(st) = states.get_mut(c) {
                            // Advance the position ramp for this block (Frame-mode
                            // granularity: the binaural stage updates HRIR/ITD once
                            // per block anyway). Nothing else advances ramps in
                            // binaural mode — the VBAP mix loop that normally does
                            // is bypassed — so without this every object stays at
                            // the ramp default [0,0,0]: dead centre, and rotation-
                            // invariant (the zero vector ignores the head pose).
                            //
                            // The block's position is the one on its first
                            // sample; the moves scheduled on the samples
                            // after it start on theirs as the ramp walks
                            // through the block.
                            let ramp = &mut st.ramp;
                            let schedule = &mut st.schedule;
                            if sample_length > 0 {
                                schedule::start_due_moves(
                                    ramp,
                                    schedule,
                                    block_start,
                                    ramp_strategy,
                                    &ramp_context,
                                );
                            }
                            schedule::evaluate(ramp, ramp_strategy, &ramp_context);
                            self.binaural_pos_buf[c] = heard_position(ramp.output_position);
                            ramp.commit_output_position();
                            match sample_length.checked_sub(1) {
                                Some(last) => {
                                    schedule::walk_to(
                                        ramp,
                                        schedule,
                                        block_start,
                                        0,
                                        last,
                                        ramp_strategy,
                                        &ramp_context,
                                    );
                                    ramp.advance_ramp(1);
                                }
                                None => {
                                    ramp.advance_ramp(0);
                                }
                            }
                        }
                    }
                }
                // An object test in headphone mode renders as what it is — an
                // object — through the full HRIR path, instead of being silent
                // the way a speaker test necessarily is here (there is no
                // speaker to excite). Level is already folded into the block,
                // so the gain is unity.
                let extra = object_test_block
                    .as_ref()
                    .map(|block| crate::binaural::ExtraSource {
                        pcm: block.pcm,
                        // The orbit position, so the HRIR follows the source round
                        // the room exactly as the speaker path's gains do.
                        position: heard_position(block.position.map(|v| v as f64)),
                        gain: 1.0,
                    });
                self.binaural.render_frame(
                    input_pcm,
                    input_channel_count,
                    sample_length,
                    &binaural_params,
                    &self.binaural_pos_buf,
                    &self.binaural_gain_buf,
                    &self.binaural_direct_buf,
                    extra,
                    &mut output,
                );
            }
            // Output gain parity with the speaker path: master gain × dialnorm
            // (auto-gain reductions are already folded into master_gain).
            let loudness = if live.use_loudness {
                f32::from_bits(
                    self.loudness_gain
                        .load(std::sync::atomic::Ordering::Acquire),
                )
            } else {
                1.0
            };
            let total_gain = live.master_gain * loudness;
            // Ear-channel mute/gain: dedicated live params (the ears used to
            // ride the first two per-speaker slots, which now belong to the
            // virtual FL/FR rows in cascaded mode).
            let ear = |idx: usize| -> f32 {
                let e = ears[idx.min(1)];
                if e.muted { 0.0 } else { e.gain }
            };
            let gain_l = total_gain * ear(0);
            let gain_r = total_gain * ear(1);
            // Apply the ear gains and track the output peak in the same pass
            // (a whole immersive stream summed onto two channels exceeds full
            // scale easily, so the stereo bus needs the same overload
            // handling as the speaker path).
            let mut peak_sample: f32 = 0.0;
            let mut peak_ear: usize = 0;
            for frame in output.chunks_exact_mut(2) {
                frame[0] *= gain_l;
                frame[1] *= gain_r;
                let a_l = frame[0].abs();
                if a_l > peak_sample {
                    peak_sample = a_l;
                    peak_ear = 0;
                }
                let a_r = frame[1].abs();
                if a_r > peak_sample {
                    peak_sample = a_r;
                    peak_ear = 1;
                }
            }

            // Clipping handling — same policy as the speaker path below:
            // detection always at 0 dBFS so the UI indicators work with
            // auto-gain off; the correction (when enabled) folds into the
            // shared master gain, targeting the configured ceiling.
            if peak_sample > 1.0 {
                self.control.note_clip(peak_ear);
                if live.auto_gain
                    && let Some(new_master_gain) =
                        self.fold_clip_into_master_gain(peak_sample, live.auto_gain_ceiling_db)
                {
                    log::warn!(
                        "Clipping detected on headphone {} (peak={:.3})! Master gain reduced to {:.4} ({:.1} dB), ceiling {:.1} dBFS",
                        if peak_ear == 0 { "L" } else { "R" },
                        peak_sample,
                        new_master_gain,
                        linear_to_db(new_master_gain),
                        live.auto_gain_ceiling_db
                    );
                }
            }
            self.apply_output_mode_fade(&mut output, 2);
            // Cascaded mode returns the virtual mix diagnostics: they index
            // the app layout, so the object meters stay valid on headphones.
            return Ok(match cascade_diag {
                Some(mut diag) => {
                    diag.object_gains.sort_unstable_by_key(|(idx, _)| *idx);
                    diag.object_band_gains.sort_unstable_by_key(|(idx, _)| *idx);
                    diag.object_band_sq.sort_unstable_by_key(|(idx, _)| *idx);
                    RenderedFrame {
                        samples: output,
                        // Matches the `sample_length * 2` resize above: this
                        // branch always emits a stereo ear pair.
                        n_channels: 2,
                        object_gains: diag.object_gains,
                        object_band_gains: diag.object_band_gains,
                        object_band_sq: diag.object_band_sq,
                        object_test_position,
                        object_test_level,
                        crossover_time_ms: smoothed_crossover_time_ms(
                            &mut self.crossover_duty_ema,
                            diag.crossover_elapsed,
                            sample_length,
                            self.sample_rate,
                            measure_breakdown,
                        ),
                    }
                }
                None => RenderedFrame {
                    samples: output,
                    n_channels: 2,
                    object_gains: Vec::new(),
                    object_band_gains: Vec::new(),
                    object_band_sq: Vec::new(),
                    object_test_position,
                    object_test_level,
                    // The plain binaural path carries no crossover: a genuine
                    // zero, folded into the EMA so the display decays to 0.
                    crossover_time_ms: smoothed_crossover_time_ms(
                        &mut self.crossover_duty_ema,
                        std::time::Duration::ZERO,
                        sample_length,
                        self.sample_rate,
                        measure_breakdown,
                    ),
                },
            });
        }

        // Reuse the donated buffer — resize (no alloc if capacity suffices) and zero it.
        let mut output = samples_buf;
        let required = sample_length * self.num_speakers;
        output.clear();
        output.resize(required, 0.0);

        // Check if this is the first render for detailed logging
        let is_first = self
            .first_render
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        cascade::reseed_interp_on_width_change(
            &mut self.channel_states,
            &mut self.last_mix_num_speakers,
            self.speaker_stage.num_speakers,
        );
        let frame = speaker_stage::SpeakerStageFrame {
            input_pcm,
            input_channel_count,
            sample_length,
            channel_routing: &channel_routing,
            label_to_speaker: active_label_to_speaker,
            layout: active_layout,
            object_params: live.object_params,
            source_bounds: live.source_bounds,
            static_mute: live.static_mute,
            ramp_mode: live.ramp_mode,
            sample_ramp_stride: live.sample_ramp_stride,
            ramp_strategy,
            ramp_context: &ramp_context,
            block_start,
            log_object_positions: self.log_object_positions,
            is_first,
            measure_breakdown,
        };
        let mut diag =
            self.speaker_stage
                .mix_channels(frame, &mut self.channel_states, &mut output);

        // topology_guard is an ArcSwap Guard (no lock held); drop it here to make the
        // intent explicit before the gain/auto-gain section.
        drop(topology_guard);

        // Increment frame counter
        let _frame_num = self
            .frame_counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        // Dialog norm: only apply if the live flag is set.
        let loudness = if live.use_loudness {
            f32::from_bits(
                self.loudness_gain
                    .load(std::sync::atomic::Ordering::Acquire),
            )
        } else {
            1.0
        };

        // Auto-gain reduction is folded directly into `master_gain` (see the
        // clipping branch below), so it needs no separate factor here.
        let total_gain = live.master_gain * loudness;

        // Both tests land before finalize, so they go through the same
        // per-speaker gain, delay and mute as programme audio — the point is to
        // hear what the speakers will actually do, not a bypassed signal.
        //
        // The object test goes first because its isolation is the broader
        // statement (it silences the programme on every speaker, having no one
        // speaker of its own). Running the speaker test afterwards lets its
        // narrower isolation win on the speaker it targets, which is the
        // sensible reading when a user deliberately starts both at once.
        let frames = if self.speaker_stage.num_speakers > 0 {
            output.len() / self.speaker_stage.num_speakers
        } else {
            0
        };
        // Disjoint field borrows: the source lends the block, the stage places it.
        let block = self.object_test_source.next_block(
            live.object_test,
            live.object_test_rotation,
            object_test_clip.as_deref(),
            self.sample_rate,
            frames,
        );
        let object_test_position = block.as_ref().map(|b| b.position);
        let object_test_level = block.as_ref().map(|b| (b.peak_dbfs, b.rms_dbfs));
        let object_test_active = self.speaker_stage.inject_object_test(
            live.object_test,
            block.as_ref(),
            ramp_context.render_params(),
            &mut output,
        );

        let test_active = self.speaker_stage.inject_speaker_test(
            live.speaker_test,
            self.sample_rate,
            &mut output,
        ) || object_test_active;

        // Measurement samples are prepared off-thread and sent directly to
        // the selected physical output, through its existing gain and delay;
        // a bass-managed sweep is placed at its speaker's position instead,
        // through the crossover, like an object.
        let measurement_active = self.control.measurement.armed() && {
            let rendered = self.control.measurement.render_with_source(
                &mut output,
                &mut self.measurement_source,
                crate::measurement::Configuration {
                    sample_rate: self.sample_rate,
                    width: self.speaker_stage.num_speakers,
                    speaker_generation: self.speaker_params_generation_seen,
                    geometry_generation: self
                        .control
                        .geometry_generation
                        .load(std::sync::atomic::Ordering::Acquire),
                    master_gain_bits: live.master_gain.to_bits(),
                },
                std::time::Instant::now(),
            );
            if let Some(position) = rendered.source_at {
                self.speaker_stage.inject_measurement_source(
                    &self.measurement_source,
                    position,
                    ramp_context.render_params(),
                    &mut output,
                );
            }
            rendered.owned
        };
        // Programme loudness metadata must not rescale a measurement.
        let total_gain = if measurement_active {
            live.master_gain
        } else {
            total_gain
        };
        let test_active = test_active || measurement_active;

        let (peak_sample, peak_speaker_idx) = if headphone_bands_installed {
            output.fill(0.0);
            (0.0, 0)
        } else {
            // Before each output's gain and delay: the filters shape the
            // speaker feed, the level and time alignment come after.
            self.output_correction
                .process(&mut output, self.speaker_stage.num_speakers);
            self.speaker_stage
                .finalize_output(live.speaker_params, total_gain, &mut output)
        };

        // Clipping handling. Detection is always at 0 dBFS (peak > 1.0) and the
        // clip flag is raised (with the offending speaker) regardless of auto-gain
        // so the UI clip indicators work even when auto-gain is disabled.
        //
        // Suppressed while a test runs: a deliberately loud test signal would
        // otherwise fold itself into the master gain and quietly rescale the
        // very thing being judged by ear, leaving the mix attenuated afterwards.
        if peak_sample > 1.0 && !test_active {
            self.control.note_clip(peak_speaker_idx);

            // Auto-gain: fold the required attenuation directly into the live
            // master gain (peak-hold, no recovery) so the reduction is visible on
            // the master control and persisted with it. Detection stays at 0 dBFS
            // but the correction targets the configured ceiling (default −1 dBFS),
            // leaving headroom so it fires less often. The live params are written
            // only on clipping frames (transient), never in steady state.
            //
            // The log + name resolution live here (not in the always-run flag path)
            // so a sustained clip with auto-gain *off* only flips the atomic flag for
            // the UI indicators — it does not spam the log or load the topology each
            // frame. With auto-gain on, the correction makes clips transient anyway.
            if live.auto_gain
                && let Some(new_master_gain) =
                    self.fold_clip_into_master_gain(peak_sample, live.auto_gain_ceiling_db)
            {
                // The speaker is named straight from the topology, without
                // building a `String` on the audio thread.
                let topology = self.control.active_topology();
                let name = topology
                    .speaker_layout
                    .speakers
                    .get(peak_speaker_idx)
                    .map(|s| s.name.as_str());
                log::warn!(
                    "Clipping detected on speaker '{}' (peak={:.3})! Master gain reduced to {:.4} ({:.1} dB), ceiling {:.1} dBFS",
                    SpeakerName(name, peak_speaker_idx),
                    peak_sample,
                    new_master_gain,
                    linear_to_db(new_master_gain),
                    live.auto_gain_ceiling_db
                );
            }
        }

        let speaker_channels = self.num_speakers;
        self.apply_output_mode_fade(&mut output, speaker_channels);
        // One entry per channel, so the keys are unique and an unstable sort
        // gives the stable order — without the scratch buffer a stable sort
        // allocates past a few dozen entries.
        diag.object_gains.sort_unstable_by_key(|(idx, _)| *idx);
        diag.object_band_gains.sort_unstable_by_key(|(idx, _)| *idx);
        diag.object_band_sq.sort_unstable_by_key(|(idx, _)| *idx);
        Ok(RenderedFrame {
            samples: output,
            // Matches the `sample_length * self.num_speakers` resize above.
            // Read from the field, not from output_channel_count(): that one
            // re-reads the live output mode, which the OSC thread may have
            // flipped since this branch was chosen.
            n_channels: self.num_speakers,
            object_gains: diag.object_gains,
            object_band_gains: diag.object_band_gains,
            object_band_sq: diag.object_band_sq,
            object_test_position,
            object_test_level,
            crossover_time_ms: smoothed_crossover_time_ms(
                &mut self.crossover_duty_ema,
                diag.crossover_elapsed,
                sample_length,
                self.sample_rate,
                measure_breakdown,
            ),
        })
    }

    /// Get the number of output speakers
    /// Whether the binaural (headphone) output path is active — hosts use this
    /// to route their metering (ears vs speakers) without guessing from the
    /// channel count (a 2.0 speaker layout is also 2-channel).
    pub fn output_is_binaural(&self) -> bool {
        matches!(
            self.control.live.read().binaural.output_mode,
            crate::live_params::OutputMode::Binaural
        )
    }

    /// Constant DSP latency of the rendered output, in samples at the engine
    /// sample rate: input PCM fed to [`Self::render_frame`] emerges this many
    /// samples later in the rendered stream. 0 for the default filters;
    /// non-zero when the linear-phase FIR crossover sits on the rendered path,
    /// and on the headphone paths, where everything waits for the LFE's
    /// low-pass (see [`crate::binaural::lfe`]), a BRIR set's convolution on
    /// top.
    /// Reflects the path the LAST rendered frame took (0 before the first
    /// frame) and may change mid-stream when the crossover engine or the
    /// output mode is switched live. Hosts subtract `latency / sample_rate`
    /// from output presentation timestamps (or delay video by the same
    /// amount) to preserve A/V sync.
    pub fn output_latency_samples(&self) -> usize {
        self.last_output_latency
    }

    /// The virtual-speaker bus of the last cascaded frame, when the cascade
    /// rendered it — the cascaded binaural mode, or a BRIR source, which
    /// forces the cascade whatever the mode: `(interleaved_samples,
    /// channel_count)` in app-layout speaker order, post per-speaker params.
    /// The host meters this so Studio's speaker gauges show the virtual or
    /// measured room while the stereo output feeds the ear meters. `None`
    /// outside the cascade.
    pub fn virtual_bus(&self) -> Option<(&[f32], usize)> {
        if !self.headphone_path.is_some_and(|path| path.cascaded) {
            return None;
        }
        (!self.virtual_bus.is_empty())
            .then_some((self.virtual_bus.as_slice(), self.speaker_stage.num_speakers))
    }

    /// Auto-gain: fold the attenuation that brings `peak` down to
    /// `ceiling_db` into the shared live master gain (peak-hold, no recovery),
    /// so the reduction is visible on the master control and persisted with
    /// it, and return the new master gain. Shared by the speaker and the
    /// headphone paths.
    ///
    /// Runs only on clipping frames (which the correction makes transient),
    /// never in steady state. Writing the live params copies them, and is
    /// skipped — `None` — while a control thread is writing them: the render
    /// thread does not wait, and the next clipping frame folds instead.
    /// Applying the gain to the published value preserves any concurrent OSC
    /// master change.
    fn fold_clip_into_master_gain(&self, peak: f32, ceiling_db: f32) -> Option<f32> {
        // Bring the peak down to the ceiling rather than exactly 0 dBFS.
        let required_gain = db_to_linear(ceiling_db) / peak;
        let new_master_gain = {
            let mut params = self.control.live.try_write()?;
            params.master_gain *= required_gain;
            params.master_gain
        };
        self.control.mark_dirty();
        self.control.bump_live_state();
        self.auto_gain_triggered
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Some(new_master_gain)
    }

    /// Apply the in-flight output-mode cross-fade to an interleaved block, and
    /// adopt the requested mode when the outgoing ramp bottoms out.
    ///
    /// No-op in steady state — the common case costs one `Option` check. The
    /// ramp is linear and spans `mode_fade_samples`, which may be longer than
    /// one block, so the gain is carried across frames by `remaining`.
    fn apply_output_mode_fade(&mut self, output: &mut [f32], n_channels: usize) {
        let Some(fade) = self.mode_fade.as_mut() else {
            return;
        };
        if n_channels == 0 || fade.total == 0 {
            self.mode_fade = None;
            return;
        }
        let frames = output.len() / n_channels;
        let total = fade.total as f32;
        for f in 0..frames {
            // `remaining` counts down through the ramp; a frame past the end
            // or before its start holds the endpoint gain rather than
            // overshooting.
            let left = fade.remaining.saturating_sub(f).min(fade.total) as f32;
            let ramp = left / total; // 1 → 0 across the ramp
            let gain = if fade.fading_out { ramp } else { 1.0 - ramp };
            let base = f * n_channels;
            for s in &mut output[base..base + n_channels] {
                *s *= gain;
            }
        }
        fade.remaining = fade.remaining.saturating_sub(frames);
        if fade.remaining > 0 {
            return;
        }
        if fade.fading_out {
            // Bottom of the ramp: the block just faded to silence, so swapping
            // chains here is inaudible. Re-read the request rather than caching
            // it — the user may have flipped again mid-fade, and the newest
            // intent is the right one to land on.
            let live = self.control.live.read();
            let faded_out = self.active_output_mode;
            self.active_output_mode = live.binaural.output_mode;
            self.headphone_path_released = self.active_output_mode == faded_out;
            // A headphone stage taken up first plays its latency, silent: the
            // ramp up starts at its sound. Flipped back to the mode that was
            // fading out, the stage never stopped and has sound at once.
            let silent = match (self.active_output_mode, &live.binaural.hrir_source) {
                (mode, _) if mode == faded_out => 0,
                (crate::live_params::OutputMode::SpeakerArray, _) => 0,
                (_, crate::binaural::HrirSource::Brir(_)) => self.brir.latency_samples(),
                _ => self.binaural.latency_samples(),
            };
            fade.remaining = silent + fade.total;
            fade.fading_out = false;
        } else {
            self.mode_fade = None;
        }
    }

    pub fn num_speakers(&self) -> usize {
        self.num_speakers
    }

    /// The sample rate the renderer's DSP is built for (see
    /// [`set_sample_rate`](Self::set_sample_rate)).
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Number of channels the renderer actually emits this frame: 2 in binaural
    /// (headphone) mode, otherwise the speaker count. Hosts must size their sink
    /// and `RenderedAudio` from this, not from [`num_speakers`](Self::num_speakers).
    pub fn output_channel_count(&self) -> usize {
        match self.emitted_output_mode() {
            crate::live_params::OutputMode::Binaural => 2,
            crate::live_params::OutputMode::SpeakerArray => self.num_speakers,
        }
    }

    /// The output mode the next rendered frame comes out in.
    ///
    /// The ACTIVE mode, not the live one: across a cross-fade the live flag
    /// already names the incoming mode while the samples are still the
    /// outgoing one's. Reporting the request would tell the host to resize
    /// its sink for audio that has not been rendered yet.
    ///
    /// Except before the first frame, which takes the request as it stands
    /// (there is nothing to fade from): reporting the mode the renderer was
    /// built with sized the CLI's sink for the speakers when the config asked
    /// for headphones, and the rebuild at the right width on the next frame
    /// reopened the output file — the opening block was lost.
    fn emitted_output_mode(&self) -> crate::live_params::OutputMode {
        if self.has_rendered_frame {
            self.active_output_mode
        } else {
            self.control.live.read().binaural.output_mode
        }
    }

    /// Whether the renderer emits one channel per layout speaker this frame
    /// (the speaker array, not the binaural stereo pair). Same active mode as
    /// [`output_channel_count`](Self::output_channel_count).
    pub fn output_is_speaker_array(&self) -> bool {
        matches!(
            self.emitted_output_mode(),
            crate::live_params::OutputMode::SpeakerArray
        )
    }

    /// Names of the channels the renderer emits, in output order, one per
    /// [`output_channel_count`](Self::output_channel_count): the layout's
    /// speaker names, or `FL`/`FR` for the binaural pair (a 2.0 speaker layout
    /// keeps its own names). Every host labels its sink from this, so a
    /// headphone switch cannot leave a speaker-named, speaker-wide channel map
    /// behind a stereo stream. Allocates: call it when (re)building a sink,
    /// not per frame.
    pub fn output_channel_names(&self) -> Vec<String> {
        if self.output_is_speaker_array() {
            self.speaker_names()
        } else {
            vec!["FL".to_string(), "FR".to_string()]
        }
    }

    pub fn speaker_layout(&self) -> crate::speaker_layout::SpeakerLayout {
        self.control.active_layout()
    }

    /// Get speaker names
    pub fn speaker_names(&self) -> Vec<String> {
        self.control
            .topology
            .load()
            .speaker_layout
            .speaker_names()
            .into_iter()
            .map(|s| s.to_string())
            .collect()
    }

    /// Get spread resolution
    pub fn spread_resolution(&self) -> f32 {
        self.spread_resolution
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod grid_request_tests;

#[cfg(test)]
mod golden_tests;

#[cfg(test)]
mod stale_audio_tests;

#[cfg(all(test, feature = "perf-gate"))]
mod perf_gate;
