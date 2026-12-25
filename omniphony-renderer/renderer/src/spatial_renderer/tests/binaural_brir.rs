//! The headphone render through a measured room (a BRIR set): its layout, its
//! geometry and its load options.

use super::*;

/// A `brir` HRIR source forces the virtual-speaker path whatever the binaural
/// mode says, renders the buses through the set — a hard-right object lands
/// on right-side emitters, whose synthetic pairs favour the right ear — and
/// adds the BRIR stage's block to the reported latency.
#[test]
fn brir_source_forces_the_cascade_and_convolves_the_set() {
    use crate::binaural::brir_stage::{BRIR_BLOCK, test_support::synth_set};

    let mut r = build_cascade_test_renderer(LiveEvaluationMode::PrecomputedCartesian, false);
    {
        let mut live = r.control.live.write();
        live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
        // Direct mode: the source alone must select the cascade.
        live.binaural.mode = crate::live_params::BinauralMode::Direct;
        live.binaural.hrir_source =
            crate::binaural::HrirSource::Brir("synthetic (installed below)".into());
    }
    // The 7.1 horizontal loudspeakers as emitters (SOFA azimuths, left
    // positive); the app's 7.1.4 heights map onto their nearest ones.
    let set = synth_set(&[30.0, -30.0, 0.0, 90.0, -90.0, 150.0, -150.0], &[0.0], 400);
    r.brir.install_set(set, 12);

    let mut lcg: u32 = 0x1234_5678;
    let mut noise_block = move || -> Vec<f32> {
        (0..40)
            .map(|_| {
                lcg = lcg.wrapping_mul(1664525).wrapping_add(1013904223);
                (lcg >> 8) as f32 / (1u32 << 24) as f32 - 0.5
            })
            .collect()
    };
    let pcm = noise_block();
    let event = vec![SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(40),
        size: Some([0.0, 0.0, 0.0]),
        position: Some([1.0, 0.0, 0.0]),
        sample_pos: Some(0),
        object_id: None,
    }];
    let first = r.render_frame(&pcm, 1, &event, Vec::new(), false).unwrap();
    assert_eq!(first.samples.len(), 40 * 2, "stereo out");
    assert!(
        r.virtual_bus().is_some(),
        "a BRIR source runs the virtual-speaker path"
    );
    assert_eq!(
        r.output_latency_samples(),
        BRIR_BLOCK - 1,
        "the BRIR stage's block is reported as latency"
    );
    assert_eq!(
        r.brir.bus_emitters().iter().filter(|e| e.is_none()).count(),
        1,
        "the LFE bus is direct"
    );

    let (mut e_l, mut e_r) = (0.0f32, 0.0f32);
    for i in 0..60 {
        let pcm = noise_block();
        let out = r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
        if i >= 30 {
            for s in out.samples.chunks_exact(2) {
                e_l += s[0] * s[0];
                e_r += s[1] * s[1];
            }
        }
    }
    assert!(e_r > 0.0, "the set is convolved");
    assert!(
        e_r > 1.5 * e_l,
        "a hard-right object favours the right ear through the set: L {e_l:.4} R {e_r:.4}"
    );
}

/// BRIR `auto` loads every measured orientation whenever head tracking is
/// in use, a helper source with no OSC address included; `on` and `off`
/// (front only) are kept whatever the tracking.
#[test]
fn brir_auto_follows_head_tracking_in_use_helper_sources_included() {
    use crate::binaural::HeadTrackingSource;
    use crate::binaural::brir::OrientationSelection::{All, FrontOnly};

    let control = test_support::fixture_control();
    let orientations = |choice: Option<bool>, source, address: Option<&str>| {
        let mut live = control.live.write();
        live.binaural.brir.head_tracking = choice;
        live.binaural.tracking.source = source;
        live.binaural.tracking.address = address.map(Into::into);
        cascade::brir_load_options(&live.binaural).orientations
    };
    use HeadTrackingSource::{Nx, Osc, Sony};
    assert_eq!(orientations(None, Osc, None), FrontOnly);
    assert_eq!(orientations(None, Osc, Some("  ")), FrontOnly);
    assert_eq!(orientations(None, Osc, Some("/rotation")), All);
    assert_eq!(orientations(None, Sony, None), All);
    assert_eq!(orientations(None, Nx, Some("")), All);
    assert_eq!(orientations(Some(true), Osc, None), All);
    assert_eq!(orientations(Some(false), Sony, None), FrontOnly);
    assert_eq!(orientations(Some(false), Osc, Some("/rotation")), FrontOnly);
}

