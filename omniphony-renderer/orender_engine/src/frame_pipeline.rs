//! The per-frame sequence of a render host, written once for both: the
//! embedded [`Engine`] (liborender, inside mpv) and the `orender render` CLI.
//!
//! Each host used to run its own copy of this sequence, each described as
//! mirroring the other, and every change to the frame path had to be made
//! twice: one made on one side only was silent, the player and the CLI simply
//! rendered differently. The sequence now lives here, in two calls:
//!
//! - [`FramePipeline::prepare`], what a frame says about the stream: the
//!   renderer follows its rate, its dialogue normalisation is latched, and
//!   its metadata is planned into the object frame's events (and shown);
//! - [`FramePipeline::render`], its audio: the channel-content plan and the
//!   objects synthesized from it, the PCM with the DRC ramp and the dialogue
//!   level, metering, the render, and the meter bundle.
//!
//! What stays with a host is its plumbing — the decode thread, segment starts
//! and resets (each host has its own around the shared
//! [`StreamState::begin_segment`]), where the bridge's declaration comes from,
//! the output buffers and sinks. The in-process overlay is fed from here; it
//! self-gates ([`overlay::is_active`]), so the CLI, which never pulls it, pays
//! one atomic load per frame.
//!
//! `tests/host_parity.rs` in the CLI crate holds the two hosts to the same
//! output, bit for bit.
//!
//! [`Engine`]: crate::engine::Engine

use anyhow::Result;
use bridge_api::{RChannelLabel, RCoordinateFormat, RDecodedFrame};
use renderer::metering::{AudioMeter, DutyEma, MeterSnapshot};
use renderer::spatial_renderer::SpatialRenderer;

use crate::channel_objects::StageCounts;
use crate::events::{Configuration, KEPT_EVENTS};
use crate::object_curves::Made;
use crate::object_name::ObjectName;
use crate::osc::{MeterTimings, ObjectMeta, OscSender};
use crate::render_metering::{meter_render_input, meter_render_output};
use crate::stream_state::StreamState;
use crate::virtual_bed::BedPlanKind;
use crate::{overlay, render};

/// What a frame's render produced.
pub enum FrameOutput {
    /// The renderer's output, interleaved, `channels` wide: the speakers, or
    /// the binaural pair.
    Rendered { samples: Vec<f32>, channels: usize },
    /// Channel content whose labels map to nothing: silence as wide as the
    /// renderer's output, so the host still advances by the frame.
    Silence { samples: Vec<f32>, channels: usize },
    /// Channel content in the `host` channel render mode: nothing was
    /// rendered, the decoded channels are the host's to play as they are.
    /// The donated buffer comes back unused.
    Passthrough { unused: Vec<f32> },
}

/// A frame's render: its output, and what the host reports about it.
pub struct FrameRender {
    pub output: FrameOutput,
    /// The render call alone, raw (the meter bundle carries it smoothed);
    /// 0 when nothing was rendered.
    pub render_ms: f32,
    /// A meter bundle went out for this frame.
    pub meter_bundle_sent: bool,
}

/// The per-frame sequence and what it keeps across frames. See the
/// [module docs](self).
pub struct FramePipeline {
    /// The per-stream state and its rules.
    pub stream: StreamState,
    /// The frame's PCM as `f32`, the synthesized objects' channels appended:
    /// kept across frames so a steady stream allocates nothing.
    pcm_f32: Vec<f32>,
    /// Duty-cycle EMA of the render cost, for the meter bundle: raw per-frame
    /// timings alias with 40-sample TrueHD access units (the FIR crossover's
    /// burst lands on one frame in ~26), so the emitted figure is smoothed to
    /// a per-frame equivalent.
    render_duty: DutyEma,
    /// The labels of a channel frame are being rendered as silence (no
    /// mapping): said once when it starts, not on every frame.
    unmapped_labels: bool,
    /// The meter snapshot and the overlay's object levels, refilled on each
    /// metered frame: a send lends the snapshot to the OSC telemetry thread
    /// and takes a spare back, so metering allocates nothing once warm.
    meter_snapshot: MeterSnapshot,
    overlay_levels: Vec<(u32, f64)>,
    /// The evaluation grid last offered to the renderer's control: a
    /// stream's bridge hint is offered once, when it changes.
    offered_grid: Option<renderer::evaluation_grid::BridgeHint>,
    /// The payload being planned, refilled for each: a payload in every frame
    /// allocates nothing once warm.
    payload: Configuration,
    /// Where the last payload of more than [`KEPT_EVENTS`] was.
    long_payload_at: u64,
    /// The overlay was being drawn when the objects last moved: they are
    /// handed to it again on the next frame.
    overlay_behind: bool,
    /// The payloads of the next frame that are not the stream's
    /// ([`object_curves`](crate::object_curves)).
    pub made: Made,
}

impl FramePipeline {
    pub fn new(coordinate_format: RCoordinateFormat) -> Self {
        Self {
            stream: StreamState::new(coordinate_format),
            pcm_f32: Vec::new(),
            render_duty: DutyEma::default(),
            unmapped_labels: false,
            meter_snapshot: MeterSnapshot::default(),
            overlay_levels: Vec::new(),
            offered_grid: None,
            payload: Configuration::default(),
            long_payload_at: 0,
            overlay_behind: false,
            made: Made::default(),
        }
    }

