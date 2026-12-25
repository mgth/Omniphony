//! Guards for the mix. Bit identity first: `mix_channels` and the bus it mixes
//! on, against the sample-major mix they replaced — every source added sample
//! by sample, band by band, densely over all speakers, straight into the
//! interleaved output, a gain lookup per sample for a moving object in
//! `RampMode::Sample` — which is kept here as the reference. Then the one place
//! the mix departs from it: the stride between the gain lookups of a moving
//! object in `RampMode::Sample`, measured against that same reference.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use super::*;
use crate::crossover::SmallBands;
use crate::ramp_strategy::{ChannelRampState, PositionRampStrategy, RampRenderParams};
use crate::render_backend::PreparedRenderEngine;
use crate::spatial_renderer::schedule;
use crate::spatial_renderer::tests::{
    FLAKY_BUILDS, FLAKY_WAITING, FLAKY_WAITS, FlakyFactory, build_table_renderer, noise_block,
};
use crate::spatial_renderer::{SpatialChannelEvent, SpatialRenderer};

/// The reference keeps a source's gains as the mix it stands for did: one
/// vector per band, each one gain per speaker.
type Gains = Vec<f32>;

fn zeroed(speakers: usize) -> Gains {
    vec![0.0; speakers]
}

/// The stage's band gains as the reference's vectors.
fn band_sets(gains: &BandGains) -> Vec<Gains> {
    gains.bands().map(<[f32]>::to_vec).collect()
}

/// The reference's vectors as the stage's band gains.
fn flat(sets: &[Gains]) -> BandGains {
    let mut gains = BandGains::new();
    gains.shape(sets.len(), sets.first().map_or(0, Vec::len));
    for (band, set) in gains.bands_mut().zip(sets) {
        band.copy_from_slice(set);
    }
    gains
}

/// Everything the mix keeps per channel, for the reference: it runs against
/// the same stage as `mix_channels` (bands, table, crossover bank) but on its
/// own copy of the channel history.
#[derive(Default)]
struct ReferenceState {
    channel_states: Vec<ChannelState>,
    filter_states: Vec<Option<CrossoverStates>>,
    bed_delays: Vec<Option<IntegerDelay>>,
    interp_end: Vec<Gains>,
}

fn reference_accumulate_band(out_frame: &mut [f32], gains: &[f32], sample: f32) {
    for (out, &gain) in out_frame.iter_mut().zip(gains.iter()) {
        *out += sample * gain;
    }
}

/// What the meters are handed for one channel: the band gains of the block's
/// last sample, and each band's Σs² over the block (objects only).
type ReferenceMeters = (usize, Vec<Gains>, Vec<f64>);

/// The sample-major mix. `output` must come in zeroed. Returns, per channel,
/// what the meters are handed.
fn reference_mix_channels(
    stage: &SpeakerRenderStage,
    state: &mut ReferenceState,
    frame: &SpeakerStageFrame<'_>,
    output: &mut [f32],
) -> Vec<ReferenceMeters> {
    let num_speakers = stage.num_speakers;
    let sample_length = frame.sample_length;
    let input_channel_count = frame.input_channel_count;
    let input_pcm = frame.input_pcm;
    let mut last_gains = Vec::new();

    for ch in 0..input_channel_count {
        let obj_gain = match frame.object_params.get(ch) {
            Some(o) if o.muted => 0.0,
            _ => 1.0,
        };
        let channel = SpatialRenderer::state_mut(&mut state.channel_states, ch);
        let gain_linear = crate::spatial_renderer::gain_db_to_linear(channel.gain_db);
        let ramp_samples = stage.sample_rate as f32 * GAIN_SLEW_SECS;
        let (gain_start, gain_step) =
            channel.slew_gain(gain_linear * obj_gain, sample_length, ramp_samples);
        let input_at = |sample_idx: usize| {
            input_pcm[sample_idx * input_channel_count + ch]
                * (gain_start + gain_step * sample_idx as f32)
        };

        if let Some(ChannelRoute::Direct(label)) = frame.channel_routing.get(ch) {
            let Some(&speaker_idx) = frame.label_to_speaker.get(label) else {
                continue;
            };
            let mut routing = vec![0.0f32; num_speakers];
            routing[speaker_idx] = 1.0;
            let latency = stage
                .crossover_filter_bank
                .as_ref()
                .map_or(0, |b| b.latency_samples());
            if state.bed_delays.len() <= ch {
                state.bed_delays.resize_with(ch + 1, || None);
            }
            let mut delay = if latency > 0 {
                let slot = &mut state.bed_delays[ch];
                if slot.as_ref().is_none_or(|d| d.delay() != latency) {
                    *slot = Some(IntegerDelay::new(latency));
                }
                slot.as_mut()
            } else {
                None
            };
            for sample_idx in 0..sample_length {
                let mut sample = input_at(sample_idx);
                if let Some(delay) = delay.as_mut() {
                    sample = delay.push(sample);
                }
                let out_base = sample_idx * num_speakers;
                for (speaker_idx, &gain) in routing.iter().enumerate() {
                    output[out_base + speaker_idx] += sample * gain;
                }
            }
            let mut gains = zeroed(num_speakers);
            gains[..num_speakers].copy_from_slice(&routing);
            last_gains.push((ch, vec![gains], Vec::new()));
            continue;
        }

        if state.filter_states.len() <= ch {
            state.filter_states.resize_with(ch + 1, || None);
        }
        let bank = stage.crossover_filter_bank.as_ref();
        // The channel's own crossover state, with its own hop phase.
        let mut filter_states =
            bank.map(|fb| fb.ensure_channel_states(&mut state.filter_states[ch], ch));
        let mut split_at = |sample_idx: usize| match (bank, filter_states.as_mut()) {
            (Some(fb), Some(states)) => fb.process_sample(input_at(sample_idx), states),
            _ => SmallBands::single(input_at(sample_idx)),
        };
        // Per-band Σs² of the band samples, in sample order.
        let mut band_sq = vec![0.0f64; bank.map_or(1, |fb| fb.num_bands())];
        let mut mix_sample = |output: &mut [f32], sample_idx: usize, band_gains: &[Gains]| {
            let split = split_at(sample_idx);
            let out_base = sample_idx * num_speakers;
            let out_frame = &mut output[out_base..out_base + num_speakers];
            for (b, gains) in band_gains.iter().enumerate() {
                reference_accumulate_band(out_frame, gains, split.get(b));
            }
            for (b, sq) in band_sq.iter_mut().enumerate() {
                let s = split.get(b) as f64;
                *sq += s * s;
            }
        };

        let render_params = frame.ramp_context.render_params();
        // The reference reads the bands on working memory of its own.
        let mut band_scratches: Vec<_> = stage
            .render_bands
            .iter()
            .map(BandRenderer::new_scratch)
            .collect();
        let mut read = BandGains::new();
        let mut lookup = |position: [f64; 3], size: [f32; 3], out: &mut Vec<Gains>| {
            SpeakerRenderStage::fill_band_gains(
                &stage.unified_table,
                None,
                (&stage.render_bands, &mut band_scratches),
                render_params,
                position,
                size,
                &mut read,
            );
            *out = band_sets(&read);
        };
        let idle = RampProgress {
            completed_units: 0,
            total_units: 0,
        };
        let ramp = &mut channel.ramp;
        let schedule = &mut channel.schedule;
        // A move scheduled on block sample `s` starts there.
        let start_moves_on =
            |ramp: &mut ChannelRampState, schedule: &mut EventSchedule, s: usize| {
                schedule::start_due_moves(
                    ramp,
                    schedule,
                    frame.block_start + s as u64,
                    frame.ramp_strategy,
                    frame.ramp_context,
                )
            };
        let mut band_gains: Vec<Gains> = Vec::new();
        match frame.ramp_mode {
            RampMode::Off => {
                if sample_length > 0 {
                    start_moves_on(ramp, schedule, sample_length - 1);
                }
                ramp.remaining_ramp_units = None;
                ramp.start_position = ramp.target_position;
                ramp.current_position = ramp.target_position;
                ramp.start_size = ramp.target_size;
                ramp.current_size = ramp.target_size;
                ramp.output_position = ramp.target_position;
                lookup(ramp.output_position, ramp.current_size, &mut band_gains);
                for sample_idx in 0..sample_length {
                    mix_sample(output, sample_idx, &band_gains);
                }
                channel.last_block_gains = flat(&band_gains);
            }
            RampMode::Sample => {
                band_gains.resize(stage.render_bands.len(), zeroed(num_speakers));
                let mut last_pos = [f64::NAN; 3];
                let mut last_size = [f32::NAN; 3];
                for sample_idx in 0..sample_length {
                    start_moves_on(ramp, schedule, sample_idx);
                    let progress = ramp.current_progress().unwrap_or(idle);
                    frame
                        .ramp_strategy
                        .evaluate(ramp, progress, frame.ramp_context);
                    let position = ramp.output_position;
                    let size = ramp.current_size;
                    if position != last_pos || size != last_size {
                        lookup(position, size, &mut band_gains);
                        last_pos = position;
                        last_size = size;
                    }
                    mix_sample(output, sample_idx, &band_gains);
                    ramp.commit_output_position();
                    ramp.advance_ramp(1);
                }
                if sample_length > 0 {
                    channel.last_block_gains = flat(&band_gains);
                }
            }
            RampMode::Frame | RampMode::Interp => {
                if frame.ramp_mode == RampMode::Frame {
                    // The ramp's position on the block's last sample, walked
                    // to sample by sample as the per-sample ramp walks it.
                    for sample_idx in 0..sample_length {
                        start_moves_on(ramp, schedule, sample_idx);
                        if sample_idx + 1 == sample_length {
                            break;
                        }
                        let progress = ramp.current_progress().unwrap_or(idle);
                        frame
                            .ramp_strategy
                            .evaluate(ramp, progress, frame.ramp_context);
                        ramp.commit_output_position();
                        ramp.advance_ramp(1);
                    }
                    let progress = ramp.current_progress().unwrap_or(idle);
                    frame
                        .ramp_strategy
                        .evaluate(ramp, progress, frame.ramp_context);
                } else {
                    if sample_length > 0 {
                        start_moves_on(ramp, schedule, sample_length - 1);
                    }
                    ramp.remaining_ramp_units = None;
                    ramp.current_position = ramp.target_position;
                    ramp.current_size = ramp.target_size;
                    ramp.output_position = ramp.target_position;
                }
                lookup(
                    ramp.output_position,
                    ramp.current_size,
                    &mut state.interp_end,
                );
                let n_bands = state.interp_end.len();
                let mut prev = band_sets(&channel.last_block_gains);
                if prev.len() != n_bands {
                    prev = state.interp_end.clone();
                }
                band_gains.resize(n_bands, zeroed(num_speakers));
                let inv_n = 1.0 / sample_length.max(1) as f32;
                for sample_idx in 0..sample_length {
                    let f = (sample_idx as f32 + 1.0) * inv_n;
                    for (b, slot) in band_gains.iter_mut().enumerate() {
                        let (s0, s1) = (&prev[b], &state.interp_end[b]);
                        for (spk, g) in slot[..num_speakers].iter_mut().enumerate() {
                            *g = s0[spk] * (1.0 - f) + s1[spk] * f;
                        }
                    }
                    mix_sample(output, sample_idx, &band_gains);
                }
                channel.last_block_gains = flat(&state.interp_end);
                if frame.ramp_mode == RampMode::Frame {
                    ramp.commit_output_position();
                    if sample_length > 0 {
                        ramp.advance_ramp(1);
                    }
                }
            }
        }
        last_gains.push((ch, band_gains, band_sq));
    }
    last_gains
}