/// The BRIR load-time choices the live params hold reach the loader: a
/// change of any of them is a new key, and so a reload.
#[test]
fn brir_load_options_carry_the_live_load_choices() {
    let control = test_support::fixture_control();
    let mut live = control.live.write();
    live.binaural.brir.max_length_s = 0.7;
    live.binaural.brir.tail_floor_db = 45.0;
    live.binaural.brir.room_level_db = -9.0;
    let opts = cascade::brir_load_options(&live.binaural);
    assert_eq!(opts.max_length_s, 0.7);
    assert_eq!(opts.tail_floor_db, 45.0);
    assert_eq!(opts.room_level_db, -9.0);
}

/// A renderer on the 7.1.4 layout with a resident BRIR set of the 7.1
/// horizontal loudspeakers (SOFA azimuths, left positive), selected as the
/// headphone source and reported loaded the way a real load reports it.
/// Synchronous builds when `synchronous` (an offline render).
fn brir_layout_test_renderer(synchronous: bool) -> SpatialRenderer {
    use crate::binaural::brir_stage::test_support::synth_set;

    let mut r = build_cascade_test_renderer(LiveEvaluationMode::PrecomputedCartesian, false);
    r.set_synchronous_stage_builds(synchronous);
    let path = "synthetic-7.1.sofa";
    let opts = {
        let mut live = r.control.live.write();
        live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
        live.binaural.hrir_source = crate::binaural::HrirSource::Brir(path.into());
        cascade::brir_load_options(&live.binaural)
    };
    let set = synth_set(&[0.0, 30.0, -30.0, 90.0, -90.0, 135.0, -135.0], &[0.0], 400);
    r.brir.install_set_as(path, opts, set, 12);
    r
}

/// A renderer like [`brir_layout_test_renderer`] whose resident set's
/// loudspeakers stand at `emitters` (metres, renderer frame: `x` right, `y`
/// front, `z` up): a measured room with a geometry of its own, which the
/// user's room (the fixture's `1 × 2 × 0.5`, rear 2) does not describe.
fn brir_room_test_renderer(emitters: &[[f32; 3]]) -> SpatialRenderer {
    use crate::binaural::brir_stage::test_support::synth_set_at;

    let mut r = build_cascade_test_renderer(LiveEvaluationMode::PrecomputedCartesian, false);
    r.set_synchronous_stage_builds(true);
    let path = "synthetic-room.sofa";
    let opts = {
        let mut live = r.control.live.write();
        live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
        live.binaural.hrir_source = crate::binaural::HrirSource::Brir(path.into());
        cascade::brir_load_options(&live.binaural)
    };
    // SOFA frame: `x` front, `y` left.
    let sofa: Vec<[f32; 3]> = emitters.iter().map(|&[x, y, z]| [y, -x, z]).collect();
    let set = synth_set_at(&sofa, &[0.0], 400);
    r.brir.install_set_as(path, opts, set, 12);
    r
}

/// A measured room the listener is not centred in: fronts far, sides near,
/// backs in between, four heights over the fronts and the backs. Eleven
/// loudspeakers, the stage's width less the LFE.
const ELONGATED_ROOM_EMITTERS: [[f32; 3]; 11] = [
    [0.0, 3.0, 0.0],
    [-1.5, 3.0, 0.0],
    [1.5, 3.0, 0.0],
    [-2.0, 0.0, 0.0],
    [2.0, 0.0, 0.0],
    [-1.5, -2.0, 0.0],
    [1.5, -2.0, 0.0],
    [-1.5, 3.0, 1.5],
    [1.5, 3.0, 1.5],
    [-1.5, -2.0, 1.5],
    [1.5, -2.0, 1.5],
];

