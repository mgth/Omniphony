//! Cascaded binaural mode (issue #220): the app's speaker pipeline renders
//! onto **the app's own speaker layout** treated as a virtual room, then each
//! virtual speaker is binauralised as a static source by the existing
//! [`crate::binaural`] renderer.
//!
//! Since #223 the mode ran a *second* [`super::SpeakerRenderStage`] on a
//! dedicated `cascade_layout`; that separate layout is gone. The virtual room
//! IS the configured speaker layout, and the mode reuses the **main** stage —
//! idle in binaural mode anyway — so:
//!
//! - every rendering option applies (room mapping, distance, spread,
//!   crossover, ramp modes, backend), exactly as on the physical room —
//!   except the speakers' bass limits: headphones have none, so no
//!   speaker's `freq_low` applies to its virtual twin (#891). The crossover
//!   splits at the same edges, every virtual speaker in every band below
//!   its `freq_high`. A layout that declares a `freq_low` has its bands
//!   rebuilt on a speaker↔headphone switch (on the first frame of the
//!   incoming mode), and the speaker path stays silent until its own are
//!   back;
//! - the per-speaker live params (gain / mute / delay rows in Studio) drive
//!   the virtual speakers one-for-one;
//! - delay-line and crossover state carry over seamlessly across
//!   speaker↔headphone switches (same stage, same width, same crossover
//!   bank, whose filter memory a rebuild of the bands keeps);
//! - the per-object monitoring outputs index the app layout, so the object
//!   meters stay valid in cascade mode.
//!
//! The cost model holds: the convolution count is bound by the layout size
//! whatever the stream carries, and with a static head the per-source HRIR
//! update no-ops ([`crate::binaural::EarConvolver::set_coeffs_smooth`]
//! compares kernels).
//!
//! Headphone L/R gain/mute deliberately do NOT ride the first two per-speaker
//! slots anymore (they would collide with the virtual FL/FR rows): the ears
//! have dedicated live params ([`crate::live_params::EarLiveParams`]).
//!
//! With a room impulse response set selected
//! ([`crate::binaural::HrirSource::Brir`]) the buses go to the BRIR stage
//! ([`crate::binaural::BrirStage`]) instead of the HRTF stage: each virtual
//! speaker is convolved with the pair measured from the set's nearest
//! loudspeaker, and the mode is implied by the source — a room response only
//! knows its loudspeakers, so it is the virtual room whatever `mode` says.

use std::sync::Arc;

use crate::binaural::brir::{BrirLoadOptions, OrientationSelection};
use crate::live_params::{BinauralLiveParams, RenderTopology};

use super::ChannelState;
use super::speaker_stage::{SpeakerRenderStage, SpeakerStageDiagnostics, SpeakerStageFrame};

/// Binaural input geometry + bus scratch for the cascaded mode, derived from
/// the speaker layout the main stage's bands were built for. Cheap to rebuild
/// (no engines — the mode reuses the main [`SpeakerRenderStage`]).
pub(super) struct CascadeStage {
    /// Identity of the topology this geometry was derived from.
    pub(super) topology_identity: usize,
    /// One entry per speaker of the app layout. Non-spatialized entries are
    /// fed direct: both ears, no HRTF (issue #156). The speaker the LFE
    /// labels map to is low-passed and at the LFE level (#891, see
    /// `binaural::lfe`); any other plays dry, full band.
    pub(super) bin_pos: Vec<[f64; 3]>,
    pub(super) bin_gain: Vec<crate::binaural::ChannelGain>,
    pub(super) bin_direct: Vec<crate::binaural::ChannelFeed>,
    /// The topology is a BRIR set's own loudspeakers
    /// ([`RenderTopology::brir_layout`]): the editable layout's per-speaker
    /// rows index other speakers, so none applies.
    pub(super) brir_layout: bool,
    /// Interleaved virtual-speaker bus the binaural stage consumes as its PCM
    /// input. Reused every frame; exposed to the host for virtual metering
    /// (see `SpatialRenderer::virtual_bus`).
    pub(super) bus: Vec<f32>,
}

impl CascadeStage {
    /// Total virtual buses (= the app layout's speaker count).
    #[inline]
    pub(super) fn num_buses(&self) -> usize {
        self.bin_pos.len()
    }