    /// What `frame`, the block starting at `sample_pos`, says about the
    /// stream. Run once per frame, after the host has started a segment and
    /// taken on the bridge's declaration if the frame brings either, and
    /// before [`render`](Self::render).
    ///
    /// Everything sent to OSC from here on describes this block. The renderer
    /// follows the frame's rate; the frame's dialogue normalisation is latched
    /// (once per segment); each metadata payload marks the stream as carrying
    /// objects, updates the object↔channel declaration and the names, is
    /// planned into [`StreamState::frame_events`] and shown (OSC clients, the
    /// overlay).
    ///
    /// Without a renderer (a CLI run without `--enable-vbap`) nothing is
    /// planned; the objects are still declared and shown.
    pub fn prepare(
        &mut self,
        frame: &RDecodedFrame,
        sample_pos: u64,
        mut renderer: Option<&mut SpatialRenderer>,
        mut osc: Option<&mut OscSender>,
    ) -> Result<()> {
        let made = std::mem::take(&mut self.made);
        if let Some(osc) = osc.as_deref_mut() {
            osc.render_at(sample_pos);
        }
        if let Some(renderer) = renderer.as_deref_mut() {
            render::follow_stream_rate(renderer, frame.sampling_frequency)?;
            self.offer_bridge_grid(renderer);
        }
        let renderer = renderer.map(|renderer| &*renderer);
        let want_osc = osc.as_deref().is_some_and(OscSender::has_osc_clients);

        if let Some(renderer) = renderer
            && self.stream.latch_dialnorm(frame, renderer)
            && want_osc
            && let Some(osc) = osc.as_deref_mut()
        {
            osc.send_loudness_state();
        }

        // A frame that states no rate is at the renderer's, which follows the
        // stream's.
        let stated = frame.sampling_frequency;
        let sample_rate = match renderer {
            Some(renderer) if stated == 0 => renderer.sample_rate(),
            _ => stated,
        }
        .max(1);
        // On every frame, so that it comes at the same one whatever is stated
        // between the long payloads.
        let long_ago = 10 * u64::from(sample_rate.max(48_000));
        if sample_pos.abs_diff(self.long_payload_at) > long_ago {
            self.long_payload_at = sample_pos;
            self.payload.events.clear();
            self.payload.events.shrink_to(KEPT_EVENTS);
            self.stream.shrink_shown(KEPT_EVENTS);
        }
        if frame.metadata.is_empty() {
            if self.overlay_behind {
                let shown = overlay_positions(self.stream.shown_objects());
                self.overlay_behind = !overlay::try_update_positions(shown);
            }
            return Ok(());
        }
        let overlay_active = overlay::is_active();
        for (index, meta) in frame.metadata.iter().enumerate() {
            // Cached whether or not anyone is listening: names are declared
            // sparsely, typically once at the start of a stream, so a Studio
            // attaching mid-playback would otherwise show an object list that
            // stays unnamed until the next declaration — which for most
            // content never comes.
            self.stream.note_object_metadata(meta);
            self.payload.refill(meta);
            if meta.events.len() > KEPT_EVENTS {
                self.long_payload_at = sample_pos;
            }
            let conf = &self.payload;
            if let Some(renderer) = renderer {
                if !made.contains(index) {
                    self.stream.plan_fixed(&frame.channel_labels, renderer);
                }
                self.stream.plan_object_frame(meta, conf);
            }
            self.stream.shown_timing = (meta.sample_pos, meta.ramp_duration);
            if !(want_osc || overlay_active) {
                // What was shown is stale from here: a client attaching
                // before the next payload is sent nothing of it.
                self.stream.forget_shown();
                self.overlay_behind = false;
                continue;
            }
            let coordinate_format = self.stream.osc_coordinate_format();
            let objects = self.stream.object_frame_metas(renderer, conf);
            if want_osc && let Some(osc) = osc.as_deref_mut() {
                // Object frames and timestamps carry the bridge's own sample
                // position, unchanged.
                osc.send_object_frame(
                    meta.sample_pos,
                    meta.ramp_duration,
                    coordinate_format,
                    objects,
                );
                let seconds = meta.sample_pos as f64 / sample_rate as f64;
                osc.send_timestamp(meta.sample_pos, seconds);
            }
            if overlay_active {
                self.overlay_behind = !overlay::try_update_positions(overlay_positions(objects));
            }
        }
        Ok(())
    }

    /// Offer the grid the stream's bridge hints to the renderer's control,
    /// once per change; a host off the audio thread takes it and rebuilds
    /// when the grid follows the bridge (`renderer::evaluation_grid`). A
    /// compare per frame; the offer itself never blocks and is made again
    /// on a later frame when the control was busy.
    fn offer_bridge_grid(&mut self, renderer: &SpatialRenderer) {
        if let Some(grid) = self.stream.declaration.grid
            && self.offered_grid != Some(grid)
            && renderer.renderer_control().offer_bridge_hint(grid)
        {
            self.offered_grid = Some(grid);
        }
    }

