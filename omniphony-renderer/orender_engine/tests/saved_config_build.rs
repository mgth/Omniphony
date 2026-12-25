//! What a renderer is built with for the configs a Save writes: the topology,
//! the live grid, the facts a rebuild reuses and the gains. The expected
//! values were taken at 8990954d, where the build still read the section by
//! itself before the option registry seeded the live settings: whichever way
//! the renderer is built, a config the application saved renders as it did.
//!
//! `data/saved_config_build.txt` holds them, one block per config. Numbers
//! are compared within a tolerance, for the platforms' math libraries.

use orender_engine::renderer_build::{
    HostBuildOptions, build_spatial_renderer, seed_runtime_state_from_render_config,
};
use renderer::config::Config;
use renderer::evaluation_grid::{EvaluationGrid, settle_config};
use renderer::live_params::RendererControl;
use renderer::render_backend::RenderRequest;
use renderer::spatial_renderer::SpatialRenderer;
use renderer::speaker_layout::{Speaker, SpeakerLayout};
use std::fmt::Write;

const HINT: bridge_api::RVbapCartesianDefaults = bridge_api::RVbapCartesianDefaults {
    x_size: 9,
    y_size: 9,
    z_size: 5,
    z_neg_size: 0,
    allow_negative_z: false,
};
const PREFERRED: bridge_api::RVbapTableMode = bridge_api::RVbapTableMode::Cartesian;

/// A boot as a host makes it: the grid settled against the bridge's hint,
/// the renderer built, the live state seeded.
fn boot(config: &Config, layout: SpeakerLayout) -> SpatialRenderer {
    let mut render = config.render.clone().expect("a render section");
    settle_config(&mut render, EvaluationGrid::from_hint(HINT, PREFERRED));
    let renderer = build_spatial_renderer(
        &HostBuildOptions::default(),
        layout,
        48_000,
        HINT,
        PREFERRED,
        Some(&render),
    )
    .expect("renderer");
    seed_runtime_state_from_render_config(&renderer.renderer_control(), Some(&render));
    renderer
}

/// The config a Save writes of a session started on `yaml`, loaded again.
fn saved(yaml: &str, layout: &SpeakerLayout) -> Config {
    let mut config: Config = serde_yaml_ng::from_str(yaml).expect("config");
    let renderer = boot(&config, layout.clone());
    runtime_control::persist::store_live_into_config(
        &renderer.renderer_control(),
        None,
        &mut config,
    );
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("config.yaml");
    config.save(&path).expect("save");
    Config::load(&path).expect("load")
}

/// The build in words and numbers, one fact a line.
fn describe(control: &RendererControl) -> String {
    let live = control.live.read();
    let topology = control.active_topology();
    let vbap = control
        .backend_rebuild_params()
        .and_then(|params| params.vbap)
        .expect("a VBAP build");
    let mut out = String::new();
    let mut line = |text: std::fmt::Arguments| writeln!(out, "{text}").expect("a string");
    line(format_args!(
        "backend {} evaluated {:?}",
        topology.backend.backend_id(),
        topology.backend.evaluation_mode()
    ));
    line(format_args!("grid {:?}", topology.grid.expect("a grid")));
    let polar = &live.evaluation.polar;
    line(format_args!(
        "polar {} {} {} {}",
        polar.azimuth_values, polar.elevation_values, polar.distance_res, polar.distance_max
    ));
    line(format_args!("steps {vbap:?}"));
    line(format_args!("room {:?}", topology.room));
    line(format_args!("distance {:?}", topology.distance));
    line(format_args!(
        "gain {} auto {} loudness {} interpolated {}",
        live.master_gain,
        live.options.auto_gain,
        live.options.use_loudness,
        live.evaluation.position_interpolation
    ));
    let distance = topology.distance;
    for (adm_position, event_size) in [
        ([0.0, 1.0, 0.0], [0.0; 3]),
        ([0.3, 0.4, 0.2], [0.0; 3]),
        ([-0.7, -0.5, 0.9], [0.4; 3]),
        ([0.8, 0.1, -0.6], [0.0; 3]),
    ] {
        let gains = topology.backend.gains_at(&RenderRequest {
            adm_position,
            event_size,
            room_ratio: topology.room.ratio,
            room_ratio_rear: topology.room.rear,
            room_ratio_lower: topology.room.lower,
            room_ratio_center_blend: topology.room.center_blend,
            use_distance_diffuse: distance.diffuse,
            distance_diffuse_threshold: distance.diffuse_threshold,
            distance_diffuse_curve: distance.diffuse_curve,
            diffuse_mirror_axes: distance.diffuse_mirror_axes,
            distance_model: distance.model,
        });
        let gains: Vec<String> = gains.iter().map(|gain| format!("{gain:.5}")).collect();
        line(format_args!("at {adm_position:?}: {}", gains.join(" ")));
    }
    out
}