fn bits(samples: &[f32]) -> Vec<u32> {
    samples.iter().map(|v| v.to_bits()).collect()
}

const N_BEDS: usize = 2;
/// Enough channels for three LR4 lane groups of 8 (#750), the last one
/// partial, the first one holding the beds.
const N_OBJECTS: usize = 15;
const N_CHANNELS: usize = N_BEDS + N_OBJECTS;
const MODES: [RampMode; 4] = [
    RampMode::Sample,
    RampMode::Frame,
    RampMode::Interp,
    RampMode::Off,
];

/// Metadata for one block: bed gains that step, objects on slow circles with
/// ramps shorter than, equal to and longer than the block — so ramps end
/// mid-block and span blocks — and gains that step too, to keep the slew
/// moving. `dated`: the objects' events fall on samples across the block and
/// up to two blocks past it, as a TrueHD stream's do, instead of all on its
/// first sample.
fn scene_events(block: usize, block_len: usize, dated: bool) -> Vec<SpatialChannelEvent> {
    let mut events: Vec<SpatialChannelEvent> = (0..N_BEDS)
        .map(|ch| SpatialChannelEvent {
            channel_idx: ch,
            is_bed: true,
            gain_db: Some(-3.0 - ((block + ch) % 3) as f32),
            ramp_length: None,
            size: None,
            position: None,
            sample_pos: None,
            object_id: None,
        })
        .collect();
    // Every third block carries no object metadata: the objects settle.
    if block % 3 == 2 {
        return events;
    }
    for obj in 0..N_OBJECTS {
        let degrees = obj as f64 * 37.0 + block as f64 * (0.4 + obj as f64 * 0.9);
        let az = degrees.to_radians();
        let ramp_length = [0, block_len * 5 / 8, block_len, block_len * 5 / 2][obj % 4];
        events.push(SpatialChannelEvent {
            channel_idx: N_BEDS + obj,
            is_bed: false,
            gain_db: Some(-(((block + obj) % 4) as f32)),
            ramp_length: Some(ramp_length as u32),
            size: Some([0.0, 0.0, 0.0]),
            position: Some([0.9 * az.sin(), 0.9 * az.cos(), (obj % 4) as f64 * 0.3]),
            sample_pos: Some(if dated {
                ((obj * 13 + block * 7) % (3 * block_len)) as u64
            } else {
                0
            }),
            object_id: None,
        });
    }
    events
}

/// Mix the scene block by block through `mix_channels` and through the
/// reference, on the same stage, and require the same output bits, the same
/// ramp state and the same metered gains — in every ramp mode, with beds and
/// objects, a muted object, and trilinear and nearest-cell lookups. The frames
/// ask for a gain lookup per sample for moving objects, as the reference
/// does.
fn assert_mix_matches_reference(
    mut r: SpatialRenderer,
    label: &str,
    block_len: usize,
    dated: bool,
) {
    const BLOCKS_PER_MODE: usize = 9;
    let topology = r.control.active_topology();
    let num_speakers = r.speaker_stage.num_speakers;

    // The first beds of the layout, by speaker index.
    let mut labelled: Vec<_> = topology.label_to_speaker.iter().collect();
    labelled.sort_by_key(|&(_, &speaker_idx)| speaker_idx);
    let routing: Vec<ChannelRoute> = labelled
        .iter()
        .take(N_BEDS)
        .map(|&(&label, _)| ChannelRoute::Direct(label))
        .collect();
    assert_eq!(
        routing.len(),
        N_BEDS,
        "{label}: the layout must name speakers"
    );

    let ramp_context = RampContext::new(RampRenderParams {
        room_ratio: [1.0, 2.0, 0.5],
        room_ratio_rear: 2.0,
        room_ratio_lower: 0.5,
        room_ratio_center_blend: 0.0,
        use_distance_diffuse: false,
        distance_diffuse_threshold: 1.0,
        distance_diffuse_curve: 1.0,
        diffuse_mirror_axes: crate::spatial_vbap::MirrorAxes::default(),
        distance_model: crate::spatial_vbap::DistanceModel::Linear,
    });
    let strategy = PositionRampStrategy;
    let mut reference = ReferenceState::default();
    let mut object_params = vec![ObjectLiveParams::default(); N_CHANNELS];
    let mut silent = true;
    // Blocks that started holding an event for a later one.
    let mut carried = 0;

    for block in 0..MODES.len() * BLOCKS_PER_MODE {
        let ramp_mode = MODES[block / BLOCKS_PER_MODE];
        let measure_breakdown = block % 2 == 1;
        // Nearest-cell lookups on the last third of each mode.
        r.speaker_stage
            .sync_position_interpolation(block % BLOCKS_PER_MODE < 6);
        object_params[N_BEDS + 1].muted = block % 5 == 3;

        let events = scene_events(block, block_len, dated);
        let block_start = (block * block_len) as u64;
        for states in [&mut r.channel_states, &mut reference.channel_states] {
            SpatialRenderer::update_metadata(
                states,
                false,
                48_000,
                &events,
                0,
                block_start,
                &strategy,
                &ramp_context,
            )
            .unwrap();
            SpatialRenderer::start_scheduled_block(
                states,
                block_start,
                block_start + block_len as u64,
                &strategy,
                &ramp_context,
            );
        }
        carried += usize::from(r.channel_states.iter().any(|c| {
            !c.schedule.is_empty() && c.schedule.next_at() >= block_start + block_len as u64
        }));
        let pcm = noise_block(N_CHANNELS, block_len, block);
        let frame = || SpeakerStageFrame {
            input_pcm: &pcm,
            input_channel_count: N_CHANNELS,
            sample_length: block_len,
            channel_routing: &routing,
            label_to_speaker: &topology.label_to_speaker,
            layout: &topology.speaker_layout,
            object_params: &object_params,
            source_bounds: None,
            static_mute: None,
            ramp_mode,
            // The reference looks a moving object's gains up every sample.
            sample_ramp_stride: 1,
            ramp_strategy: &strategy,
            ramp_context: &ramp_context,
            block_start,
            log_object_positions: false,
            is_first: false,
            measure_breakdown,
        };

        let mut want = vec![0.0f32; block_len * num_speakers];
        let want_gains =
            reference_mix_channels(&r.speaker_stage, &mut reference, &frame(), &mut want);
        // `mix_channels` overwrites its output: hand it a dirty buffer.
        let mut got = vec![f32::NAN; block_len * num_speakers];
        let diag = r
            .speaker_stage
            .mix_channels(frame(), &mut r.channel_states, &mut got);

        assert!(
            bits(&got) == bits(&want),
            "{label}, {ramp_mode:?}, block {block}: the mix differs from the sample-major reference"
        );
        silent &= got.iter().all(|&v| v == 0.0);
        for (ch, (new, old)) in r
            .channel_states
            .iter()
            .zip(&reference.channel_states)
            .enumerate()
        {
            assert_eq!(
                (
                    new.ramp.output_position,
                    new.ramp.current_position,
                    new.ramp.current_size,
                    new.ramp.remaining_ramp_units,
                    new.slewed_gain.to_bits(),
                ),
                (
                    old.ramp.output_position,
                    old.ramp.current_position,
                    old.ramp.current_size,
                    old.ramp.remaining_ramp_units,
                    old.slewed_gain.to_bits(),
                ),
                "{label}, {ramp_mode:?}, block {block}, channel {ch}: channel state differs"
            );
        }
        if measure_breakdown {
            for (ch, band_gains, band_sq) in &want_gains {
                let mut summed = zeroed(num_speakers);
                for gains in band_gains {
                    for (sum, &g) in summed.iter_mut().zip(gains.iter()) {
                        *sum += g;
                    }
                }
                let metered = diag
                    .object_gains
                    .iter()
                    .find(|(idx, _)| idx == ch)
                    .map(|(_, gains)| bits(gains));
                assert_eq!(
                    metered,
                    Some(bits(&summed)),
                    "{label}, {ramp_mode:?}, block {block}, channel {ch}: metered gains differ"
                );
                if *ch >= N_BEDS {
                    let metered_bands = diag
                        .object_band_gains
                        .iter()
                        .find(|(idx, _)| idx == ch)
                        .map(|(_, bands)| bands.bands().map(bits).collect::<Vec<_>>());
                    assert_eq!(
                        metered_bands,
                        Some(band_gains.iter().map(|g| bits(g)).collect()),
                        "{label}, {ramp_mode:?}, block {block}, channel {ch}: metered band gains differ"
                    );
                    // The band energies ride only with a crossover bank.
                    let metered_sq = diag
                        .object_band_sq
                        .iter()
                        .find(|(idx, _)| idx == ch)
                        .map(|(_, sq)| sq.iter().map(|v| v.to_bits()).collect::<Vec<_>>());
                    let want_sq = r
                        .speaker_stage
                        .crossover_filter_bank
                        .is_some()
                        .then(|| band_sq.iter().map(|v| v.to_bits()).collect());
                    assert_eq!(
                        metered_sq, want_sq,
                        "{label}, {ramp_mode:?}, block {block}, channel {ch}: metered band energies differ"
                    );
                }
            }
        } else {
            assert!(
                diag.object_gains.is_empty(),
                "unmetered: no gains handed out"
            );
            assert!(diag.object_band_gains.is_empty());
            assert!(diag.object_band_sq.is_empty());
        }
        // Hand the lists back, as a host does: the next metered block refills
        // them in place, and the checks above hold on reused slots too.
        r.speaker_stage.meter_buffers.reclaim(MeterBuffers {
            object_gains: diag.object_gains,
            object_band_gains: diag.object_band_gains,
            object_band_sq: diag.object_band_sq,
        });
    }
    assert!(!silent, "{label}: the scene mixed silence");
    if dated {
        assert!(
            carried > MODES.len() * BLOCKS_PER_MODE / 2,
            "{label}: the scene carried events past their block on {carried} blocks only"
        );
    } else {
        assert_eq!(carried, 0, "{label}: undated events were scheduled");
    }
}