    /// The virtual speakers of `topology`, padded to the stage's `width`:
    /// the main stage mixes onto all its channels, and a layout narrower
    /// than the width it was opened with (a BRIR set's loudspeakers, an
    /// edited layout) leaves the last ones silent. They are direct buses,
    /// so no convolver is spent on them.
    pub(super) fn from_topology(
        topology: &RenderTopology,
        topology_identity: usize,
        width: usize,
    ) -> Self {
        let speakers = &topology.speaker_layout.speakers;
        let total = width.max(speakers.len());
        // Where the stage pans onto each speaker, so the binaural stages
        // convolve the direction the gains place a source at: a cartesian
        // entry is a fraction of the room the topology pans in (a BRIR
        // set's loudspeakers are, of their measured room — #803), warped
        // with it as `spatializable_positions_for_room` does; a polar entry
        // states its direction and is read as it is.
        let room = topology.room;
        let mut bin_pos: Vec<[f64; 3]> = speakers
            .iter()
            .map(|s| {
                let p = if s.coord_mode.eq_ignore_ascii_case("cartesian") {
                    room.scale([s.x, s.y, s.z])
                } else {
                    [s.x, s.y, s.z]
                };
                [p[0] as f64, p[1] as f64, p[2] as f64]
            })
            .collect();
        // Where the LFE plays: the speaker(s) its labels map to.
        let lfe_speakers = [
            bridge_api::RChannelLabel::LFE,
            bridge_api::RChannelLabel::LFE2,
        ]
        .map(|label| topology.label_to_speaker.get(&label).copied());
        let mut bin_direct: Vec<crate::binaural::ChannelFeed> = speakers
            .iter()
            .enumerate()
            .map(|(i, s)| {
                crate::binaural::ChannelFeed::for_speaker(
                    s.spatialize,
                    lfe_speakers.contains(&Some(i)),
                )
            })
            .collect();
        bin_pos.resize(total, [0.0, 1.0, 0.0]);
        bin_direct.resize(total, crate::binaural::ChannelFeed::Dry);
        Self {
            topology_identity,
            bin_pos,
            // Per-channel level shaping happens in the virtual mix (including
            // the per-speaker rows); the binaural stage sees unity buses.
            bin_gain: vec![crate::binaural::ChannelGain::flat(1.0); total],
            bin_direct,
            brir_layout: topology.brir_layout,
            bus: Vec::new(),
        }
    }
}

impl CascadeStage {
    /// Keep the cascade geometry in `slot` in step with `topology`: the one
    /// the main stage's installed bands were built for
    /// ([`SpeakerRenderStage::installed_topology`]), which the published one
    /// only becomes once the stage's worker has built its bands. Called from
    /// `render_frame` *before* the live snapshot is taken. Infallible and
    /// cheap — just position/flag vectors off the layout.
    pub(super) fn follow(slot: &mut Option<Self>, topology: &Arc<RenderTopology>, width: usize) {
        let topology_identity = Arc::as_ptr(topology) as usize;
        let up_to_date = slot
            .as_ref()
            .is_some_and(|c| c.topology_identity == topology_identity);
        if !up_to_date {
            *slot = Some(Self::from_topology(topology, topology_identity, width));
        }
    }
}

/// `RampMode::Interp` caches per-band gains sized to the *mixing* layout in
/// the shared `ChannelState`s. Since the cascade reuses the main stage the
/// width only changes on a relayout — clear the caches then so the next block
/// re-seeds, exactly like a channel's first block. Free function: it runs
/// after the `LiveSnapshot` is taken, so no `&mut self` method can exist there.
pub(super) fn reseed_interp_on_width_change(
    channel_states: &mut [ChannelState],
    last_mix_num_speakers: &mut usize,
    mix_width: usize,
) {
    if *last_mix_num_speakers == mix_width {
        return;
    }
    for state in channel_states {
        state.last_block_gains.clear();
    }
    *last_mix_num_speakers = mix_width;
}

