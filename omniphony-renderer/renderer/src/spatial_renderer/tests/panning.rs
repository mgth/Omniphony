//! Where a position pans on a given layout.

use super::*;

/// A layout without back floor speakers (5.1.4-style: sides + four tops) must
/// still render content placed at the back floor corners — the direction sits
/// outside the speaker hull (below the SL↔TBL / SR↔TBR faces) and must fold
/// onto the closest hull face, never to silence (issue #169). Mirrors the field
/// config: precomputed cartesian table, zero-length ramp, steady state.
#[test]
fn back_floor_position_renders_on_layout_without_back_speakers() {
    const LAYOUT_5_1_4: &str = r#"
radius_m: 1.0
speakers:
- { name: FL,  coord_mode: cartesian, x: -1.0, y:  1.0, z: 0.0, spatialize: true }
- { name: FR,  coord_mode: cartesian, x:  1.0, y:  1.0, z: 0.0, spatialize: true }
- { name: C,   coord_mode: cartesian, x:  0.0, y:  1.0, z: 0.0, spatialize: true }
- { name: LFE, coord_mode: cartesian, x:  1.0, y:  1.0, z: -1.0, spatialize: false }
- { name: SL,  coord_mode: cartesian, x: -1.0, y:  0.0, z: 0.0, spatialize: true }
- { name: SR,  coord_mode: cartesian, x:  1.0, y:  0.0, z: 0.0, spatialize: true }
- { name: TFL, coord_mode: cartesian, x: -1.0, y:  1.0, z: 1.0, spatialize: true }
- { name: TFR, coord_mode: cartesian, x:  1.0, y:  1.0, z: 1.0, spatialize: true }
- { name: TBL, coord_mode: cartesian, x: -1.0, y: -1.0, z: 1.0, spatialize: true }
- { name: TBR, coord_mode: cartesian, x:  1.0, y: -1.0, z: 1.0, spatialize: true }
"#;

    fn build() -> SpatialRenderer {
        SpatialRenderer::new(RendererSpec {
            el_res_deg: 90,
            spread_resolution: 0.25,
            table_mode: VbapTableMode::Cartesian {
                x_size: 63,
                y_size: 63,
                z_size: 16,
                z_neg_size: 0,
            },
            distance_model: DistanceModel::None,
            room_ratio: [2.0, 2.0, 1.0],
            room_ratio_rear: 1.0,
            room_ratio_lower: 0.466667,
            room_ratio_center_blend: 0.5,
            use_loudness: true,
            distance_diffuse: true,
            cartesian_default_x_size: 63,
            cartesian_default_y_size: 63,
            cartesian_default_z_size: 16,
            cartesian_default_z_neg_size: 0,
            ..test_support::spec(SpeakerLayout::from_yaml_str(LAYOUT_5_1_4).unwrap())
        })
        .unwrap()
    }

    let pcm: Vec<f32> = (0..40)
        .map(|i| if i % 2 == 0 { 0.5 } else { -0.5 })
        .collect();
    // Steady-state per-speaker peaks: apply the event, then measure a second
    // frame so a ramp (if any) cannot mask a zero steady-state gain.
    let peaks_at = |pos: [f64; 3]| -> Vec<f32> {
        let event = vec![SpatialChannelEvent {
            channel_idx: 0,
            is_bed: false,
            gain_db: Some(0.0),
            ramp_length: Some(0),
            size: None,
            position: Some(pos),
            sample_pos: Some(0),
            object_id: None,
        }];
        let mut r = build();
        r.render_frame(&pcm, 1, &event, Vec::new(), false).unwrap();
        let out = r.render_frame(&pcm, 1, &[], Vec::new(), false).unwrap();
        let n = 10usize;
        let mut peaks = vec![0.0f32; n];
        for (k, &s) in out.samples.iter().enumerate() {
            let c = k % n;
            peaks[c] = peaks[c].max(s.abs());
        }
        peaks
    };

    // Control: the exact side position renders on SL.
    let side = peaks_at([-1.0, 0.0, 0.0]);
    assert!(
        side[4] > 1e-3,
        "side-left content must render on SL (peaks {side:?})"
    );

    // Back floor corners: outside the hull; must fold onto the nearest face
    // (side surround and/or top back of that side), never to silence.
    for (pos, near) in [
        ([-1.0f64, -1.0, 0.0], [4usize, 8]), // SL / TBL
        ([1.0, -1.0, 0.0], [5, 9]),          // SR / TBR
    ] {
        let peaks = peaks_at(pos);
        let near_peak = near.iter().map(|&c| peaks[c]).fold(0.0f32, f32::max);
        let total: f32 = peaks.iter().sum();
        assert!(
            near_peak > 1e-3,
            "back-floor content at {pos:?} must fold onto the near speakers (peaks {peaks:?})"
        );
        assert!(
            near_peak >= total * 0.5,
            "back-floor fold at {pos:?} should stay local (peaks {peaks:?})"
        );
    }
}