#[test]
fn mix_is_bit_identical_to_the_sample_major_mix_on_a_cartesian_table() {
    assert_mix_matches_reference(
        build_table_renderer(true, true),
        "cartesian, LR4",
        40,
        false,
    );
}

#[test]
fn mix_is_bit_identical_to_the_sample_major_mix_on_a_polar_table() {
    assert_mix_matches_reference(build_table_renderer(false, true), "polar, LR4", 57, false);
}

/// Events dated across the block and past it start their moves on their
/// own samples in every ramp mode, as the sample-major reference starts them
/// sample by sample: the split passes of the per-sample ramp and the walks of
/// the per-block ramps mix and leave the ramps exactly as it does.
#[test]
fn mix_is_bit_identical_to_the_sample_major_mix_with_dated_events() {
    assert_mix_matches_reference(
        build_table_renderer(true, true),
        "cartesian, LR4, dated",
        40,
        true,
    );
    assert_mix_matches_reference(
        build_table_renderer(false, false),
        "polar, no crossover, dated",
        57,
        true,
    );
}

/// No crossover: one full band, gains from the band's own evaluator.
#[test]
fn mix_is_bit_identical_to_the_sample_major_mix_without_crossover() {
    let r = build_table_renderer(true, false);
    assert!(r.speaker_stage.crossover_filter_bank.is_none());
    assert_mix_matches_reference(r, "no crossover", 40, false);
}

/// The linear-phase engine: the band split works in bursts and the beds go
/// through their compensation delay.
#[test]
fn mix_is_bit_identical_to_the_sample_major_mix_with_the_fir_crossover() {
    let mut r = build_table_renderer(true, true);
    r.control.live.write().options.crossover_type = CrossoverType::Fir;
    let topology = r.control.active_topology();
    r.speaker_stage.set_synchronous_builds(true);
    r.speaker_stage
        .refresh_for_topology(&r.control, &topology)
        .unwrap();
    assert!(
        r.speaker_stage
            .crossover_filter_bank
            .as_ref()
            .is_some_and(|bank| bank.latency_samples() > 0)
    );
    assert_mix_matches_reference(r, "cartesian, FIR", 40, false);
}

/// The bus on its own: sources of every shape — gains that hold, gains that
/// ramp across the block, gains that change every sample — added in turn must
/// leave the sums a sample-major accumulation of the same products leaves,
/// whatever the signs of the zeros involved.
#[test]
fn bus_sums_match_a_sample_major_accumulation() {
    const SPEAKERS: usize = 7;
    const BLOCK: usize = 24;
    const BANDS: usize = 3;

    // Sparse gains with both zeros, negative values and a negative zero.
    let gain = |seed: u32| -> f32 {
        let x = seed.wrapping_mul(2_654_435_761);
        match (x >> 5) % 7 {
            0 | 1 | 2 => 0.0,
            3 => -0.0,
            4 => -(((x >> 9) & 0xfff) as f32 / 4095.0),
            _ => ((x >> 9) & 0xfff) as f32 / 4095.0,
        }
    };
    let gains_for = |seed: u32| -> Vec<Gains> {
        (0..BANDS as u32)
            .map(|b| {
                let mut g = zeroed(SPEAKERS);
                for (k, v) in g.iter_mut().enumerate() {
                    *v = gain(seed * 131 + b * 17 + k as u32);
                }
                g
            })
            .collect()
    };
    let bands_for = |seed: usize| -> Vec<Vec<f32>> {
        (0..BANDS)
            .map(|b| noise_block(1, BLOCK, seed * 7 + b))
            .collect()
    };
    let mut fractions = Vec::new();
    block_fractions(&mut fractions, BLOCK);

    let mut planar = vec![0.0f32; SPEAKERS * BLOCK];
    let mut got = vec![f32::NAN; SPEAKERS * BLOCK];
    let mut want = vec![0.0f32; SPEAKERS * BLOCK];
    let mut bus = MixBus::silent(&mut planar, &mut got, BLOCK, SPEAKERS);
    for (source, shape) in [0, 1, 2, 2, 0, 1, 1, 2, 0].into_iter().enumerate() {
        let bands = bands_for(source);
        let start = gains_for(source as u32);
        let end = gains_for(source as u32 + 100);
        // The gains each sample is mixed with, per shape.
        let gains_at = |sample_idx: usize| -> Vec<Gains> {
            match shape {
                0 => start.clone(),
                1 => {
                    let f = fractions[sample_idx];
                    let mut lerped = start.clone();
                    for (b, slot) in lerped.iter_mut().enumerate() {
                        for (k, g) in slot.iter_mut().enumerate() {
                            *g = start[b][k] * (1.0 - f) + end[b][k] * f;
                        }
                    }
                    lerped
                }
                _ => gains_for(source as u32 * 1000 + sample_idx as u32),
            }
        };
        match shape {
            0 => {
                // Two runs, to cover a range that does not start at zero.
                bus.add_constant(&bands, &flat(&start), 0..5);
                bus.add_constant(&bands, &flat(&start), 5..BLOCK);
            }
            1 => bus.add_lerp(&bands, &flat(&start), &flat(&end), &fractions, 0..BLOCK),
            _ => {
                for sample_idx in 0..BLOCK {
                    bus.add_constant(
                        &bands,
                        &flat(&gains_at(sample_idx)),
                        sample_idx..sample_idx + 1,
                    );
                }
            }
        }
        for sample_idx in 0..BLOCK {
            let gains = gains_at(sample_idx);
            let frame = &mut want[sample_idx * SPEAKERS..(sample_idx + 1) * SPEAKERS];
            for (band, gains) in bands.iter().zip(&gains) {
                reference_accumulate_band(frame, gains, band[sample_idx]);
            }
        }
    }
    bus.finish();
    assert!(bits(&got) == bits(&want), "bus sums differ");
    assert!(want.iter().any(|&v| v != 0.0));
}