/// The gains the set's topology pans a normalized position with, in layout
/// speaker order (the LFE's entry stays 0), read off the published
/// topology's model in the room it pans in.
fn brir_layout_gains(
    topology: &crate::live_params::RenderTopology,
    position: [f32; 3],
) -> Vec<f32> {
    let room = topology.room;
    let gains = topology
        .backend
        .gains_at(&crate::render_backend::RenderRequest {
            adm_position: [position[0] as f64, position[1] as f64, position[2] as f64],
            event_size: [0.0; 3],
            room_ratio: room.ratio,
            room_ratio_rear: room.rear,
            room_ratio_lower: room.lower,
            room_ratio_center_blend: room.center_blend,
            use_distance_diffuse: false,
            distance_diffuse_threshold: 1.0,
            distance_diffuse_curve: 1.0,
            diffuse_mirror_axes: crate::spatial_vbap::MirrorAxes::default(),
            distance_model: crate::spatial_vbap::DistanceModel::None,
        });
    (0..topology.num_speakers)
        .map(|speaker| {
            topology
                .backend_speaker_index_for_layout_speaker(speaker)
                .map_or(0.0, |i| gains[i])
        })
        .collect()
}

/// #803: a BRIR set's loudspeakers are panned onto in their measured room's
/// own geometry. The topology's room is derived from the set (the
/// loudspeakers' box, an estimate without corners in the file), its
/// speakers are placed in it as fractions, and the objects pan in it: an
/// object at a loudspeaker's place lands on it alone, one halfway in angle
/// between two neighbours splits evenly between them, and the user's room
/// ratio changes none of it.
#[test]
fn a_measured_room_pans_in_its_own_geometry_whatever_the_users_room() {
    let topology_in = |user_room: Option<([f32; 3], f32, f32)>| {
        let mut r = brir_room_test_renderer(&ELONGATED_ROOM_EMITTERS);
        if let Some((ratio, rear, lower)) = user_room {
            let mut live = r.control.live.write();
            live.room_ratio = ratio;
            live.room_ratio_rear = rear;
            live.room_ratio_lower = lower;
        }
        render_noise_object(&mut r, 2);
        let topology = r.control.active_topology();
        assert!(topology.brir_layout, "the topology is the set's");
        topology
    };
    let topology = topology_in(None);
    let measured = topology.measured_room.as_ref().expect("the measured room");
    assert!(measured.estimated, "no corners in a synthetic file");
    // With the user's front/rear blend: a panning policy, not a room.
    let blend = test_support::spec(SpeakerLayout::preset("7.1.4").unwrap()).room_ratio_center_blend;
    assert_eq!(
        topology.room,
        measured.ratios(blend),
        "the stage pans in the measured room"
    );
    assert_ne!(topology.room.ratio, [1.0, 2.0, 0.5], "not in the user's");
    let radius = measured.radius_m();
    let layout = &topology.speaker_layout;

    // 1. A loudspeaker's own place: all of the gain on it.
    for (i, speaker) in layout.speakers.iter().enumerate().take(11) {
        let gains = brir_layout_gains(&topology, [speaker.x, speaker.y, speaker.z]);
        let peak = gains.iter().cloned().fold(0.0f32, f32::max);
        assert!(peak > 0.0);
        for (j, g) in gains.iter().enumerate() {
            if j == i {
                assert!(
                    (g - peak).abs() < 1e-6,
                    "{}: its own gain is the peak",
                    speaker.name
                );
            } else {
                assert!(
                    g.abs() < 1e-3 * peak,
                    "{}: {} gets {g}",
                    speaker.name,
                    layout.speakers[j].name
                );
            }
        }
    }

    // 2. Halfway in angle between two neighbours, in the room's metric: an
    //    even split. The direction bisects the loudspeakers' directions in
    //    metres; the cube reading of a point along it is the inverse warp.
    let bisector = |a: usize, b: usize| {
        let unit = |p: [f32; 3]| {
            let n = (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt();
            [p[0] / n, p[1] / n, p[2] / n]
        };
        let (ua, ub) = (
            unit(ELONGATED_ROOM_EMITTERS[a]),
            unit(ELONGATED_ROOM_EMITTERS[b]),
        );
        let d = unit([ua[0] + ub[0], ua[1] + ub[1], ua[2] + ub[2]]);
        // One metre out, well inside the room.
        topology
            .room
            .inverse([d[0] / radius, d[1] / radius, d[2] / radius])
    };
    for (a, b) in [(0usize, 2usize), (4, 6), (1, 3)] {
        let gains = brir_layout_gains(&topology, bisector(a, b));
        let (ga, gb) = (gains[a], gains[b]);
        assert!(ga > 0.0 && gb > 0.0, "{a}/{b}: both play: {gains:?}");
        assert!(
            (ga - gb).abs() < 1e-3 * ga.max(gb),
            "{}/{}: an even split, got {ga} / {gb}",
            layout.speakers[a].name,
            layout.speakers[b].name
        );
        for (j, g) in gains.iter().enumerate() {
            if j != a && j != b {
                assert!(
                    g.abs() < 1e-3 * ga,
                    "{}: {g} on a bisector of others",
                    layout.speakers[j].name
                );
            }
        }
    }

    // 3. The user's room no longer plays: a cube gives the same answers.
    let cube = topology_in(Some(([1.0, 1.0, 1.0], 1.0, 1.0)));
    assert_eq!(cube.room, topology.room);
    for position in [
        [
            layout.speakers[1].x,
            layout.speakers[1].y,
            layout.speakers[1].z,
        ],
        bisector(0, 2),
        [0.3, -0.6, 0.4],
    ] {
        let (a, b) = (
            brir_layout_gains(&topology, position),
            brir_layout_gains(&cube, position),
        );
        for (ga, gb) in a.iter().zip(&b) {
            assert!((ga - gb).abs() < 1e-6, "{position:?}: {a:?} vs {b:?}");
        }
    }
}

/// The per-frame render reads the room off the topology too: with the
/// user's room stretched to an absurd depth, an object at a loudspeaker's
/// place still feeds that loudspeaker's bus alone.
#[test]
fn a_measured_rooms_buses_ignore_the_users_room_per_frame() {
    let mut r = brir_room_test_renderer(&ELONGATED_ROOM_EMITTERS);
    {
        let mut live = r.control.live.write();
        live.room_ratio = [1.0, 5.0, 1.0];
        live.room_ratio_rear = 5.0;
    }
    render_noise_object(&mut r, 2);
    let topology = r.control.active_topology();
    assert!(topology.brir_layout);
    // The front-left loudspeaker's place in the cube.
    let fl = &topology.speaker_layout.speakers[1];
    assert_eq!(fl.name, "FL");
    let position = [fl.x as f64, fl.y as f64, fl.z as f64];
    drop(topology);

    let mut lcg: u32 = 0x1234_5678;
    let mut noise_block = move || -> Vec<f32> {
        (0..40)
            .map(|_| {
                lcg = lcg.wrapping_mul(1664525).wrapping_add(1013904223);
                (lcg >> 8) as f32 / (1u32 << 24) as f32 - 0.5
            })
            .collect()
    };
    let event = vec![SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(40),
        size: Some([0.0, 0.0, 0.0]),
        position: Some(position),
        sample_pos: Some(0),
        object_id: None,
    }];
    let mut energy = vec![0.0f32; 12];
    for i in 0..40 {
        let pcm = noise_block();
        let events: &[SpatialChannelEvent] = if i == 0 { &event } else { &[] };
        r.render_frame(&pcm, 1, events, Vec::new(), false).unwrap();
        if i >= 20 {
            let (bus, buses) = r.virtual_bus().expect("a cascaded frame");
            for frame in bus.chunks(buses) {
                for (e, s) in energy.iter_mut().zip(frame) {
                    *e += s * s;
                }
            }
        }
    }
    let total: f32 = energy.iter().sum();
    assert!(total > 0.0);
    // The bands read a precomputed cartesian table, interpolated between
    // its cells: a sliver reaches the neighbours. In the user's room the
    // depth would be stretched fivefold and the fronts would take most.
    assert!(energy[1] > 0.99 * total, "FL alone: {energy:?}");

    // The cascade's virtual speakers stand where the stage pans onto them:
    // the room fractions warped with the measured room point at the
    // emitters (a cube reading of a fraction would not: the heights of an
    // elongated room read 15° too high), so the BRIR stage maps each bus
    // to its own emitter and the HRTF stage, on another set, would convolve
    // the right direction.
    let speakers = &r.speaker_stage.virtual_speakers;
    for (i, e) in ELONGATED_ROOM_EMITTERS.iter().enumerate() {
        let p = speakers.bin_pos[i];
        let az = |x: f64, y: f64| x.atan2(y).to_degrees();
        let el = |x: f64, y: f64, z: f64| z.atan2((x * x + y * y).sqrt()).to_degrees();
        let (want_az, want_el) = (
            az(e[0] as f64, e[1] as f64),
            el(e[0] as f64, e[1] as f64, e[2] as f64),
        );
        let (got_az, got_el) = (az(p[0], p[1]), el(p[0], p[1], p[2]));
        assert!(
            (got_az - want_az).abs() < 0.05 && (got_el - want_el).abs() < 0.05,
            "bus {i}: virtual speaker at {got_az:.1}/{got_el:.1}, emitter at {want_az:.1}/{want_el:.1}"
        );
    }
    assert_eq!(
        &r.brir.bus_emitters()[..11],
        &(0..11).map(Some).collect::<Vec<_>>()[..],
        "each bus on its own emitter"
    );
}