/// The same words, and the same numbers but for a rounding.
fn same(built: &str, expected: &str) -> bool {
    let tokens = |text: &str| -> Vec<String> {
        text.split(|c: char| c.is_whitespace() || ",[]:{}()".contains(c))
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let (built, expected) = (tokens(built), tokens(expected));
    built.len() == expected.len()
        && built.iter().zip(&expected).all(|(a, b)| {
            a == b
                || matches!(
                    (a.parse::<f32>(), b.parse::<f32>()),
                    (Ok(a), Ok(b)) if (a - b).abs() <= 1e-4
                )
        })
}

const CONFIGS: &[(&str, &str)] = &[
    ("defaults", "render: {}\n"),
    (
        "polar",
        "render:\n  render_evaluation_mode: precomputed_polar\n  vbap_allow_negative_z: true\n  \
         vbap_azimuth_resolution: 100\n  vbap_elevation_resolution: 45\n  vbap_distance_res: 5\n  \
         vbap_distance_max: 3.0\n",
    ),
    (
        "cartesian",
        "render:\n  render_evaluation_mode: precomputed_cartesian\n  \
         evaluation_cartesian_x_size: 7\n  evaluation_cartesian_y_size: 6\n  \
         evaluation_cartesian_z_size: 4\n  evaluation_cartesian_z_neg_size: 2\n  \
         vbap_allow_negative_z: true\n  render_evaluation_position_interpolation: false\n",
    ),
    (
        "realtime",
        "render:\n  render_evaluation_mode: realtime\n  evaluation_object_size_intervals: 2\n",
    ),
    (
        "room and distance",
        "render:\n  render_evaluation_mode: realtime\n  room_ratio: '1.0,1.5,0.7'\n  \
         room_ratio_rear: 1.2\n  room_ratio_lower: 0.3\n  room_ratio_center_blend: 0.2\n  \
         vbap_distance_model: linear\n  distance_diffuse: true\n  \
         distance_diffuse_threshold: 0.5\n  distance_diffuse_curve: 2.0\n",
    ),
    (
        "metrics",
        "render:\n  vbap_distance_model: quadratic\n  distance_model_metric: chebyshev\n  \
         distance_diffuse: true\n  distance_diffuse_metric: chebyshev\n  \
         distance_diffuse_mirror_axes: z\n",
    ),
    (
        "gains",
        "render:\n  master_gain: -6.0\n  auto_gain: true\n  use_loudness: true\n",
    ),
    (
        "spread",
        "render:\n  vbap_spread_min: 0.1\n  vbap_spread_max: 0.6\n  spread_from_distance: true\n  \
         spread_distance_range: 1.5\n  spread_distance_curve: 2.0\n",
    ),
    (
        "backend",
        "render:\n  render_backend: hybrid\n  hybrid_external_backend: experimental_distance\n  \
         hybrid_internal_backend: vbap\n  hybrid_curve_smoothing: 0.5\n  hybrid_metric: spherical\n  \
         render_evaluation_mode: realtime\n",
    ),
];

#[test]
fn a_saved_config_builds_what_it_built_before() {
    let layout = SpeakerLayout::preset("7.1.4").expect("preset layout");
    // Two loudspeakers to pan between cannot be triangulated: the directional fallback.
    let pair = SpeakerLayout::from_speakers(vec![
        Speaker::new("L", -30.0, 0.0),
        Speaker::new("R", 30.0, 0.0),
        Speaker::new_with_spatialize("LFE", 0.0, 0.0, false),
    ])
    .expect("a pair");
    let mut built = String::new();
    for (name, yaml) in CONFIGS {
        let renderer = boot(&saved(yaml, &layout), layout.clone());
        built += &format!("== {name}\n{}", describe(&renderer.renderer_control()));
    }
    for (name, yaml) in [CONFIGS[0], CONFIGS[3]] {
        let renderer = boot(&saved(yaml, &pair), pair.clone());
        built += &format!(
            "== {name}, two loudspeakers\n{}",
            describe(&renderer.renderer_control())
        );
    }
    let expected = include_str!("data/saved_config_build.txt");
    let blocks = |text: &str| -> Vec<String> { text.split("== ").map(str::to_owned).collect() };
    let (built, expected) = (blocks(&built), blocks(expected));
    assert_eq!(built.len(), expected.len(), "configs");
    for (built, expected) in built.iter().zip(&expected) {
        assert!(
            same(built, expected),
            "built\n{built}\nexpected\n{expected}"
        );
    }
}