/// The object test is mixed through the same bus, onto a block that already
/// holds programme audio: `inject_object_test` against the sample-major
/// interpolated mix it replaced, with and without a crossover, summed onto the
/// programme and replacing it.
#[test]
fn object_test_is_bit_identical_to_the_sample_major_mix() {
    use crate::live_params::{ObjectTest, TestIsolation};
    const BLOCK: usize = 40;

    for band_limited in [true, false] {
        let mut r = build_table_renderer(true, band_limited);
        let stage = &mut r.speaker_stage;
        let num_speakers = stage.num_speakers;
        let render_params = RampRenderParams {
            room_ratio: [1.0, 2.0, 0.5],
            room_ratio_rear: 2.0,
            room_ratio_lower: 0.5,
            room_ratio_center_blend: 0.0,
            use_distance_diffuse: false,
            distance_diffuse_threshold: 1.0,
            distance_diffuse_curve: 1.0,
            diffuse_mirror_axes: crate::spatial_vbap::MirrorAxes::default(),
            distance_model: crate::spatial_vbap::DistanceModel::Linear,
        };
        let mut prev: Vec<Gains> = Vec::new();
        let mut read = BandGains::new();
        let mut filter_states: Option<CrossoverStates> = None;
        // The reference reads the bands on working memory of its own.
        let mut band_scratches: Vec<_> = stage
            .render_bands
            .iter()
            .map(BandRenderer::new_scratch)
            .collect();

        for block in 0..12 {
            let az = (block as f32 * 23.0).to_radians();
            let position = [0.8 * az.sin(), 0.8 * az.cos(), 0.1 * (block % 4) as f32];
            let test = ObjectTest {
                position,
                size: [0.0; 3],
                level: 0.5,
                isolation: if block % 4 == 3 {
                    TestIsolation::TestOnly
                } else {
                    TestIsolation::WithProgramme
                },
                signal: Default::default(),
            };
            let noise = noise_block(1, BLOCK, block);
            let programme = noise_block(num_speakers, BLOCK, 100 + block);

            let mut want = programme.clone();
            if test.isolation != TestIsolation::WithProgramme {
                want.fill(0.0);
            }
            SpeakerRenderStage::fill_band_gains(
                &stage.unified_table,
                None,
                (&stage.render_bands, &mut band_scratches),
                render_params,
                position.map(|v| v as f64),
                test.size,
                &mut read,
            );
            let end = band_sets(&read);
            if prev.len() != end.len() {
                prev = end.clone();
            }
            let bank = stage.crossover_filter_bank.as_ref();
            let inv_n = 1.0 / BLOCK as f32;
            for sample_idx in 0..BLOCK {
                let f = (sample_idx as f32 + 1.0) * inv_n;
                let split = match bank {
                    Some(bank) => {
                        let states = bank.ensure_states(&mut filter_states);
                        bank.process_sample(noise[sample_idx], states)
                    }
                    None => SmallBands::single(noise[sample_idx]),
                };
                let frame = &mut want[sample_idx * num_speakers..(sample_idx + 1) * num_speakers];
                for (b, (s0, s1)) in prev.iter().zip(&end).enumerate() {
                    let mut gains = zeroed(num_speakers);
                    for (spk, g) in gains.iter_mut().enumerate() {
                        *g = s0[spk] * (1.0 - f) + s1[spk] * f;
                    }
                    reference_accumulate_band(frame, &gains, split.get(b));
                }
            }
            prev = end.clone();

            let mut got = programme.clone();
            let active = stage.inject_object_test(
                Some(test),
                Some(&crate::object_test::ObjectTestBlock {
                    pcm: &noise,
                    peak_dbfs: 0.0,
                    rms_dbfs: 0.0,
                    position,
                }),
                render_params,
                &mut got,
            );
            assert!(active);
            assert!(
                bits(&got) == bits(&want),
                "band_limited={band_limited}, block {block}: the object test differs from the \
                 sample-major reference"
            );
            assert!(got != programme, "the test added nothing");
        }
    }
}

/// `mix_sample_ramp` on its own, with a gain law that is linear in the
/// position: one object on two speakers, gains `(x, 1 − x)`, mixed from a
/// constant input of one so that the bus reads back the gains each sample was
/// mixed with. Returns those gains for speaker 0 and the number of lookups.
struct RampProbe {
    ramp: crate::ramp_strategy::ChannelRampState,
    carry: GainCarry,
    pass: u64,
    stride: usize,
}

impl RampProbe {
    fn new(stride: usize) -> Self {
        Self {
            ramp: Default::default(),
            carry: GainCarry::default(),
            pass: 0,
            stride,
        }
    }

    fn context() -> RampContext {
        RampContext::new(RampRenderParams {
            room_ratio: [1.0; 3],
            room_ratio_rear: 1.0,
            room_ratio_lower: 1.0,
            room_ratio_center_blend: 0.0,
            use_distance_diffuse: false,
            distance_diffuse_threshold: 1.0,
            distance_diffuse_curve: 1.0,
            diffuse_mirror_axes: crate::spatial_vbap::MirrorAxes::default(),
            distance_model: crate::spatial_vbap::DistanceModel::None,
        })
    }

    /// Start a ramp of `ramp_length` samples towards `x`.
    fn move_to(&mut self, x: f64, ramp_length: u64) {
        PositionRampStrategy.update_target(
            &mut self.ramp,
            crate::ramp_strategy::RampTarget {
                position: [x, 0.0, 0.0],
                size: [0.0; 3],
                ramp_length,
            },
            None,
            &Self::context(),
        );
    }

    /// Mix one block; `(gains of speaker 0 per sample, positions per sample,
    /// lookups)`.
    fn block(&mut self, len: usize) -> (Vec<f32>, Vec<f64>, usize) {
        self.block_with(len, &PositionRampStrategy)
    }

    fn block_with(
        &mut self,
        len: usize,
        strategy: &dyn RampStrategy,
    ) -> (Vec<f32>, Vec<f64>, usize) {
        const SPEAKERS: usize = 2;
        self.pass += 1;
        let bands = vec![vec![1.0f32; len]];
        let mut planar = vec![0.0f32; SPEAKERS * len];
        let mut output = vec![0.0f32; SPEAKERS * len];
        let mut band_gains = flat(&[zeroed(SPEAKERS)]);
        let mut segment_end = BandGains::new();
        let mut lookups = 0;
        let mut bus = MixBus::silent(&mut planar, &mut output, len, SPEAKERS);
        // The positions the ramp goes through, read off a copy of it.
        let mut positions = Vec::with_capacity(len);
        let mut walk = self.ramp.clone();
        for _ in 0..len {
            let progress = walk.current_progress().unwrap_or(RampProgress {
                completed_units: 0,
                total_units: 0,
            });
            PositionRampStrategy.evaluate(&mut walk, progress, &Self::context());
            positions.push(walk.output_position[0]);
            walk.commit_output_position();
            walk.advance_ramp(1);
        }
        mix_sample_ramp(
            &mut bus,
            &bands,
            len,
            &mut self.ramp,
            &mut EventSchedule::default(),
            0,
            strategy,
            &Self::context(),
            self.stride,
            &mut self.carry,
            self.pass,
            &mut band_gains,
            &mut segment_end,
            |position, _size, out| {
                lookups += 1;
                *out = flat(&[vec![position[0] as f32, 1.0 - position[0] as f32]]);
            },
        );
        bus.finish();
        assert_eq!(
            self.ramp.output_position[0].to_bits(),
            walk.output_position[0].to_bits(),
            "the mix must leave the ramp where a per-sample walk leaves it"
        );
        let mixed = output.chunks_exact(SPEAKERS).map(|f| f[0]).collect();
        (mixed, positions, lookups)
    }
}

/// Force the original per-sample walk by leaving as_position() at None.
/// The interpolated positions themselves still come from the same strategy.
struct WalkEverySample;

impl RampStrategy for WalkEverySample {
    fn name(&self) -> &'static str {
        "walk"
    }

    fn update_target(
        &self,
        state: &mut ChannelRampState,
        target: crate::ramp_strategy::RampTarget,
        at: Option<u64>,
        context: &RampContext,
    ) {
        PositionRampStrategy.update_target(state, target, at, context);
    }

    fn evaluate(
        &self,
        state: &mut ChannelRampState,
        progress: RampProgress,
        context: &RampContext,
    ) -> crate::ramp_strategy::RampStatus {
        PositionRampStrategy.evaluate(state, progress, context)
    }
}

#[test]
fn segment_ends_match_the_per_sample_walk_across_retargets() {
    for stride in [2, 3, 8, MAX_SAMPLE_RAMP_STRIDE] {
        let mut fast = RampProbe::new(stride);
        let mut slow = RampProbe::new(stride);
        for (x, duration, blocks) in [
            (0.8, 120, &[40, 39, 41][..]),
            (-0.25, 150, &[1, 16, 37, 46]),
            (0.25, 32, &[31, 8]),
            (0.25 + f64::EPSILON, 64, &[32, 32]),
            (1.0, u64::MAX, &[40, 40]),
            (-1.0, 40, &[40, 40]),
        ] {
            fast.move_to(x, duration);
            slow.move_to(x, duration);
            for &n in blocks {
                let (got, _, lookups) = fast.block(n);
                let (want, _, expected) = slow.block_with(n, &WalkEverySample);
                assert_eq!(bits(&got), bits(&want), "stride {stride}, length {n}");
                assert_eq!(lookups, expected);
                assert_eq!(
                    fast.ramp.remaining_ramp_units,
                    slow.ramp.remaining_ramp_units
                );
                assert_eq!(fast.ramp.current_position, slow.ramp.current_position);
                assert_eq!(fast.carry.pass, slow.carry.pass);
            }
        }
    }
}