/// A hard-right noise object for the BRIR layout tests: `frames` blocks of
/// 40 samples, the stereo energy of the last half returned as `(L, R)`.
fn render_noise_object(r: &mut SpatialRenderer, frames: usize) -> (f32, f32) {
    let mut lcg: u32 = 0x1234_5678;
    let mut noise_block = move || -> Vec<f32> {
        (0..40)
            .map(|_| {
                lcg = lcg.wrapping_mul(1664525).wrapping_add(1013904223);
                (lcg >> 8) as f32 / (1u32 << 24) as f32 - 0.5
            })
            .collect()
    };
    let event = vec![SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(40),
        size: Some([0.0, 0.0, 0.0]),
        position: Some([1.0, 0.0, 0.0]),
        sample_pos: Some(0),
        object_id: None,
    }];
    let (mut e_l, mut e_r) = (0.0f32, 0.0f32);
    for i in 0..frames {
        let pcm = noise_block();
        let events: &[SpatialChannelEvent] = if i == 0 { &event } else { &[] };
        let out = r.render_frame(&pcm, 1, events, Vec::new(), false).unwrap();
        if i >= frames / 2 {
            for s in out.samples.as_chunks::<2>().0 {
                e_l += s[0] * s[0];
                e_r += s[1] * s[1];
            }
        }
    }
    (e_l, e_r)
}