/// The gains the published topology's model pans a normalized position with,
/// in layout speaker order (the LFE's entry stays 0), in the fixture's room.
fn topology_gains(topology: &crate::live_params::RenderTopology, position: [f32; 3]) -> Vec<f32> {
    let gains = topology
        .backend
        .gains_at(&crate::render_backend::RenderRequest {
            adm_position: [position[0] as f64, position[1] as f64, position[2] as f64],
            event_size: [0.0; 3],
            room_ratio: [1.0, 2.0, 0.5],
            room_ratio_rear: 2.0,
            room_ratio_lower: 0.5,
            room_ratio_center_blend: 0.0,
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

/// The convex hull split every planar face of a layout — the rear quad, the
/// ceiling — along a diagonal picked by its tie-breaking jitter, so an object
/// dead centre at the rear of a 9.1.6 played 0.81 / 0.30 on the two backs
/// and a position's mirror image did not get the mirrored gains. Each such
/// face is now fanned around a virtual centre
/// (`spatial_vbap::vbap_native::Triangulation`): a position and its mirror
/// across the median plane pan alike, and a position on that plane plays
/// each left/right pair alike.
#[test]
fn a_position_and_its_mirror_pan_alike_across_planar_faces() {
    let probes: [[f32; 3]; 12] = [
        [0.4, -0.9, 0.0],
        [0.4, -0.9, 0.5],
        [0.0, -0.9, 0.5],
        [0.3, 0.2, 0.95],
        [0.0, -0.3, 0.9],
        [0.0, 0.0, 1.0],
        [0.0, 0.3, 0.9],
        [0.9, 0.0, 0.7],
        [0.4, 0.95, 0.6],
        [0.6, -0.6, 0.8],
        [0.2, -1.0, 0.3],
        [0.5, -0.5, -0.4],
    ];
    let mirror = |name: &str| -> String {
        if let Some(stem) = name.strip_suffix('L') {
            format!("{stem}R")
        } else if let Some(stem) = name.strip_suffix('R') {
            format!("{stem}L")
        } else {
            name.to_string()
        }
    };
    for preset in ["7.1.4", "9.1.6"] {
        let layout = SpeakerLayout::preset(preset).unwrap();
        let r = SpatialRenderer::new(test_support::spec(layout)).unwrap();
        let control = r.renderer_control();
        let topology = control.active_topology();
        let names: Vec<&str> = topology
            .speaker_layout
            .speakers
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        let index_of = |name: &str| {
            names
                .iter()
                .position(|n| *n == name)
                .unwrap_or_else(|| panic!("{preset} has no {name}"))
        };
        for p in probes {
            let g = topology_gains(&topology, p);
            let m = topology_gains(&topology, [-p[0], p[1], p[2]]);
            for (i, name) in names.iter().enumerate() {
                let j = index_of(&mirror(name));
                assert!(
                    (g[i] - m[j]).abs() < 1e-4,
                    "{preset} {p:?}: {name} {} vs {} {} on the mirror",
                    g[i],
                    names[j],
                    m[j]
                );
            }
        }
        // Dead centre at the rear, half way up: the rear face's four
        // loudspeakers, each left/right pair alike.
        let g = topology_gains(&topology, [0.0, -0.9, 0.5]);
        for (left, right) in [("BL", "BR"), ("TBL", "TBR")] {
            let (l, r) = (g[index_of(left)], g[index_of(right)]);
            assert!(
                (l - r).abs() < 1e-4 && l > 0.1,
                "{preset}: {left} {l} vs {right} {r}"
            );
        }
    }
}

/// With ±90° sides and no rear speakers, the default 5.1 table used to
/// contain an entire silent half-plane. Exercise the PCM output, including
/// the non-spatial LFE slot, for a moving object and elevated rear tones.
#[test]
#[cfg(not(feature = "saf_vbap"))]
fn flat_surround_table_preserves_rear_objects() {
    let layout = SpeakerLayout::from_yaml_str(
        r#"
radius_m: 1.0
speakers:
- { name: FL,  coord_mode: cartesian, x: -1, y: 1, z:  0, spatialize: true }
- { name: FR,  coord_mode: cartesian, x:  1, y: 1, z:  0, spatialize: true }
- { name: C,   coord_mode: cartesian, x:  0, y: 1, z:  0, spatialize: true }
- { name: LFE, coord_mode: cartesian, x:  1, y: 1, z: -1, spatialize: false }
- { name: SL,  coord_mode: cartesian, x: -1, y: 0, z:  0, spatialize: true }
- { name: SR,  coord_mode: cartesian, x:  1, y: 0, z:  0, spatialize: true }
"#,
    )
    .unwrap();
    let mut r = SpatialRenderer::new(RendererSpec {
        distance_model: DistanceModel::None,
        spread_resolution: 0.25,
        room_ratio: [1.0; 3],
        room_ratio_rear: 1.0,
        ..test_support::spec(layout)
    })
    .unwrap();
    let pcm = [0.25, -0.25].repeat(64);
    for z in [0.0, 1.0] {
        for az in (90..=270).step_by(5) {
            let (x, y) = (az as f64).to_radians().sin_cos();
            let event = SpatialChannelEvent {
                channel_idx: 0,
                is_bed: false,
                gain_db: Some(0.0),
                ramp_length: Some(0),
                size: None,
                position: Some([x, y, z]),
                sample_pos: Some(0),
                object_id: None,
            };
            r.render_frame(&pcm, 1, &[event], vec![], false).unwrap();
            // Let the initial output fade settle before measuring the sweep.
            if az == 90 {
                for _ in 0..8 {
                    r.render_frame(&pcm, 1, &[], vec![], false).unwrap();
                }
            }
            let out = r.render_frame(&pcm, 1, &[], vec![], false).unwrap();
            assert_eq!(out.samples.len(), pcm.len() * 6);
            for frame in out.samples.chunks_exact(6) {
                let power = frame.iter().map(|s| s * s).sum::<f32>() / 0.25_f32.powi(2);
                assert!(
                    (0.95..=1.01).contains(&power),
                    "az={az} z={z} power={power}"
                );
                assert_eq!(frame[3], 0.0);
                assert!(frame[4].abs().max(frame[5].abs()) > 0.12);
            }
        }
    }
}