    /// Render `frame`, the block starting at `sample_pos`, after
    /// [`prepare`](Self::prepare).
    ///
    /// `objects` picks the path: the object frame's events, or channel
    /// content — planned by the channel render mode, with the objects the
    /// enabled stages synthesize from the bed. Usually whether the stream
    /// carries objects ([`StreamState::has_objects`]); a host that knows the
    /// frame is plain PCM whatever played before says so.
    ///
    /// The output is written into `donated` (a buffer of the host's, handed
    /// back in the [`FrameOutput`]). `meter` is metered when an OSC client
    /// or the overlay wants levels, and created if it does not exist yet.
    /// The meter bundle carries `output_stage` — the host's output-stage
    /// figures, all `None` in the embedded host — with this frame's timings
    /// (`decode_ms`, the render's) filled in here.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        frame: &RDecodedFrame,
        sample_pos: u64,
        objects: bool,
        renderer: &mut SpatialRenderer,
        mut osc: Option<&mut OscSender>,
        meter: &mut Option<AudioMeter>,
        mut donated: Vec<f32>,
        decode_ms: f32,
        output_stage: MeterTimings,
    ) -> Result<FrameRender> {
        let channel_count = frame.channel_count as usize;
        let sample_count = frame.sample_count as usize;
        let sample_rate = frame.sampling_frequency.max(1);
        let overlay_active = overlay::is_active();
        let control = renderer.renderer_control();

        let mut stage_counts = StageCounts::default();
        if objects {
            self.stream
                .publish_object_stream_processing(&control, &frame.channel_labels);
        } else {
            let labels: &[RChannelLabel] = &frame.channel_labels;
            // The plan depends only on the labels and a few live params, so the
            // planner reuses it until one of them actually changes — a steady
            // stream plans once instead of ~1200 times a second.
            let kind = self.stream.plan_bed(renderer, labels);
            if kind != BedPlanKind::Silence {
                self.unmapped_labels = false;
            }
            match kind {
                BedPlanKind::Events => {}
                BedPlanKind::HostPassthrough => {
                    return Ok(FrameRender {
                        output: FrameOutput::Passthrough { unused: donated },
                        render_ms: 0.0,
                        meter_bundle_sent: false,
                    });
                }
                BedPlanKind::Silence => {
                    if !std::mem::replace(&mut self.unmapped_labels, true) {
                        log::warn!(
                            "No channel render mapping for labels {labels:?} - outputting silence"
                        );
                    }
                    // As wide as the sink: what the renderer would have
                    // emitted (the binaural pair in headphone mode, not the
                    // speaker count).
                    let channels = renderer.output_channel_count();
                    donated.clear();
                    donated.resize(sample_count * channels, 0.0);
                    return Ok(FrameRender {
                        output: FrameOutput::Silence {
                            samples: donated,
                            channels,
                        },
                        render_ms: 0.0,
                        meter_bundle_sent: false,
                    });
                }
            }

            // Borrowed from the live topology rather than `speaker_layout()`,
            // which hands back a deep copy of the whole layout.
            let topology = control.active_topology();
            let output_layout = &topology.speaker_layout;
            // Synthesize objects from the bed (phantom extraction, then the
            // bed→height lift): planned here, so each gets its channel event;
            // their audio is appended to the bed PCM below.
            stage_counts = self.stream.sync_channel_objects(
                &control,
                labels,
                channel_count,
                output_layout,
                sample_rate,
            );

            // The virtual bed and the synthesized objects: shown, they appear
            // in Studio's 3D view and object list; omitted, they are rendered
            // but never seen.
            let want_osc = osc.as_deref().is_some_and(OscSender::has_osc_clients);
            if want_osc || overlay_active {
                let shown = self
                    .stream
                    .bed_frame_metas(renderer, &control, labels, &topology);
                if !shown.is_empty() {
                    if want_osc && let Some(osc) = osc.as_deref_mut() {
                        osc.send_object_frame(sample_pos, 0, 0, &shown);
                    }
                    if overlay_active {
                        self.overlay_behind = false;
                        overlay::update_positions(overlay_positions(&shown));
                    }
                }
            }
        }

        // The decoded PCM as f32, with the DRC gain ramp and the dialogue
        // level applied; then the two upmix stages now that the bed PCM
        // exists. The phantom pre-stage subtracts correlated content from the
        // bed *in place* and appends its planar objects; the height lift runs
        // on the reduced bed and appends its own. The renderer sees one
        // extended interleaved buffer (bed | phantom objects | height
        // objects). Both cost nothing when inactive, and on the object path.
        self.stream.fill_pcm_f32(&mut self.pcm_f32, frame, &control);
        let (render_pcm, render_channels) = self.stream.channel_objects.process_and_extend(
            &mut self.pcm_f32,
            channel_count,
            sample_count,
            sample_rate,
            stage_counts,
        );

        // VU metering: the render input (fixed channels and objects, the
        // extended width) before the render, the speakers after. For OSC
        // metering clients and the overlay, whose object circles follow the
        // levels — which it needs with no OSC client connected, hence a meter
        // created here when the host has none.
        let want_meter_osc = osc.as_deref().is_some_and(OscSender::has_metering_clients);
        let want_metering = want_meter_osc || overlay_active;
        if want_metering && meter.is_none() {
            *meter = Some(AudioMeter::new_with_rate_atomic(
                renderer.num_speakers(),
                control.meter_rate_atomic(),
            ));
        }
        if want_metering && let Some(meter) = meter.as_mut() {
            meter_render_input(meter, render_pcm, render_channels);
        }

        // An object frame's events, or a channel frame's (the bed plan's and
        // the synthesized objects').
        let events = if objects {
            &self.stream.frame_events
        } else {
            &self.stream.bed_events
        };
        let render_started = std::time::Instant::now();
        let mut rendered =
            renderer.render_frame(render_pcm, render_channels, events, donated, want_metering)?;
        let render_ms = render_started.elapsed().as_secs_f32() * 1000.0;
        // Emptied, so the next object frame's events land in the same
        // allocation.
        self.stream.frame_events.clear();
        let frame_ms = sample_count as f32 / sample_rate as f32 * 1000.0;
        let render_smoothed_ms = self.render_duty.update(render_ms, frame_ms);

        // "Mute static objects" changes with the render, not with the
        // payloads: a hold running out, or the switch turned, between two of
        // them is shown from the block it takes effect in. Only the slots
        // that changed are sent (the sender's deltas); the frame carries the
        // last payload's timing and ramp, so if it supersedes that payload's
        // frame before it is sent, the move keeps its ramp.
        if objects
            && let Some(osc) = osc.as_deref_mut()
            && osc.has_osc_clients()
            && self.stream.refresh_still(renderer)
        {
            let (shown_at, ramp_duration) = self.stream.shown_timing;
            osc.send_object_frame(
                shown_at,
                ramp_duration,
                self.stream.osc_coordinate_format(),
                self.stream.shown_objects(),
            );
        }

        // The width of what was rendered, never a fresh
        // `output_channel_count()`: that re-reads the live output mode, which
        // the OSC listener flips on its own thread. A switch to speakers
        // landing between the render and that read used to publish 12
        // channels for 2-channel binaural samples, and the embedded host
        // copied `n_frames * 12` floats out of a buffer holding a sixth of
        // that — heap read past the end, played as PCM.
        let channels = rendered.n_channels;

        let mut meter_bundle_sent = false;
        if want_metering
            && let Some(meter) = meter.as_mut()
            && meter_render_output(meter, renderer, &rendered, &mut self.meter_snapshot)
        {
            if overlay_active {
                self.overlay_levels.clear();
                self.overlay_levels.extend(
                    self.meter_snapshot
                        .object_levels
                        .iter()
                        .map(|&(id, _peak, rms)| (id, rms as f64)),
                );
                overlay::update_levels(&self.overlay_levels);
            }
            if want_meter_osc && let Some(osc) = osc {
                let timings = MeterTimings {
                    decode_time_ms: Some(decode_ms),
                    crossover_time_ms: Some(rendered.crossover_time_ms),
                    render_time_ms: Some(render_smoothed_ms),
                    frame_duration_ms: Some(frame_ms),
                    drc_gain: Some(self.stream.drc.gain),
                    ..output_stage
                };
                osc.send_meter_bundle(&mut self.meter_snapshot, &mut rendered, timings);
                meter_bundle_sent = true;
            }
        }

        // The embedded host hands (n_frames, n_channels) over FFI, and its
        // host sizes its copy from them — so a violation here is not a wrong
        // number, it is a read past the end of this buffer. Free in release.
        debug_assert_eq!(
            rendered.samples.len(),
            sample_count * channels,
            "rendered samples must be n_frames * n_channels"
        );
        // The metering lists go back to the renderer, which refills them on
        // the next metered frame: no per-frame allocation on the render path.
        let samples = renderer.recycle_frame(rendered);
        Ok(FrameRender {
            output: FrameOutput::Rendered { samples, channels },
            render_ms,
            meter_bundle_sent,
        })
    }
}