/// `reset_runtime_state` erases the previous stream on the headphones too:
/// after a seek, silence in is silence out, with nothing of the previous
/// stream's early reflections, late reverb or measured room ringing on.
#[test]
fn a_reset_leaves_nothing_of_either_room() {
    let synthetic_room = || {
        let mut r = build_cascade_test_renderer(LiveEvaluationMode::PrecomputedCartesian, false);
        r.set_synchronous_stage_builds(true);
        {
            let mut live = r.control.live.write();
            live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
            live.binaural.mode = crate::live_params::BinauralMode::Direct;
            live.binaural.hrir_source = crate::binaural::HrirSource::SafKemar;
            live.binaural.reflections.enabled = true;
            live.binaural.reverb.enabled = true;
            live.binaural.reverb.level = 0.5;
            live.binaural.reverb.rt60_s = 1.0;
        }
        r
    };
    for (what, mut r) in [
        ("reflections and reverb", synthetic_room()),
        ("a measured room", brir_layout_test_renderer(true)),
    ] {
        let (e_l, e_r) = render_noise_object(&mut r, 60);
        assert!(e_l + e_r > 0.0, "{what}: the stream sounds");
        r.reset_runtime_state();
        let pcm = vec![0.0f32; 40];
        // A quarter of a second: the 1 s reverb would still ring here.
        for block in 0..300 {
            let out = r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
            assert!(
                out.samples.iter().all(|&v| v == 0.0),
                "{what}: block {block} after the reset still carries the previous stream"
            );
        }
    }
}