/// With a gain law linear in the position, interpolating between lookups
/// loses nothing: every sample must come out with the gains of its own
/// position, to rounding — through a ramp that spans blocks whose length is
/// not a multiple of the stride, so the first segment of a block has to start
/// from the gains the previous block ended on.
#[test]
fn stride_interpolation_is_exact_for_a_linear_gain_law_across_blocks() {
    const BLOCK: usize = 37;
    let mut probe = RampProbe::new(crate::options::defaults::sample_ramp_stride);
    probe.move_to(0.2, 0);
    let (_, _, lookups) = probe.block(BLOCK);
    assert_eq!(lookups, 1, "a settled block is one lookup");

    probe.move_to(0.9, 5 * BLOCK as u64 / 2);
    let mut lookups_per_block = Vec::new();
    for block in 0..4 {
        let (mixed, positions, lookups) = probe.block(BLOCK);
        lookups_per_block.push(lookups);
        for (sample_idx, (&gain, &x)) in mixed.iter().zip(&positions).enumerate() {
            assert!(
                (gain - x as f32).abs() < 2e-6,
                "block {block}, sample {sample_idx}: mixed with {gain}, position {x}"
            );
        }
    }
    // First block: the settled gains are looked up on the first sample, then
    // 36 moving samples make five segments. Second block: 37 moving samples
    // from the carried gains, five segments. Third: the ramp ends on its 19th
    // sample — two full segments, one of three samples closed where the
    // movement stops, and nothing more. Fourth: settled.
    assert_eq!(lookups_per_block, [6, 5, 3, 1]);
}

/// A move scheduled inside a segment the stride is interpolating ends that
/// segment on the sample before it: the samples it already holds keep the
/// gains of their own positions instead of being pulled toward where the move
/// goes. A ramp from 0 to 1 over 100 samples, cut on sample 4 by a jump to
/// 0.5, through a gain law linear in the position (so every sample can be
/// read off as its position): samples 0–3 are on the ramp at every stride,
/// and the jump lands whole on sample 4, as the per-sample ramp lands any
/// jump.
#[test]
fn a_move_scheduled_inside_a_segment_does_not_reach_back_into_it() {
    const BLOCK: usize = 16;
    let run = |stride: usize| -> Vec<f32> {
        let context = RampProbe::context();
        let mut ramp = ChannelRampState::default();
        PositionRampStrategy.update_target(
            &mut ramp,
            crate::ramp_strategy::RampTarget {
                position: [1.0, 0.0, 0.0],
                size: [0.0; 3],
                ramp_length: 100,
            },
            None,
            &context,
        );
        let mut schedule = EventSchedule::default();
        schedule.push(schedule::ScheduledEvent {
            at: 4,
            ramp_length: Some(0),
            position: Some([0.5, 0.0, 0.0]),
            ..Default::default()
        });
        // The idle stretch after the jump may be skipped, but only
        // up to the next event in this block.
        schedule.push(schedule::ScheduledEvent {
            at: 12,
            ramp_length: Some(0),
            position: Some([0.75, 0.0, 0.0]),
            ..Default::default()
        });
        let bands = vec![vec![1.0f32; BLOCK]];
        let mut planar = vec![0.0f32; BLOCK];
        let mut output = vec![0.0f32; BLOCK];
        let mut band_gains = flat(&[zeroed(1)]);
        let mut segment_end = BandGains::new();
        let mut bus = MixBus::silent(&mut planar, &mut output, BLOCK, 1);
        mix_sample_ramp(
            &mut bus,
            &bands,
            BLOCK,
            &mut ramp,
            &mut schedule,
            0,
            &PositionRampStrategy,
            &context,
            stride,
            &mut GainCarry::default(),
            1,
            &mut band_gains,
            &mut segment_end,
            |position, _size, out| *out = flat(&[vec![position[0] as f32]]),
        );
        bus.finish();
        assert!(schedule.is_empty());
        output
    };
    let exact = run(1);
    for (i, &g) in exact[..4].iter().enumerate() {
        assert!((g - i as f32 * 0.01).abs() < 1e-6, "sample {i}: {g}");
    }
    assert_eq!(&exact[4..12], &[0.5; 8], "hold until the next jump");
    assert_eq!(&exact[12..], &[0.75; 4], "resume on the scheduled sample");
    for stride in [2, 8, crate::live_params::MAX_SAMPLE_RAMP_STRIDE] {
        let strided = run(stride);
        for i in 0..4 {
            assert!(
                (strided[i] - exact[i]).abs() < 1e-6,
                "stride {stride}, sample {i}: {} where the ramp is at {}",
                strided[i],
                exact[i]
            );
        }
        assert_eq!(
            &strided[4..],
            &exact[4..],
            "stride {stride}: the jump must land whole on its sample"
        );
    }
}

/// The samples of a segment are interpolated, but its ends are not: the last
/// sample of every segment, the last sample of a ramp and every sample after
/// it are mixed with the gains of their own position, bit for bit. Checked
/// with a gain law that is not linear, so an interpolated sample shows.
#[test]
fn stride_keeps_segment_ends_and_settled_samples_exact() {
    const BLOCK: usize = 40;
    let law = |x: f64| ((x * 7.0).sin() * 0.5 + 0.5) as f32;
    let run = |stride: usize| -> Vec<f32> {
        let mut ramp = crate::ramp_strategy::ChannelRampState::default();
        let mut carry = GainCarry::default();
        let mut out = Vec::new();
        let context = RampProbe::context();
        for block in 0..4u64 {
            if block == 1 {
                PositionRampStrategy.update_target(
                    &mut ramp,
                    crate::ramp_strategy::RampTarget {
                        position: [0.8, 0.0, 0.0],
                        size: [0.0; 3],
                        ramp_length: 53,
                    },
                    None,
                    &context,
                );
            }
            let bands = vec![vec![1.0f32; BLOCK]];
            let mut planar = vec![0.0f32; BLOCK];
            let mut output = vec![0.0f32; BLOCK];
            let mut band_gains = flat(&[zeroed(1)]);
            let mut segment_end = BandGains::new();
            let mut bus = MixBus::silent(&mut planar, &mut output, BLOCK, 1);
            mix_sample_ramp(
                &mut bus,
                &bands,
                BLOCK,
                &mut ramp,
                &mut EventSchedule::default(),
                0,
                &PositionRampStrategy,
                &context,
                stride,
                &mut carry,
                block + 1,
                &mut band_gains,
                &mut segment_end,
                |position, _size, out| *out = flat(&[vec![law(position[0])]]),
            );
            bus.finish();
            out.extend_from_slice(&output);
        }
        out
    };
    let exact = run(1);
    let strided = run(crate::options::defaults::sample_ramp_stride);
    // Block 0 is settled. The ramp starts on sample 40, still at the settled
    // position, moves over samples 41..=92 and lands on its target on sample
    // 93, where the object stays.
    let mut interpolated = 0;
    for (sample_idx, (a, b)) in exact.iter().zip(&strided).enumerate() {
        let moving = (41..94).contains(&sample_idx);
        // Segments of the first moving block start on its second sample,
        // those of the next block on its first; the last one ends where the
        // movement does.
        let segment_end = match sample_idx {
            41..80 => (sample_idx - 41) % 8 == 7 || sample_idx == 79,
            80..94 => (sample_idx - 80) % 8 == 7 || sample_idx == 93,
            _ => true,
        };
        if !moving || segment_end {
            assert_eq!(
                a.to_bits(),
                b.to_bits(),
                "sample {sample_idx} must have the gains of its own position"
            );
        } else if a != b {
            interpolated += 1;
            assert!((a - b).abs() < 0.05, "sample {sample_idx}: {a} vs {b}");
        }
    }
    assert!(interpolated > 20, "the stride interpolated nothing");
}

/// Gains kept for the next block are only good for the block right after:
/// once a pass is skipped, a moving block starts from a lookup on its first
/// sample instead.
#[test]
fn a_skipped_pass_drops_the_carried_gains() {
    const BLOCK: usize = 40;
    let mut probe = RampProbe::new(crate::options::defaults::sample_ramp_stride);
    probe.move_to(0.9, 10 * BLOCK as u64);
    assert_eq!(probe.block(BLOCK).2, 6, "first moving block: no carry");
    assert_eq!(probe.block(BLOCK).2, 5, "second: starts from the carry");
    probe.pass += 1;
    assert_eq!(probe.block(BLOCK).2, 6, "after a skipped pass: no carry");
}