/// Map the per-frame object metas to overlay positions `(id, x, y, z)`. The id
/// is the object's frame index, matching the `/omniphony/object/{id}` OSC id, so
/// the overlay keys colours and motion trails exactly as Studio did. Polar
/// objects carry no front-view cartesian position, so they sit at the origin —
/// identical to the previous Studio→Lua path, which zeroed non-cartesian
/// positions before sending them to the overlay.
fn overlay_positions(
    objects: &[ObjectMeta],
) -> impl Iterator<Item = (u32, f64, f64, f64, &ObjectName)> {
    objects.iter().enumerate().map(|(idx, o)| {
        let (x, y, z) = if o.coord_mode.eq_ignore_ascii_case("cartesian") {
            (o.x as f64, o.y as f64, o.z as f64)
        } else {
            (0.0, 0.0, 0.0)
        };
        (idx as u32, x, y, z, &o.name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renderer_build::{HostBuildOptions, build_spatial_renderer};
    use abi_stable::std_types::{ROption, RVec};
    use bridge_api::{REvent, RMetadataFrame, RObjectChannel};
    use renderer::live_params::ChannelRenderMode;
    use renderer::speaker_layout::SpeakerLayout;

    const SAMPLES: usize = 256;

    /// The pipeline writes the process-global overlay (object positions,
    /// levels) whenever an overlay session is active, which one of the
    /// overlay's own tests may have just armed: hold the overlay's test lock,
    /// or those tests read positions this one wrote.
    fn overlay_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::overlay::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn renderer() -> SpatialRenderer {
        build_spatial_renderer(
            &HostBuildOptions::default(),
            SpeakerLayout::preset("7.1.4").expect("preset layout"),
            48_000,
            bridge_api::RVbapCartesianDefaults {
                x_size: 9,
                y_size: 9,
                z_size: 5,
                z_neg_size: 0,
                allow_negative_z: true,
            },
            bridge_api::RVbapTableMode::Cartesian,
            None,
        )
        .expect("renderer")
    }

    /// A frame of `labels`, each channel at the level `levels` gives it.
    fn frame(labels: &[RChannelLabel], levels: &[i32]) -> RDecodedFrame {
        RDecodedFrame {
            sampling_frequency: 48_000,
            sample_count: SAMPLES as u32,
            channel_count: labels.len() as u32,
            pcm: (0..SAMPLES).flat_map(|_| levels.iter().copied()).collect(),
            channel_labels: labels.iter().copied().collect(),
            metadata: RVec::new(),
            drc_gain: 1.0,
            drc_ramp_duration: 0,
            dialogue_level: ROption::RNone,
            is_new_segment: false,
        }
    }

    /// What a payload of any number of objects took is kept while there are
    /// others, whatever is stated between two of them, and given back once
    /// there has been none for a while.
    #[test]
    fn long_payloads_keep_their_memory_until_there_are_no_more() {
        let _drawn = overlay::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        overlay::build_ass(640, 360);
        let mut pipeline = FramePipeline::new(RCoordinateFormat::Cartesian);
        let mut prepare = |second: u64, objects: u32| {
            let ids: Vec<_> = (0..objects).map(|id| (id, id)).collect();
            let places: Vec<_> = (0..objects).map(|id| (id, 0.5)).collect();
            let frame = declared(&ids, &places);
            pipeline
                .prepare(&frame, second * 48_000, None, None)
                .unwrap();
            let room = pipeline.payload.events.capacity();
            (room, pipeline.stream.shown_room())
        };
        for second in 0..40 {
            let objects = if second % 5 == 0 { 1000 } else { 3 };
            let (room, shown) = prepare(second, objects);
            assert!(room >= 1000 && shown >= 1000, "{room}, {shown}, {second} s");
        }
        for second in 40..50 {
            prepare(second, 3);
        }
        let (room, shown) = prepare(50, 3);
        assert!(
            room <= KEPT_EVENTS && shown <= KEPT_EVENTS,
            "{room}, {shown}"
        );
    }

    /// The level one segment stated stands over the next, which states none,
    /// unless a level is assumed of such a segment; the state says which the
    /// gain goes by, and is as it always was with the option off.
    #[test]
    fn an_assumed_level_follows_a_segment_that_stated_one() {
        let _overlay = overlay_lock();
        let mut renderer = renderer();
        let control = renderer.renderer_control();
        control.live.write().options.use_loudness = true;
        let mut pipeline = FramePipeline::new(RCoordinateFormat::Cartesian);
        let mut state_after = |new_segment: bool, level: Option<i8>| {
            if new_segment {
                pipeline.stream.reset_segment(None);
            }
            let mut frame = frame(&[RChannelLabel::L], &[0]);
            frame.dialogue_level = level.into();
            pipeline
                .prepare(&frame, 0, Some(&mut renderer), None)
                .unwrap();
            let live = control.live.read();
            let json = runtime_control::snapshot::build_loudness_state_json(&live);
            serde_json::from_str::<serde_json::Value>(&json).unwrap()
        };
        let stated = serde_json::json!({
            "enabled": true, "source": -21, "gain": 10f32.powf(-10.0 / 20.0)
        });
        assert_eq!(state_after(true, Some(-21)), stated);
        assert_eq!(state_after(true, None), stated);

        control.live.write().options.assume_dialogue_level = true;
        let assumed = serde_json::json!({
            "enabled": true, "source": null, "assumed": -27.0,
            "gain": 10f32.powf(-4.0 / 20.0)
        });
        assert_eq!(state_after(false, None), assumed);
        // A level that comes later in the segment wins, and lasts as long.
        assert_eq!(state_after(false, Some(-21)), stated);
        assert_eq!(state_after(false, None), stated);
        assert_eq!(state_after(true, None), assumed);
    }

    /// The grid a stream's bridge hints is offered to the renderer once per
    /// change, with the frame its declaration came with; content no bridge
    /// declared keeps the one in force.
    #[test]
    fn a_streams_grid_hint_is_offered_once_per_change() {
        use renderer::evaluation_grid::EvaluationGrid;
        let mut renderer = renderer();
        let control = renderer.renderer_control();
        let mut pipeline = FramePipeline::new(RCoordinateFormat::Cartesian);
        let frame = frame(&[RChannelLabel::L, RChannelLabel::R], &[1000, 1000]);
        let other = EvaluationGrid::from_hint(
            bridge_api::RVbapCartesianDefaults {
                x_size: 20,
                y_size: 20,
                z_size: 8,
                z_neg_size: 0,
                allow_negative_z: false,
            },
            bridge_api::RVbapTableMode::Polar,
        );
        let offers = control.bridge_grids_offered();

        // No declaration yet, then the stream's: offered once.
        pipeline
            .prepare(&frame, 0, Some(&mut renderer), None)
            .unwrap();
        assert_eq!(control.bridge_grids_offered(), offers);
        pipeline.stream.declaration.grid = Some(renderer::evaluation_grid::BridgeHint {
            grid: other,
            bridge: 1,
        });
        for _ in 0..3 {
            pipeline
                .prepare(&frame, 0, Some(&mut renderer), None)
                .unwrap();
        }
        assert_eq!(control.bridge_grids_offered(), offers + 1);
        assert!(control.bridge_grid_pending());

        // Undeclared content (live PCM) keeps it.
        pipeline.stream.declaration.grid = None;
        pipeline
            .prepare(&frame, 0, Some(&mut renderer), None)
            .unwrap();
        assert_eq!(control.bridge_grids_offered(), offers + 1);
    }

    /// Energy of output channel `channel` in an interleaved block.
    fn energy(samples: &[f32], channels: usize, channel: usize) -> f32 {
        samples
            .iter()
            .skip(channel)
            .step_by(channels)
            .map(|s| s * s)
            .sum()
    }

    fn render(
        pipeline: &mut FramePipeline,
        renderer: &mut SpatialRenderer,
        frame: &RDecodedFrame,
        objects: bool,
    ) -> FrameRender {
        pipeline
            .render(
                frame,
                0,
                objects,
                renderer,
                None,
                &mut None,
                Vec::new(),
                0.0,
                MeterTimings::default(),
            )
            .expect("render")
    }

    /// An object frame: `prepare` plans its metadata, and the object path
    /// renders it where it says — then leaves no event behind for the next
    /// frame. The same stream's plain PCM (a live input after a bitstream)
    /// takes the channel path whatever `has_objects` says.
    #[test]
    fn an_object_frame_is_planned_then_rendered_where_it_says() {
        let _overlay = overlay_lock();
        use RChannelLabel::{L, Object, R};
        let mut renderer = renderer();
        let mut pipeline = FramePipeline::new(RCoordinateFormat::Cartesian);
        let mut object_frame = frame(&[L, R, Object], &[0, 0, 1 << 22]);
        object_frame.metadata = RVec::from(vec![RMetadataFrame {
            events: RVec::from(vec![REvent {
                id: 0,
                sample_pos: 0,
                has_pos: true,
                // Front right, in the ADM's cartesian convention.
                pos: [1.0, 1.0, 0.0],
                gain_db: 0,
                size: [0.0; 3],
                ramp_duration: 0,
            }]),
            object_channels: RVec::from(vec![RObjectChannel { id: 0, channel: 2 }]),
            channel_gains: RVec::new(),
            name_updates: RVec::new(),
            sample_pos: 0,
            ramp_duration: 0,
        }]);

        pipeline
            .prepare(&object_frame, 0, Some(&mut renderer), None)
            .expect("prepare");
        assert!(pipeline.stream.has_objects);
        assert!(!pipeline.stream.frame_events.is_empty(), "nothing planned");

        let out = render(&mut pipeline, &mut renderer, &object_frame, true);
        let FrameOutput::Rendered { samples, channels } = out.output else {
            panic!("an object frame renders");
        };
        assert_eq!(channels, 12);
        assert_eq!(samples.len(), SAMPLES * channels);
        // 7.1.4 in render order: L, R, …
        let (left, right) = (energy(&samples, 12, 0), energy(&samples, 12, 1));
        assert!(
            right > 100.0 * left.max(1e-12),
            "the object is front right: L {left} R {right}"
        );
        assert!(pipeline.stream.frame_events.is_empty(), "events left over");

        // Plain PCM of the same stream: the bed plan, not the object path.
        let pcm = frame(&[L, R], &[1 << 22, 0]);
        pipeline
            .prepare(&pcm, SAMPLES as u64, Some(&mut renderer), None)
            .expect("prepare");
        let out = render(&mut pipeline, &mut renderer, &pcm, false);
        let FrameOutput::Rendered { samples, channels } = out.output else {
            panic!("channel content renders");
        };
        let (left, right) = (energy(&samples, channels, 0), energy(&samples, channels, 1));
        assert!(left > 100.0 * right.max(1e-12), "L {left} R {right}");
    }

    /// An object frame of objects 20 and 21 on channels 0 and 1 (in that
    /// declaration whatever the payload's order), 20 at `x`, 21 at rest.
    fn two_objects(x: f64, payload_order: [u32; 2]) -> RDecodedFrame {
        let mut object_frame = frame(
            &[RChannelLabel::Object, RChannelLabel::Object],
            &[1 << 22, 1 << 22],
        );
        let event = |id: u32| REvent {
            id,
            sample_pos: 0,
            has_pos: true,
            pos: if id == 20 {
                [x, 1.0, 0.0]
            } else {
                [0.0, -1.0, 0.0]
            },
            gain_db: 0,
            size: [0.0; 3],
            ramp_duration: 0,
        };
        object_frame.metadata = RVec::from(vec![RMetadataFrame {
            events: RVec::from(payload_order.map(event).to_vec()),
            object_channels: RVec::from(vec![
                RObjectChannel { id: 20, channel: 0 },
                RObjectChannel { id: 21, channel: 1 },
            ]),
            channel_gains: RVec::new(),
            name_updates: RVec::new(),
            sample_pos: 0,
            ramp_duration: 0,
        }]);
        object_frame
    }

    /// "Mute static objects" as shown: each object by the channel its
    /// declaration routes it to, whatever its place in the payload, and
    /// brought up to date between payloads — a hold running out, the switch
    /// turned off.
    #[test]
    fn still_objects_are_shown_by_their_channel_and_between_payloads() {
        let _overlay = overlay_lock();
        let mut renderer = renderer();
        renderer.renderer_control().live.write().static_objects =
            renderer::live_params::StaticObjectMute::new(true, 0.04);
        let mut pipeline = FramePipeline::new(RCoordinateFormat::Cartesian);
        let frame_at =
            |pipeline: &mut FramePipeline, renderer: &mut SpatialRenderer, f: &RDecodedFrame| {
                pipeline
                    .prepare(f, 0, Some(renderer), None)
                    .expect("prepare");
                render(pipeline, renderer, f, true);
            };
        for step in 0..4 {
            frame_at(
                &mut pipeline,
                &mut renderer,
                &two_objects(-0.5 + 0.2 * f64::from(step), [20, 21]),
            );
        }
        // Shown once in the declaration's order (whether `prepare` showed
        // them depends on the overlay, which other tests drive and which
        // counts as watched for the first second of the process), then a
        // payload in the other order.
        let conf = Configuration::from(&two_objects(0.1, [20, 21]).metadata[0]);
        pipeline.stream.object_frame_metas(Some(&renderer), &conf);
        let conf = Configuration::from(&two_objects(0.1, [21, 20]).metadata[0]);
        let shown = pipeline.stream.object_frame_metas(Some(&renderer), &conf);
        let still = |shown: &[ObjectMeta], name: &str| {
            shown
                .iter()
                .find(|o| o.name == name)
                .map(|o| o.still)
                .expect(name)
        };
        assert_eq!(
            shown[0].name, "Obj_20",
            "each object keeps its place, whatever the payload's order"
        );
        assert!(still(shown, "Obj_21"), "at rest on channel 1");
        assert!(!still(shown, "Obj_20"), "moving on channel 0");

        // No payload for longer than the hold: Obj_20 is shown at rest.
        let empty = frame(
            &[RChannelLabel::Object, RChannelLabel::Object],
            &[1 << 22, 1 << 22],
        );
        let mut changes = 0;
        for _ in 0..20 {
            frame_at(&mut pipeline, &mut renderer, &empty);
            changes += usize::from(pipeline.stream.refresh_still(&renderer));
        }
        assert_eq!(changes, 1, "one change, published once");
        assert!(still(pipeline.stream.shown_objects(), "Obj_20"));

        renderer.renderer_control().live.write().static_objects =
            renderer::live_params::StaticObjectMute::new(false, 0.04);
        frame_at(&mut pipeline, &mut renderer, &empty);
        assert!(pipeline.stream.refresh_still(&renderer), "turned off");
        assert!(pipeline.stream.shown_objects().iter().all(|o| !o.still));
    }

    /// An object frame with the declaration `channels` (id, channel) and an
    /// event for each of `placed` (id, x).
    fn declared(channels: &[(u32, u32)], placed: &[(u32, f64)]) -> RDecodedFrame {
        let mut object_frame = frame(
            &[RChannelLabel::Object, RChannelLabel::Object],
            &[1 << 22, 1 << 22],
        );
        object_frame.metadata = RVec::from(vec![RMetadataFrame {
            events: RVec::from(
                placed
                    .iter()
                    .map(|&(id, x)| REvent {
                        id,
                        sample_pos: 0,
                        has_pos: true,
                        pos: [x, 1.0, 0.0],
                        gain_db: 0,
                        size: [0.0; 3],
                        ramp_duration: 0,
                    })
                    .collect::<Vec<_>>(),
            ),
            object_channels: RVec::from(
                channels
                    .iter()
                    .map(|&(id, channel)| RObjectChannel { id, channel })
                    .collect::<Vec<_>>(),
            ),
            channel_gains: RVec::new(),
            name_updates: RVec::new(),
            sample_pos: 4096,
            ramp_duration: 960,
        }]);
        object_frame
    }

    /// A declaration that hands channels to other objects hands them over
    /// with no motion, even to an object the payload does not place; a
    /// sparse payload keeps the declared objects it leaves out in view; a
    /// payload's timing is what its flags are refreshed with.
    #[test]
    fn a_declaration_hands_channels_over_and_sparse_payloads_keep_objects() {
        let _overlay = overlay_lock();
        let mut renderer = renderer();
        renderer.renderer_control().live.write().static_objects =
            renderer::live_params::StaticObjectMute::new(true, 1.0);
        let mut pipeline = FramePipeline::new(RCoordinateFormat::Cartesian);
        let step =
            |pipeline: &mut FramePipeline, renderer: &mut SpatialRenderer, f: &RDecodedFrame| {
                pipeline
                    .prepare(f, 0, Some(renderer), None)
                    .expect("prepare");
                render(pipeline, renderer, f, true);
            };
        let at_rest = [(20, 0), (21, 1)];
        step(
            &mut pipeline,
            &mut renderer,
            &declared(&at_rest, &[(20, -0.5), (21, 0.5)]),
        );
        step(
            &mut pipeline,
            &mut renderer,
            &declared(&at_rest, &[(20, 0.0), (21, 0.5)]),
        );
        assert!(!renderer.channel_muted_as_static(0), "20 moves, a 1 s hold");
        assert_eq!(pipeline.stream.shown_timing, (4096, 960));

        // 21 takes channel 0 and is not placed: it inherits nothing.
        step(
            &mut pipeline,
            &mut renderer,
            &declared(&[(20, 1), (21, 0)], &[(20, 0.0)]),
        );
        assert!(renderer.channel_muted_as_static(0), "21 is at rest");

        // Shown in full once (whether `prepare` showed them depends on the
        // overlay, which other tests drive), then a sparse payload.
        let full = declared(&[(20, 1), (21, 0)], &[(20, 0.0), (21, 0.5)]);
        let _ = pipeline
            .stream
            .object_frame_metas(Some(&renderer), &Configuration::from(&full.metadata[0]));
        let conf = Configuration::from(&declared(&[(20, 1), (21, 0)], &[(21, 0.5)]).metadata[0]);
        let shown = pipeline.stream.object_frame_metas(Some(&renderer), &conf);
        let names: Vec<&str> = shown.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, ["Obj_20", "Obj_21"], "20 kept, in its place");

        // A name update for 21 in a payload that places only 20.
        let mut renamed = declared(&[(20, 1), (21, 0)], &[(20, 0.0)]);
        renamed.metadata[0].name_updates = RVec::from(vec![bridge_api::RNameUpdate {
            id: 21,
            name: "Dialogue".into(),
        }]);
        pipeline.stream.note_object_metadata(&renamed.metadata[0]);
        let conf = Configuration::from(&renamed.metadata[0]);
        let shown = pipeline.stream.object_frame_metas(Some(&renderer), &conf);
        let names: Vec<&str> = shown.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, ["Obj_20", "Dialogue"], "renamed though not placed");

        let conf = Configuration::from(&declared(&[(21, 0)], &[(21, 0.5)]).metadata[0]);
        pipeline
            .stream
            .note_object_metadata(&declared(&[(21, 0)], &[]).metadata[0]);
        let shown = pipeline.stream.object_frame_metas(Some(&renderer), &conf);
        let names: Vec<&str> = shown.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, ["Dialogue"], "20 no longer declared");
    }

    /// Objects that move while the overlay is being drawn reach it on the
    /// next frame, one without a payload included.
    #[test]
    fn a_position_the_overlay_missed_is_given_again() {
        let _overlay = overlay_lock();
        let mut renderer = renderer();
        let mut pipeline = FramePipeline::new(RCoordinateFormat::Cartesian);
        overlay::set_enabled(true);
        let both = [(20, 0), (21, 1)];
        // Drawn, as a player does: the overlay is only fed while it is.
        overlay::build_ass(640, 360);
        let first = declared(&both, &[(20, 0.0), (21, -0.5)]);
        pipeline
            .prepare(&first, 0, Some(&mut renderer), None)
            .expect("prepare");
        assert_eq!(overlay::positions()[1].1, -0.5);
        let moved = declared(&both, &[(21, 0.5)]);
        overlay::while_drawing(|| {
            pipeline
                .prepare(&moved, 0, Some(&mut renderer), None)
                .expect("prepare");
        });
        assert_eq!(overlay::positions()[1].1, -0.5, "missed, not waited for");
        let mut empty = moved;
        empty.metadata.clear();
        pipeline
            .prepare(&empty, 0, Some(&mut renderer), None)
            .expect("prepare");
        assert_eq!(overlay::positions()[1].1, 0.5);
        overlay::clear();
    }

    /// The fixed channels shown with the objects are kept while their plan
    /// is, and drawn again when it changes.
    #[test]
    fn fixed_channels_shown_follow_their_plan() {
        let _overlay = overlay_lock();
        let mut renderer = renderer();
        let mut pipeline = FramePipeline::new(RCoordinateFormat::Cartesian);
        let mut object_frame = declared(&[(20, 4)], &[(20, 0.0)]);
        let labels = [
            RChannelLabel::L,
            RChannelLabel::R,
            RChannelLabel::Ls,
            RChannelLabel::Rs,
            RChannelLabel::Object,
        ];
        object_frame.channel_labels = labels.iter().copied().collect();
        object_frame.channel_count = labels.len() as u32;
        object_frame.pcm = vec![0; SAMPLES * labels.len()].into();
        let conf = Configuration::from(&object_frame.metadata[0]);
        let mut shown = |renderer: &mut SpatialRenderer| {
            pipeline
                .prepare(&object_frame, 0, Some(renderer), None)
                .expect("prepare");
            let shown = pipeline.stream.object_frame_metas(Some(renderer), &conf);
            let names: Vec<_> = shown.iter().map(|o| o.name.clone()).collect();
            assert_eq!(names.len(), 5, "{names:?}");
            assert_eq!(names[4], "Obj_20");
            [shown[2].x, shown[2].y, shown[2].z]
        };
        let side = shown(&mut renderer);
        assert_eq!(shown(&mut renderer), side);
        renderer
            .renderer_control()
            .live
            .write()
            .options
            .surround_placement = renderer::live_params::SurroundPlacement::Back;
        assert_ne!(shown(&mut renderer), side, "the surround moved back");
    }

    /// A channel a declaration drops keeps nothing of its object: one that
    /// comes back on it, somewhere else, is placed, not moving.
    #[test]
    fn a_dropped_channel_keeps_no_motion() {
        let _overlay = overlay_lock();
        let mut renderer = renderer();
        renderer.renderer_control().live.write().static_objects =
            renderer::live_params::StaticObjectMute::new(true, 1.0);
        let mut pipeline = FramePipeline::new(RCoordinateFormat::Cartesian);
        let step =
            |pipeline: &mut FramePipeline, renderer: &mut SpatialRenderer, f: &RDecodedFrame| {
                pipeline
                    .prepare(f, 0, Some(renderer), None)
                    .expect("prepare");
                render(pipeline, renderer, f, true);
            };
        let both = [(20, 0), (21, 1)];
        step(
            &mut pipeline,
            &mut renderer,
            &declared(&both, &[(20, 0.0), (21, -0.5)]),
        );
        step(
            &mut pipeline,
            &mut renderer,
            &declared(&both, &[(20, 0.0), (21, 0.5)]),
        );
        assert!(!renderer.channel_muted_as_static(1), "21 moves, a 1 s hold");

        // 21 leaves, then comes back on channel 1 somewhere else.
        step(
            &mut pipeline,
            &mut renderer,
            &declared(&[(20, 0)], &[(20, 0.0)]),
        );
        step(
            &mut pipeline,
            &mut renderer,
            &declared(&both, &[(20, 0.0), (21, -0.9)]),
        );
        assert!(
            renderer.channel_muted_as_static(1),
            "placed anew: no hold, no move from where it was"
        );
    }

    /// "Mute static objects" as shown for fixed channels and synthesized
    /// objects: every bed slot of a channel stream, and the objects the
    /// stages synthesize from it (which never move), are shown muted while
    /// the switch is on, each synthesized one by its own channel; the fixed
    /// prefix of an object stream likewise, its objects by their channels.
    #[test]
    fn fixed_channels_and_synthesized_objects_are_shown_still_while_on() {
        let _overlay = overlay_lock();
        use RChannelLabel::{C, L, LFE, Ls, Object, R, Rs};
        let mut renderer = renderer();
        let control = renderer.renderer_control();
        {
            let mut live = control.live.write();
            live.options.synthetic_objects_enabled = true;
            live.options.object_generator_id = "copy_up".to_string();
            live.static_objects = renderer::live_params::StaticObjectMute::new(true, 0.04);
        }
        let mut pipeline = FramePipeline::new(RCoordinateFormat::Cartesian);
        let labels = [L, R, C, LFE, Ls, Rs];
        let bed = frame(&labels, &[1 << 20; 6]);
        let step = |pipeline: &mut FramePipeline, renderer: &mut SpatialRenderer| {
            pipeline
                .prepare(&bed, 0, Some(renderer), None)
                .expect("prepare");
            render(pipeline, renderer, &bed, false);
        };
        for _ in 0..3 {
            step(&mut pipeline, &mut renderer);
        }
        let topology = control.active_topology();
        let shown = pipeline
            .stream
            .bed_frame_metas(&renderer, &control, &labels, &topology);
        let synthesized: Vec<&ObjectMeta> = shown.iter().filter(|o| !o.fixed).collect();
        assert!(!synthesized.is_empty(), "the generator synthesized objects");
        assert!(
            shown.iter().filter(|o| o.fixed).count() >= 5,
            "the bed is shown"
        );
        assert!(shown.iter().all(|o| o.still), "all at rest");
        for index in 0..synthesized.len() {
            assert!(
                renderer.channel_muted_as_static(labels.len() + index),
                "synthesized object {index} by its own channel"
            );
        }

        control.live.write().static_objects =
            renderer::live_params::StaticObjectMute::new(false, 0.04);
        step(&mut pipeline, &mut renderer);
        let shown = pipeline
            .stream
            .bed_frame_metas(&renderer, &control, &labels, &topology);
        assert!(
            shown.iter().all(|o| !o.still),
            "off: nothing is shown muted"
        );

        // An object stream with a fixed prefix: the prefix is still, the
        // objects follow their channels.
        control.live.write().static_objects =
            renderer::live_params::StaticObjectMute::new(true, 1.0);
        let mut pipeline = FramePipeline::new(RCoordinateFormat::Cartesian);
        let prefixed = |x: f64| {
            let mut f = frame(&[L, R, Object, Object], &[1 << 20; 4]);
            f.metadata = RVec::from(vec![RMetadataFrame {
                events: RVec::from(
                    [(20, x), (21, 0.5)]
                        .map(|(id, x)| REvent {
                            id,
                            sample_pos: 0,
                            has_pos: true,
                            pos: [x, 1.0, 0.0],
                            gain_db: 0,
                            size: [0.0; 3],
                            ramp_duration: 0,
                        })
                        .to_vec(),
                ),
                object_channels: RVec::from(vec![
                    RObjectChannel { id: 20, channel: 2 },
                    RObjectChannel { id: 21, channel: 3 },
                ]),
                channel_gains: RVec::new(),
                name_updates: RVec::new(),
                sample_pos: 0,
                ramp_duration: 0,
            }]);
            f
        };
        for x in [-0.5, 0.0] {
            let f = prefixed(x);
            pipeline
                .prepare(&f, 0, Some(&mut renderer), None)
                .expect("prepare");
            render(&mut pipeline, &mut renderer, &f, true);
        }
        let last = prefixed(0.0);
        let shown = pipeline
            .stream
            .object_frame_metas(Some(&renderer), &Configuration::from(&last.metadata[0]));
        let fixed: Vec<&ObjectMeta> = shown.iter().filter(|o| o.fixed).collect();
        assert_eq!(fixed.len(), 2, "the L/R prefix");
        assert!(fixed.iter().all(|o| o.still), "the prefix is still");
        let still = |name: &str| shown.iter().find(|o| o.name == name).expect(name).still;
        assert!(!still("Obj_20"), "20 moves on channel 2");
        assert!(still("Obj_21"), "21 rests on channel 3");
    }

    /// The `host` channel render mode renders nothing: the decoded channels
    /// are the host's, and its buffer comes back untouched.
    #[test]
    fn the_host_channel_mode_hands_the_channels_back() {
        let _overlay = overlay_lock();
        use RChannelLabel::{L, R};
        let mut renderer = renderer();
        renderer.renderer_control().live.write().channel_render_mode = ChannelRenderMode::Host;
        let mut pipeline = FramePipeline::new(RCoordinateFormat::Cartesian);
        let pcm = frame(&[L, R], &[1 << 22, 0]);
        let donated = Vec::with_capacity(4096);
        let out = pipeline
            .render(
                &pcm,
                0,
                false,
                &mut renderer,
                None,
                &mut None,
                donated,
                0.0,
                MeterTimings::default(),
            )
            .expect("render");
        let FrameOutput::Passthrough { unused } = out.output else {
            panic!("the host mode renders nothing");
        };
        assert_eq!(unused.capacity(), 4096, "the host's buffer comes back");
        assert_eq!(out.render_ms, 0.0);
    }
}
