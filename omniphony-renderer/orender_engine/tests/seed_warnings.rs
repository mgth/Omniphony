//! What the log says of a config.yaml value outside what its option accepts:
//! one line for the option, naming the value the renderer ends on, whatever
//! the boot and the profile switch seed twice or settle afterwards.
//!
//! A test binary of its own, with one test: the logger is the process's.

use orender_engine::renderer_build::{
    HostBuildOptions, apply_render_config_live, build_spatial_renderer,
    seed_runtime_state_from_render_config,
};
use renderer::config::{Config, RenderConfig};
use renderer::live_params::RendererControl;
use renderer::speaker_layout::SpeakerLayout;

/// The messages logged by `run` about a config value.
fn warnings(run: impl FnOnce()) -> Vec<String> {
    let last = live_log::records_since(0).last().map_or(0, |r| r.seq);
    run();
    live_log::records_since(last)
        .into_iter()
        .map(|record| record.message)
        .filter(|message| message.starts_with("config: "))
        .collect()
}

fn used(control: &RendererControl, key: &str) -> serde_json::Value {
    let spec = renderer::options::find(key).expect("a registry row");
    (spec.get_json)(&control.live.read())
}

#[test]
fn a_value_out_of_range_is_logged_once_with_the_value_in_use() {
    live_log::init_logger(log::LevelFilter::Warn, false).expect("the only logger");
    for (key, value, saved, expected) in [
        ("drc_weight", "-.inf", "-inf", 1.0),
        ("drc_weight", ".nan", "NaN", 1.0),
        ("drc_weight", "7", "7", 1.0),
        // Seeded before the first rebuild and again with the rest.
        ("hybrid_curve_smoothing", "2", "2", 1.0),
        ("distance_diffuse_curve", ".nan", "NaN", 1.0),
        ("distance_diffuse_threshold", "1e12", "1000000000000", 100.0),
        ("auto_gain_ceiling_db", ".nan", "NaN", -1.0),
        ("auto_gain_ceiling_db", "3", "3", 0.0),
        ("sample_ramp_stride", "4000", "4000", 32.0),
    ] {
        let yaml = format!("render:\n  {key}: {value}\n");
        let config: Config = serde_yaml_ng::from_str(&yaml).expect("config");
        let render = config.render.expect("a section");
        let line = |used: &serde_json::Value| {
            format!("config: {key} = {saved} is outside what the option accepts; using {used}")
        };

        let mut control = None;
        let logged = warnings(|| control = Some(boot(&render)));
        let control = control.expect("booted");
        assert_eq!(used(&control, key).as_f64(), Some(expected), "{yaml}");
        assert_eq!(logged, [line(&used(&control, key))], "a boot on\n{yaml}");

        // A switch away from the section, then into it.
        let away = warnings(|| {
            apply_render_config_live(&control, &RenderConfig::default()).expect("switch")
        });
        assert_eq!(away, Vec::<String>::new());
        let logged = warnings(|| apply_render_config_live(&control, &render).expect("switch"));
        assert_eq!(used(&control, key).as_f64(), Some(expected), "{yaml}");
        assert_eq!(logged, [line(&used(&control, key))], "a switch to\n{yaml}");
    }
}

fn boot(render: &RenderConfig) -> std::sync::Arc<RendererControl> {
    let renderer = build_spatial_renderer(
        &HostBuildOptions::default(),
        SpeakerLayout::preset("5.1").expect("preset layout"),
        48_000,
        bridge_api::RVbapCartesianDefaults {
            x_size: 5,
            y_size: 5,
            z_size: 3,
            z_neg_size: 0,
            allow_negative_z: false,
        },
        bridge_api::RVbapTableMode::Cartesian,
        Some(render),
    )
    .expect("renderer");
    let control = renderer.renderer_control();
    seed_runtime_state_from_render_config(&control, Some(render));
    control
}