/// Renders of the moving scene through the whole renderer, stride against a
/// lookup per sample: `(peak deviation, RMS deviation, peak level)`, linear.
fn stride_deviation(cartesian: bool, band_limited: bool, moving: bool) -> (f32, f32, f32) {
    const BLOCK: usize = 40;
    const BLOCKS: usize = 60;
    const N: usize = 8;
    let render = |stride: usize| -> Vec<f32> {
        let mut r = build_table_renderer(cartesian, band_limited);
        r.control.live.write().options.ramp_mode = RampMode::Sample;
        r.control.live.write().options.sample_ramp_stride = stride;
        let mut out = Vec::new();
        let mut buf = Vec::new();
        for block in 0..BLOCKS {
            let events: Vec<SpatialChannelEvent> = if block == 0 || (moving && block % 4 != 3) {
                (0..N)
                    .map(|obj| {
                        // Up to a third of a turn per second, plus a slow rise.
                        let degrees = obj as f64 * 37.0
                            + block as f64
                                * (0.02 + obj as f64 * 0.012)
                                * if moving { 1.0 } else { 0.0 };
                        let az = degrees.to_radians();
                        SpatialChannelEvent {
                            channel_idx: obj,
                            is_bed: false,
                            gain_db: Some(0.0),
                            // Ramps as long as the block, shorter, and longer.
                            // A jump onto the first position, and whenever
                            // nothing is meant to move.
                            ramp_length: Some(if moving && block > 0 {
                                [BLOCK, BLOCK * 5 / 8, BLOCK * 5 / 2][obj % 3] as u32
                            } else {
                                0
                            }),
                            size: Some([0.0; 3]),
                            position: Some([
                                0.9 * az.sin(),
                                0.9 * az.cos(),
                                0.1 + 0.002 * block as f64 * (obj % 3) as f64,
                            ]),
                            sample_pos: Some(0),
                            object_id: None,
                        }
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let pcm = noise_block(N, BLOCK, block);
            let frame = r.render_frame(&pcm, N, &events, buf, false).unwrap();
            out.extend_from_slice(&frame.samples);
            buf = frame.samples;
        }
        out
    };
    let exact = render(1);
    let strided = render(crate::options::defaults::sample_ramp_stride);
    let mut peak = 0.0f32;
    let mut sum_sq = 0.0f64;
    let mut level = 0.0f32;
    for (a, b) in exact.iter().zip(&strided) {
        let d = (a - b).abs();
        peak = peak.max(d);
        sum_sq += (d as f64) * (d as f64);
        level = level.max(a.abs());
    }
    (peak, (sum_sq / exact.len() as f64).sqrt() as f32, level)
}

/// An object that is not ramping must not notice the stride: scenes where
/// objects only ever jump (zero-length ramps) or hold render the same bits as
/// with a lookup per sample.
#[test]
fn stride_leaves_settled_objects_bit_identical() {
    for (cartesian, band_limited) in [(true, true), (true, false)] {
        let (peak, _, level) = stride_deviation(cartesian, band_limited, false);
        assert!(level > 0.01, "the scene rendered silence");
        assert_eq!(
            peak, 0.0,
            "cartesian={cartesian}, band_limited={band_limited}: settled objects changed"
        );
    }
}

/// On moving objects the stride departs from a lookup per sample by what the
/// gains curve inside eight samples, which is little: the deviation stays
/// more than 70 dB under the signal on every table geometry.
#[test]
fn stride_stays_close_to_a_lookup_per_sample_on_moving_objects() {
    for (cartesian, band_limited) in [(true, true), (false, true), (true, false)] {
        let (peak, rms, level) = stride_deviation(cartesian, band_limited, true);
        let db = |v: f32| 20.0 * v.max(1e-12).log10();
        eprintln!(
            "stride deviation, cartesian={cartesian}, band_limited={band_limited}: \
             peak {:.1} dBFS, rms {:.1} dBFS (signal peak {:.1} dBFS)",
            db(peak),
            db(rms),
            db(level)
        );
        assert!(peak > 0.0, "the scene never interpolated");
        assert!(
            db(peak) < db(level) - 70.0,
            "cartesian={cartesian}, band_limited={band_limited}: peak deviation {:.1} dBFS \
             against a signal peak of {:.1} dBFS",
            db(peak),
            db(level)
        );
    }
}

/// Wait until the band worker has answered `n` builds. The outcome is then in
/// its slot, unless a refresh has taken it already: waiting on the slot itself
/// would hang whenever the worker beat the test to it.
fn wait_for_answer(stage: &SpeakerRenderStage, n: usize) {
    // The worker is in the idle class: a busy machine can leave it without a
    // core for seconds on end.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
    while stage.worker.landed() < n {
        assert!(
            std::time::Instant::now() < deadline,
            "the worker never delivered"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// The engine of each band, to tell a band taken over from one built anew.
fn band_engines(stage: &SpeakerRenderStage) -> Vec<Option<Arc<PreparedRenderEngine>>> {
    stage
        .render_bands
        .iter()
        .map(|band| band.engine().cloned())
        .collect()
}

fn same_engines(
    a: &[Option<Arc<PreparedRenderEngine>>],
    b: &[Option<Arc<PreparedRenderEngine>>],
) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|pair| match pair {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        })
}

/// A band set that lands after the stage moved back off its key is dropped,
/// not installed, and asked again if the key returns to it. Built for a
/// crossover change, it takes the bands of the topology over: no gain table
/// is sampled for it, and the set dropped kept none of its own alive.
#[test]
fn a_band_set_for_a_key_left_behind_is_dropped_and_asked_again() {
    let mut r = build_table_renderer(true, true);
    let topology = r.control.active_topology();
    let first = r.control.live.read().options.crossover_type;
    let other = match first {
        CrossoverType::Lr4 => CrossoverType::Fir,
        CrossoverType::Fir => CrossoverType::Lr4,
    };
    let built = r.speaker_stage.built;
    let engines = band_engines(&r.speaker_stage);
    let answered = r.speaker_stage.worker.landed();

    // Ask for the other engine, then go back before it is installed.
    r.control.live.write().options.crossover_type = other;
    assert!(
        !r.speaker_stage
            .refresh_for_topology(&r.control, &topology)
            .unwrap()
    );
    assert!(r.speaker_stage.rebuild_pending());
    r.control.live.write().options.crossover_type = first;
    assert!(
        !r.speaker_stage
            .refresh_for_topology(&r.control, &topology)
            .unwrap()
    );
    assert!(!r.speaker_stage.rebuild_pending());

    // It lands, and is dropped: by the refresh above if the worker was that
    // quick, by this one otherwise.
    wait_for_answer(&r.speaker_stage, answered + 1);
    assert!(
        !r.speaker_stage
            .refresh_for_topology(&r.control, &topology)
            .unwrap()
    );
    assert_eq!(r.speaker_stage.built, built);
    assert!(!r.speaker_stage.outcome_waiting());
    assert_eq!(
        r.control.crossover_info().expect("crossover info").engine,
        first,
        "the control names the bank that renders, not the one dropped"
    );

    // The other engine again: asked again, installed when it lands.
    r.control.live.write().options.crossover_type = other;
    assert!(
        !r.speaker_stage
            .refresh_for_topology(&r.control, &topology)
            .unwrap()
    );
    assert!(r.speaker_stage.rebuild_pending());
    wait_for_answer(&r.speaker_stage, answered + 2);
    assert!(
        r.speaker_stage
            .refresh_for_topology(&r.control, &topology)
            .unwrap()
    );
    assert!(!r.speaker_stage.rebuild_pending());
    assert_eq!(r.speaker_stage.built.unwrap().crossover_type, other);
    assert_eq!(
        r.control.crossover_info().expect("crossover info").engine,
        other
    );
    assert!(
        same_engines(&engines, &band_engines(&r.speaker_stage)),
        "a crossover change takes the band engines over"
    );
}

/// A set built by the worker comes with the crossover filter memory of the
/// object channels rendered before it was asked for, made for its own bank: the
/// first block mixed on it allocates none (the FIR engine's is large), and
/// the memory of the bank it replaces is not freed by the render thread.
#[test]
fn a_band_set_comes_with_the_filter_memory_of_the_channels_in_use() {
    const BLOCK: usize = 40;
    let mut r = build_table_renderer(true, true);
    // Channel 0: a direct bed, which bypasses the bank. Channels 1 and 2:
    // objects, which go through it.
    r.configure_channel_routing(&[ChannelRoute::Direct(bridge_api::RChannelLabel::LFE)]);
    let events: Vec<SpatialChannelEvent> = (0..3)
        .map(|channel_idx| SpatialChannelEvent {
            channel_idx,
            is_bed: channel_idx == 0,
            gain_db: Some(0.0),
            ramp_length: Some(0),
            size: (channel_idx > 0).then_some([0.0, 0.0, 0.0]),
            position: (channel_idx > 0).then_some([0.3, 0.5, 0.2]),
            sample_pos: Some(0),
            object_id: None,
        })
        .collect();
    r.render_frame(&noise_block(3, BLOCK, 0), 3, &events, Vec::new(), false)
        .unwrap();
    let filtered = |stage: &SpeakerRenderStage| -> Vec<bool> {
        stage
            .crossover_filter_states
            .iter()
            .map(Option::is_some)
            .collect()
    };
    assert_eq!(filtered(&r.speaker_stage), [false, true, true]);

    // The other engine, built by the worker.
    let topology = r.control.active_topology();
    let answered = r.speaker_stage.worker.landed();
    r.control.live.write().options.crossover_type = CrossoverType::Fir;
    assert!(
        !r.speaker_stage
            .refresh_for_topology(&r.control, &topology)
            .unwrap()
    );
    wait_for_answer(&r.speaker_stage, answered + 1);
    assert!(
        r.speaker_stage
            .refresh_for_topology(&r.control, &topology)
            .unwrap()
    );

    // Installed, nothing mixed on it yet: the memory is there, and it is the
    // new bank's.
    assert_eq!(filtered(&r.speaker_stage), [false, true, true]);
    let bank = r
        .speaker_stage
        .crossover_filter_bank
        .as_ref()
        .expect("crossover bank");
    assert!(matches!(bank, CrossoverBank::Fir(_)));
    assert!(
        r.speaker_stage
            .crossover_filter_states
            .iter()
            .flatten()
            .all(|states| bank.states_compatible(states))
    );
}

#[test]
fn speaker_delay_capacity_matches_advertised_limit_without_clamping_projector_alignment() {
    let mut renderer = build_table_renderer(false, false);
    let rate = renderer.sample_rate;
    for ms in [160.0, omniphony_osc_contract::measurement::MAX_DELAY_MS] {
        let line = &mut renderer.speaker_stage.delay_lines[0];
        line.set_target_ms(ms, rate);
        let frames = (ms * rate as f32 / 1000.0).round() as usize;
        for _ in 0..rate as usize {
            line.process(0.0);
        }
        let output: Vec<_> = (0..=frames)
            .map(|i| line.process(if i == 0 { 1.0 } else { 0.0 }))
            .collect();
        assert!(
            output[..frames].iter().all(|x| x.abs() < 1e-5),
            "early output at {ms} ms"
        );
        assert!(
            (output[frames] - 1.0).abs() < 1e-5,
            "wrong delay at {ms} ms"
        );
    }
}

/// A busy control reader must leave the ready set waiting. The next
/// block either installs it or discards it if the options have moved on.
#[test]
fn a_busy_crossover_reader_defers_the_swap_without_rebuilding() {
    for cancel in [false, true] {
        let mut r = build_table_renderer(true, true);
        let topology = r.control.active_topology();
        let original = r.speaker_stage.built;
        let first = r.control.crossover_info().unwrap();
        assert_eq!(first.engine, CrossoverType::Lr4);
        let mut reference = build_table_renderer(true, true);
        let event = SpatialChannelEvent {
            channel_idx: 0,
            is_bed: false,
            gain_db: Some(0.0),
            ramp_length: Some(0),
            size: Some([0.0; 3]),
            position: Some([0.3, 0.5, 0.2]),
            sample_pos: Some(0),
            object_id: None,
        };
        for renderer in [&mut r, &mut reference] {
            renderer
                .render_frame(
                    &noise_block(1, 40, 0),
                    1,
                    std::slice::from_ref(&event),
                    Vec::new(),
                    false,
                )
                .unwrap();
        }
        let stage = &mut r.speaker_stage;
        let answered = stage.worker.landed();
        r.control.live.write().options.crossover_type = CrossoverType::Fir;
        assert!(!stage.refresh_for_topology(&r.control, &topology).unwrap());
        wait_for_answer(stage, answered + 1);

        // A bounded wait on a separate thread keeps a regression from
        // deadlocking the test. The render loop must never wait for it.
        let control = Arc::clone(&r.control);
        std::thread::scope(|scope| {
            let (ready, start) = std::sync::mpsc::channel();
            let (release, done) = std::sync::mpsc::channel();
            scope.spawn(move || {
                let busy = control.try_band_publication(None).unwrap();
                ready.send(()).unwrap();
                done.recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                drop(busy);
            });
            start.recv().unwrap();
            for block in 1..=3 {
                let input = noise_block(1, 40, block);
                let actual = r.render_frame(&input, 1, &[], Vec::new(), false).unwrap();
                let expected = reference
                    .render_frame(&input, 1, &[], Vec::new(), false)
                    .unwrap();
                assert_eq!(bits(&actual.samples), bits(&expected.samples));
                assert!(r.speaker_stage.outcome_waiting());
                assert_eq!(r.speaker_stage.built, original);
            }
            release.send(()).unwrap();
        });
        let stage = &mut r.speaker_stage;
        assert_eq!(r.control.crossover_info().unwrap(), first);
        if cancel {
            r.control.live.write().options.crossover_type = first.engine;
        }
        assert_eq!(
            stage.refresh_for_topology(&r.control, &topology).unwrap(),
            !cancel
        );
        assert!(!stage.outcome_waiting());
        assert!(!stage.rebuild_pending());
        assert_eq!(stage.worker.landed(), answered + 1);
        let engine = if cancel {
            first.engine
        } else {
            CrossoverType::Fir
        };
        assert_eq!(r.control.crossover_info().unwrap().engine, engine);
        assert_eq!(stage.built.unwrap().crossover_type, engine);
    }
}

/// `r`'s stage on a worker without a reclaimer, and the queue one would
/// drain: the test alone does.
fn unreclaimed(r: &mut SpatialRenderer) -> crate::stage_worker::Receiver<Retired> {
    let stage = &mut r.speaker_stage;
    let builder = band_worker::BandBuilder::new(
        Arc::clone(&r.control),
        stage.num_speakers,
        stage.sample_rate,
    );
    let mut queue = None;
    stage.worker = BandWorker::with_reclaimer(builder, Arc::new(|()| {}), |rx| {
        queue = Some(rx);
        std::thread::current()
    });
    queue.expect("the worker starts its reclaimer")
}

/// A model that panics when it is dropped, if it is set to.
struct SpitefulModel {
    speakers: usize,
    panics: bool,
    dropped: Arc<AtomicBool>,
}

impl Drop for SpitefulModel {
    fn drop(&mut self) {
        if self.panics {
            self.dropped.store(true, Ordering::Relaxed);
            panic!("a destructor that panics, on purpose");
        }
    }
}

impl crate::render_backend::GainModel for SpitefulModel {
    fn backend_id(&self) -> &'static str {
        "spiteful"
    }
    fn backend_label(&self) -> &'static str {
        "spiteful"
    }
    fn capabilities(&self) -> crate::render_backend::BackendCapabilities {
        crate::render_backend::BackendCapabilities {
            supports_realtime: true,
            supports_precomputed_polar: true,
            supports_precomputed_cartesian: true,
            ..Default::default()
        }
    }
    fn speaker_count(&self) -> usize {
        self.speakers
    }
    fn compute_gains(
        &self,
        _req: &crate::render_backend::RenderRequest,
        _scratch: &mut crate::render_backend::GainScratch,
        gains: &mut [f32],
    ) {
        gains.fill(1.0 / (self.speakers as f32).sqrt());
    }
    fn save_to_file(
        &self,
        _path: &std::path::Path,
        _layout: &crate::speaker_layout::SpeakerLayout,
    ) -> Result<()> {
        Ok(())
    }
}

/// What the next model of [`SpitefulFactory`] is.
enum Spite {
    Harmless,
    PanicsWhenDropped,
    /// None: the calling thread seeds these bands meanwhile, and it fails.
    FailsAfterASeed(Arc<band_worker::BandBuilder>, Arc<RenderTopology>),
}

struct SpitefulFactory {
    next: Arc<parking_lot::Mutex<Spite>>,
    dropped: Arc<AtomicBool>,
}

impl crate::plugin::PluginFactory for SpitefulFactory {
    fn id(&self) -> &'static str {
        "spiteful"
    }
}

impl crate::backend_registry::BackendFactory for SpitefulFactory {
    fn build_plan(
        &self,
        ctx: &crate::backend_registry::BackendBuildCtx<'_>,
    ) -> Option<crate::backend_registry::BackendBuildPlan> {
        let speakers = ctx.layout.spatializable_positions().1.len();
        let (next, dropped) = (Arc::clone(&self.next), Arc::clone(&self.dropped));
        Some(crate::backend_registry::BackendBuildPlan::Dynamic(
            crate::backend_registry::DynamicBackendPlan::new("spiteful", move || {
                let next = next.lock();
                if let Spite::FailsAfterASeed(builder, topology) = &*next {
                    builder.seed(Arc::clone(topology), Vec::new());
                    anyhow::bail!("no hull");
                }
                Ok(Box::new(SpitefulModel {
                    speakers,
                    panics: matches!(*next, Spite::PanicsWhenDropped),
                    dropped: Arc::clone(&dropped),
                }))
            }),
        ))
    }
}

/// A build that fails may hold the last of the bands it started from, others
/// having been seeded meanwhile: a backend whose destructor panics then does
/// not cost the stage its answer.
#[test]
fn a_failed_build_answers_though_the_bands_it_started_from_panic() {
    use crate::stage_worker::StageBuilder;
    let r = build_table_renderer(true, true);
    let next = Arc::new(parking_lot::Mutex::new(Spite::PanicsWhenDropped));
    let dropped = Arc::new(AtomicBool::new(false));
    r.control.register_backend(Box::new(SpitefulFactory {
        next: Arc::clone(&next),
        dropped: Arc::clone(&dropped),
    }));
    r.control.live.write().backend_id = "spiteful".to_string();
    let topology = || {
        r.control.bump_geometry_generation();
        let plan = r.control.prepare_topology_rebuild().expect("plan");
        Arc::new(plan.build_topology_reusing(None).expect("topology"))
    };
    let builder = Arc::new(band_worker::BandBuilder::new(
        Arc::clone(&r.control),
        r.speaker_stage.num_speakers,
        r.speaker_stage.sample_rate,
    ));
    builder.seed(topology(), Vec::new());
    *next.lock() = Spite::Harmless;
    let wanted = topology();
    *next.lock() = Spite::FailsAfterASeed(Arc::clone(&builder), Arc::clone(&wanted));

    let request = BandRequest {
        topology: wanted,
        key: r.speaker_stage.built.expect("bands"),
        input: MixShape::default(),
    };
    let stores = crate::managed_files::StoreRoot::default();
    let outcome = builder.build(request, &stores, &(Arc::new(|()| {}) as _));
    assert!(outcome.expect("an answer").is_err());
    assert!(dropped.load(Ordering::Relaxed), "the build held the last");
    // The factory holds the builder, and the builder's control the factory.
    *next.lock() = Spite::Harmless;
}

/// A set that waits for the control to be free gives way to a newer one of
/// the worker's, and is retired.
#[test]
fn a_newer_outcome_replaces_the_one_waiting() {
    let mut r = build_table_renderer(true, true);
    let mut queue = unreclaimed(&mut r);
    let topology = r.control.active_topology();
    r.control.live.write().options.crossover_type = CrossoverType::Fir;
    let stage = &mut r.speaker_stage;
    assert!(!stage.refresh_for_topology(&r.control, &topology).unwrap());
    wait_for_answer(stage, 1);

    let busy = r.control.try_band_publication(None).unwrap();
    assert!(!stage.refresh_for_topology(&r.control, &topology).unwrap());
    let address = |stage: &SpeakerRenderStage| {
        stage
            .landed
            .as_deref()
            .map(|o| std::ptr::from_ref(o) as usize)
    };
    let waiting = address(stage).expect("kept");
    let key = stage.requested.expect("not answered yet");
    assert!(stage.worker.request(|| BandRequest {
        topology: Arc::clone(&topology),
        key,
        input: MixShape::default(),
    }));
    wait_for_answer(stage, 2);
    assert!(!stage.refresh_for_topology(&r.control, &topology).unwrap());
    let newer = address(stage).expect("one waits still");
    let Some(Retired::Outcome(older)) = queue.try_recv() else {
        panic!("the older one is retired");
    };
    assert_eq!(std::ptr::from_ref(&*older) as usize, waiting);
    assert_ne!(newer, waiting);
    assert!(queue.try_recv().is_none());

    drop(busy);
    assert!(stage.refresh_for_topology(&r.control, &topology).unwrap());
    assert!(!stage.outcome_waiting() && !stage.rebuild_pending());
    assert_eq!(stage.built, Some(key));
}

/// A change the worker's full queue refuses is pending like one it took,
/// also when no other request is out: the setting went back to the installed
/// bands in between. It is asked for once there is a place.
#[test]
fn a_change_the_full_queue_refuses_is_pending() {
    let mut r = build_table_renderer(true, true);
    let mode = Arc::new(AtomicU8::new(FLAKY_BUILDS));
    r.control
        .register_backend(Box::new(FlakyFactory(Arc::clone(&mode))));
    r.control.live.write().backend_id = "flaky".to_string();
    r.control.bump_geometry_generation();
    let plan = r.control.prepare_topology_rebuild().expect("plan");
    r.control
        .publish_topology(plan.build_topology_reusing(None).expect("topology"));
    r.prepare_speaker_stage().expect("bands");
    // A new worker, with no bands to start from: it samples, and waits.
    let _queue = unreclaimed(&mut r);
    mode.store(FLAKY_WAITS, Ordering::Relaxed);

    let topology = r.control.active_topology();
    let stage = &mut r.speaker_stage;
    let turn = |stage: &mut SpeakerRenderStage, to: CrossoverType| {
        r.control.live.write().options.crossover_type = to;
        stage.refresh_for_topology(&r.control, &topology).unwrap()
    };
    let since = std::time::Instant::now();
    turn(stage, CrossoverType::Fir);
    while mode.load(Ordering::Relaxed) != FLAKY_WAITING {
        assert!(since.elapsed().as_secs() < 600, "the worker never started");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    while !stage.refused {
        turn(stage, CrossoverType::Lr4);
        assert!(!stage.rebuild_pending(), "on the installed bands");
        turn(stage, CrossoverType::Fir);
        assert!(stage.rebuild_pending());
    }
    assert!(stage.requested.is_none());

    mode.store(FLAKY_BUILDS, Ordering::Relaxed);
    while !turn(stage, CrossoverType::Fir) {
        assert!(since.elapsed().as_secs() < 600, "never installed");
        assert!(stage.rebuild_pending());
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(!stage.rebuild_pending());
}

/// With the reclaimer behind, the stage renders on the bands it has and
/// leaves the worker's outcome where it is until there is room. Taken on the
/// reserve, what it retires fits.
#[test]
fn a_set_waits_for_room_to_retire_the_one_it_replaces() {
    use crate::stage_worker::{RETIRE_CAPACITY, RETIRE_RESERVE};
    let mut r = build_table_renderer(true, true);
    let mut queue = unreclaimed(&mut r);
    let topology = r.control.active_topology();
    let stage = &mut r.speaker_stage;
    let built = stage.built;
    let failure = || FailedBuild {
        key: built.unwrap(),
        topology: Arc::clone(&topology),
    };
    while stage.worker.has_room() {
        stage.worker.retire(Retired::Failure(failure()));
    }
    r.control.live.write().options.crossover_type = CrossoverType::Fir;
    for _ in 0..3 {
        assert!(!stage.refresh_for_topology(&r.control, &topology).unwrap());
        wait_for_answer(stage, 1);
    }
    assert_eq!(stage.built, built);
    assert!(stage.rebuild_pending() && stage.worker.has_landed());

    drop(queue.try_recv());
    assert!(stage.worker.has_room(), "exactly the reserve is free");
    assert!(stage.refresh_for_topology(&r.control, &topology).unwrap());
    assert_eq!(stage.built.unwrap().crossover_type, CrossoverType::Fir);
    let queued = std::iter::from_fn(|| queue.try_recv()).count();
    assert_eq!(queued, RETIRE_CAPACITY - RETIRE_RESERVE + 1);

    // A synchronous build takes nothing from the worker, and waits for no
    // room: its output cannot depend on how fast the reclaimer is.
    // Nor does it leak what it replaces, the queue being full.
    for _ in 0..RETIRE_CAPACITY {
        stage.worker.retire(Retired::Failure(failure()));
    }
    stage.set_synchronous_builds(true);
    r.control.live.write().options.crossover_type = CrossoverType::Lr4;
    assert!(stage.refresh_for_topology(&r.control, &topology).unwrap());
    assert_eq!(stage.worker.leaked(), 0);
}

#[test]
fn a_busy_grid_leaves_both_publications_untouched() {
    let r = build_table_renderer(true, true);
    let grid = r.control.live_grid();
    let before = r.control.crossover_info();
    let locked = r.control.grid.installed.lock();
    assert!(r.control.try_band_publication(Some(grid)).is_none());
    // The failed attempt released the crossover lock. A set without a
    // grid can still be published independently.
    assert!(r.control.try_band_publication(None).is_some());
    drop(locked);
    assert_eq!(r.control.crossover_info(), before);
    let mut duplicate = before.clone();
    r.control.try_band_publication(Some(grid)).unwrap()(&mut duplicate);
    assert_eq!(duplicate, before);
    assert_eq!(r.control.installed_grid(), Some(grid));
}

#[test]
fn band_publication_returns_displaced_and_duplicate_buffers() {
    let r = build_table_renderer(true, true);
    let mut next = r.control.crossover_info().unwrap();
    next.cutoffs_hz = vec![400.0, 1800.0];
    next.bands = 3;
    r.control.set_crossover_info(next.clone());
    let mut duplicate = Some(next.clone());
    let ptr = duplicate.as_ref().unwrap().cutoffs_hz.as_ptr();
    r.control.try_band_publication(None).unwrap()(&mut duplicate);
    assert_eq!(duplicate.unwrap().cutoffs_hz.as_ptr(), ptr);
    let mut replacement = Some(next.clone());
    replacement.as_mut().unwrap().cutoffs_hz[1] = 1900.0;
    r.control.try_band_publication(None).unwrap()(&mut replacement);
    assert_eq!(replacement, Some(next));
    assert_eq!(r.control.crossover_info().unwrap().cutoffs_hz[1], 1900.0);
}

#[test]
fn eight_sample_ramps_preserve_sparse_sums_at_unaligned_offsets() {
    const BLOCK: usize = 19;
    const N: usize = 5;
    let start = vec![vec![0.0, -0.0, 0.73, 0.0, -0.6]; 4];
    let end = vec![vec![-0.0, 0.0, 0.0, -0.91, 0.32]; 4];
    let bands: Vec<_> = (0..4).map(|i| noise_block(1, BLOCK, i)).collect();
    let f = &SEGMENT_FRACTIONS[7][..8];
    let mut got = vec![-0.0; BLOCK * N];
    let mut expected = got.clone();
    let mut planar = vec![0.0; BLOCK * N];
    let mut bus = MixBus::over(&mut planar, &mut got, BLOCK, N);
    for offset in [1, 9, 3, 11] {
        bus.add_lerp(&bands, &flat(&start), &flat(&end), f, offset..offset + 8);
        for (i, &fraction) in f.iter().enumerate() {
            for (b, band) in bands.iter().enumerate() {
                for (k, (&a, &z)) in start[b].iter().zip(&end[b]).enumerate() {
                    if a != 0.0 || z != 0.0 {
                        expected[(offset + i) * N + k] +=
                            band[offset + i] * (a * (1.0 - fraction) + z * fraction);
                    }
                }
            }
        }
    }
    bus.finish();
    assert_eq!(bits(&got), bits(&expected));
}