/// What the BRIR loader keeps resident for the live selection: every
/// measured head orientation when the listener is tracked (an explicit
/// choice, else whether head tracking is in use: an OSC address with the
/// `osc` source, or a helper source), a single one otherwise — the whole
/// set's memory versus one orientation's.
pub(super) fn brir_load_options(b: &BinauralLiveParams) -> BrirLoadOptions {
    let tracked = b.brir.head_tracking.unwrap_or_else(|| b.tracking.in_use());
    BrirLoadOptions {
        orientations: if tracked {
            OrientationSelection::All
        } else {
            OrientationSelection::FrontOnly
        },
        max_length_s: b.brir.max_length_s,
        tail_floor_db: b.brir.tail_floor_db,
        room_level_db: b.brir.room_level_db,
    }
}

/// Run the virtual pipeline for one frame: the MAIN speaker stage mixes onto
/// the cascade buses, the output stage applies the per-speaker live params
/// (the same rows that drive physical speakers), then the binaural stage —
/// or the BRIR stage when `brir` is given — renders the fixed virtual
/// sources into `output` (interleaved stereo).
/// Returns the mix diagnostics — valid for the app layout, so object meters
/// keep working in cascade mode.
///
/// Free function over the exact fields it needs (not a `&mut self` method):
/// `render_frame` holds a `LiveSnapshot` borrowing other `SpatialRenderer`
/// fields for the whole frame.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_cascade_frame(
    cascade: &mut CascadeStage,
    stage: &mut SpeakerRenderStage,
    channel_states: &mut Vec<ChannelState>,
    binaural: &mut crate::binaural::BinauralRenderer,
    brir: Option<&mut crate::binaural::BrirStage>,
    frame: SpeakerStageFrame<'_>,
    speaker_params: &[crate::live_params::SpeakerLiveParams],
    binaural_params: &crate::binaural::BinauralFrameParams,
    object_test: Option<crate::live_params::ObjectTest>,
    object_test_block: Option<&crate::object_test::ObjectTestBlock<'_>>,
    output: &mut [f32],
) -> SpeakerStageDiagnostics {
    let total = cascade.num_buses();
    debug_assert_eq!(total, stage.num_speakers);
    let sample_length = frame.sample_length;
    cascade.bus.clear();
    cascade.bus.resize(sample_length * total, 0.0);

    let render_params = frame.ramp_context.render_params();
    let diag = stage.mix_channels(frame, channel_states, &mut cascade.bus);
    // The object test pans onto the virtual layout exactly where a real object
    // would, and is then binauralised with it — so cascaded mode needs no
    // separate binaural source, and hears the virtual room rather than bypassing
    // it. Placed before `finalize_output` for the same reason as on the physical
    // path: the per-speaker rows must apply to it too.
    stage.inject_object_test(
        object_test,
        object_test_block,
        render_params,
        &mut cascade.bus,
    );
    // Per-speaker rows apply to the virtual speakers; unity total gain —
    // master gain applies once, on the final stereo. The returned peak is
    // ignored: clip handling watches the stereo output, and auto-gain must
    // never react to virtual buses.
    //
    // On a BRIR set's own loudspeakers there are no rows: the measurement
    // carries the room's levels and delays, and the editable layout's rows
    // index other speakers.
    let speaker_params = if cascade.brir_layout {
        &[]
    } else {
        speaker_params
    };
    let _ = stage.finalize_output(speaker_params, 1.0, &mut cascade.bus);

    match brir {
        // The buses are the BRIR stage's input: one measured pair per
        // virtual speaker, the head following the set's orientations.
        Some(brir) => {
            brir.configure_buses(
                &cascade.bin_pos,
                &cascade.bin_direct,
                cascade.topology_identity,
            );
            brir.render_frame(
                &cascade.bus,
                total,
                sample_length,
                binaural_params.head_pose,
                output,
            );
        }
        // The buses are the binaural stage's PCM input; the virtual speakers
        // are its fixed sources. With a static head the per-source HRIR
        // update no-ops and only `total` convolver pairs run, whatever the
        // object count.
        None => binaural.render_frame(
            &cascade.bus,
            total,
            sample_length,
            binaural_params,
            &cascade.bin_pos,
            &cascade.bin_gain,
            &cascade.bin_direct,
            // No extra source: the test is already on the buses above.
            None,
            output,
        ),
    }
    diag
}