/// With a BRIR source on the headphones, the render pans onto the set's own
/// loudspeakers, not the editable layout: the topology is rebuilt on them
/// (offline, on the frame that selects the set), bus `n` is emitter `n`, the
/// LFE bus is direct, and the editable layout is left as it was. Back on an
/// HRTF source, or on the speakers, the editable layout renders again.
#[test]
fn a_brir_set_renders_on_its_own_loudspeakers() {
    let mut r = brir_layout_test_renderer(true);
    let editable = r.control.editable_layout();
    assert!(
        r.control.render_layout_outdated(),
        "a resident set the render uses outdates the editable layout's topology"
    );

    let (e_l, e_r) = render_noise_object(&mut r, 60);
    let topology = r.control.active_topology();
    assert!(topology.brir_layout, "the topology is the set's");
    let names: Vec<&str> = topology.speaker_layout.speaker_names();
    assert_eq!(names, ["C", "FL", "FR", "SL", "SR", "BL", "BR", "LFE"]);
    assert_eq!(
        r.brir.bus_emitters(),
        &[
            Some(0),
            Some(1),
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
            // The LFE, then the stage's 4 unused channels: direct buses.
            None,
            None,
            None,
            None,
            None,
        ],
        "one bus per emitter, in the set's order"
    );
    assert!(!r.control.render_layout_outdated());
    assert_eq!(
        r.control.editable_layout(),
        editable,
        "the editable layout is never replaced"
    );
    assert!(
        e_r > 1.5 * e_l,
        "a hard-right object favours the right ear through the set: L {e_l:.4} R {e_r:.4}"
    );

    // Another source: the editable layout renders again.
    r.control.live.write().binaural.hrir_source = crate::binaural::HrirSource::Synthetic;
    render_noise_object(&mut r, 2);
    let topology = r.control.active_topology();
    assert!(!topology.brir_layout);
    assert_eq!(topology.speaker_layout, editable);

    // The set again, then the speakers: the physical layout, whatever the
    // headphone source.
    r.control.live.write().binaural.hrir_source =
        crate::binaural::HrirSource::Brir("synthetic-7.1.sofa".into());
    render_noise_object(&mut r, 2);
    assert!(r.control.active_topology().brir_layout);
    r.control.live.write().binaural.output_mode = crate::live_params::OutputMode::SpeakerArray;
    assert!(r.control.render_layout_outdated());
    let pcm = vec![0.0f32; 40];
    r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
    let topology = r.control.active_topology();
    assert!(!topology.brir_layout);
    assert_eq!(topology.speaker_layout, editable);
}

/// The editable layout's per-speaker rows (gain, mute, delay) belong to its
/// speakers: on a BRIR set's loudspeakers none applies — every row muted,
/// the set still sounds — while the HRTF virtual room still honours them.
#[test]
fn the_editable_layouts_speaker_rows_do_not_apply_to_a_brir_set() {
    let mute_every_row = |r: &SpatialRenderer| {
        {
            let mut live = r.control.live.write();
            for idx in 0..12 {
                live.speakers.entry(idx).or_default().muted = true;
            }
        }
        r.control.mark_speaker_params_dirty();
    };

    let mut r = brir_layout_test_renderer(true);
    mute_every_row(&r);
    let (e_l, e_r) = render_noise_object(&mut r, 60);
    assert!(r.control.active_topology().brir_layout);
    assert!(
        e_l + e_r > 0.0,
        "the set's loudspeakers ignore the editable layout's mutes"
    );

    let mut r = build_cascade_test_renderer(LiveEvaluationMode::PrecomputedCartesian, false);
    r.control.live.write().binaural.output_mode = crate::live_params::OutputMode::Binaural;
    r.control.live.write().binaural.mode = crate::live_params::BinauralMode::Cascaded;
    mute_every_row(&r);
    let (e_l, e_r) = render_noise_object(&mut r, 60);
    assert_eq!(
        e_l + e_r,
        0.0,
        "the HRTF virtual room is the editable layout, rows included"
    );
}

/// Bands built for a BRIR set are headphone-only: on a switch to the
/// speakers, until the speaker layout's bands are installed, the speaker
/// path is silent rather than sending the set's buses to the wrong outputs.
#[test]
fn the_speaker_path_is_silent_while_a_brir_sets_bands_are_installed() {
    let mut r = brir_layout_test_renderer(false);
    let plan = r.control.prepare_topology_rebuild().expect("plan");
    assert!(plan.brir_layout);
    let topology = plan.build_topology().unwrap();
    r.control.publish_topology(topology);
    r.prepare_speaker_stage().unwrap();
    assert!(
        r.speaker_stage
            .installed_topology()
            .is_some_and(|t| t.brir_layout)
    );

    r.control.live.write().binaural.output_mode = crate::live_params::OutputMode::SpeakerArray;
    let pcm = vec![0.5f32; 40];
    let event = vec![SpatialChannelEvent {
        channel_idx: 0,
        is_bed: false,
        gain_db: Some(0.0),
        ramp_length: Some(40),
        size: Some([0.0, 0.0, 0.0]),
        position: Some([1.0, 0.0, 0.0]),
        sample_pos: Some(0),
        object_id: None,
    }];
    let out = r.render_frame(&pcm, 1, &event, Vec::new(), false).unwrap();
    assert!(!out.samples.is_empty());
    assert!(
        out.samples.iter().all(|&s| s == 0.0),
        "no BRIR bus reaches a physical speaker"
    );
}

/// A set whose loudspeakers (with the LFE) outnumber the channels the
/// renderer was opened with cannot replace the layout: it is reported, and
/// the render stays on the editable layout (the nearest-emitter mapping).
#[test]
fn a_brir_set_wider_than_the_renderer_keeps_the_editable_layout() {
    use crate::binaural::brir_stage::test_support::synth_set;

    let mut r = build_cascade_test_renderer(LiveEvaluationMode::PrecomputedCartesian, false);
    r.set_synchronous_stage_builds(true);
    let path = "synthetic-wide.sofa";
    let opts = {
        let mut live = r.control.live.write();
        live.binaural.output_mode = crate::live_params::OutputMode::Binaural;
        live.binaural.hrir_source = crate::binaural::HrirSource::Brir(path.into());
        cascade::brir_load_options(&live.binaural)
    };
    // 12 emitters + the LFE: one more than the 7.1.4 renderer's 12 channels.
    let azimuths: Vec<f32> = (0..12).map(|i| i as f32 * 30.0).collect();
    r.brir
        .install_set_as(path, opts, synth_set(&azimuths, &[0.0], 400), 12);
    let error = r.control.brir_layout().expect_err("too wide");
    assert!(error.contains("13 virtual speakers"), "{error}");
    assert!(!r.control.render_layout_outdated());
    render_noise_object(&mut r, 2);
    assert!(!r.control.active_topology().brir_layout);
}

/// A set landing makes the next rebuild another layout, whatever asked for
/// it: an evaluation-only one (which does not bump the geometry) must not
/// reuse the editable layout's gain model for the set's loudspeakers.
#[test]
fn a_rebuild_onto_a_brir_set_never_reuses_the_editable_layouts_model() {
    let r = brir_layout_test_renderer(false);
    let current = r.control.active_topology();
    assert!(!current.brir_layout);
    let plan = r.control.prepare_topology_rebuild().expect("plan");
    assert!(plan.brir_layout);
    let topology = plan
        .build_topology_reusing(Some(&current))
        .expect("the set's layout gets a gain model of its own");
    assert!(topology.brir_layout);
    assert_eq!(topology.num_speakers, 8);
}

/// A real-time host with no OSC listener still moves onto a set's
/// loudspeakers: the renderer's own follower rebuilds the topology off the
/// render thread. While a host claims the rebuilds, it stands down.
#[test]
fn a_real_time_host_without_osc_moves_onto_the_brir_set() {
    let render_until =
        |r: &mut SpatialRenderer, secs: f32, done: &dyn Fn(&SpatialRenderer) -> bool| {
            let pcm = vec![0.0f32; 40];
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f32(secs);
            while std::time::Instant::now() < deadline {
                r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
                if done(r) {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            false
        };

    let mut r = brir_layout_test_renderer(false);
    assert!(
        render_until(&mut r, 5.0, &|r| r.control.active_topology().brir_layout),
        "the follower publishes the set's layout"
    );
    assert!(!r.control.render_layout_outdated());

    let mut r = brir_layout_test_renderer(false);
    r.control.set_relayout_by_host(true);
    assert!(
        !render_until(&mut r, 0.5, &|r| r.control.active_topology().brir_layout),
        "a host that claims the rebuilds is left to do them"
    );
    assert!(r.control.render_layout_outdated());
}
