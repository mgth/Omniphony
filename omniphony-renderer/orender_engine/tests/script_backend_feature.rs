//! A config that names the Lua script backend, in an engine built with it and
//! in one built without (`script-backend` off): there it runs on the default
//! backend, says so once, and a Save keeps what the config held.
//!
//! A test binary of its own, with one test per build: the logger is the
//! process's.

#[cfg(not(feature = "script-backend"))]
use orender_engine::renderer_build::apply_render_config_live;
use orender_engine::renderer_build::{
    HostBuildOptions, build_spatial_renderer, seed_runtime_state_from_render_config,
};
use renderer::config::{Config, RenderConfig};
use renderer::live_params::RendererControl;
use renderer::speaker_layout::SpeakerLayout;
use std::sync::Arc;

fn config(yaml: &str) -> Config {
    serde_yaml_ng::from_str(yaml).expect("config")
}

fn boot(render: &RenderConfig) -> Arc<RendererControl> {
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

#[cfg(feature = "script-backend")]
#[test]
fn a_config_naming_the_script_backend_runs_it() {
    live_log::init_logger(log::LevelFilter::Warn, false).expect("the only logger");
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../script-backends/nearest_inverse_distance.lua"
    );
    let mut render = config("render:\n  render_backend: script\n")
        .render
        .unwrap();
    render
        .backend_params
        .entry("script".into())
        .or_default()
        .insert(
            "path".into(),
            renderer::backend_params::ParamValue::Text(script.into()),
        );
    let logged = warnings(|| {
        let control = boot(&render);
        assert_eq!(control.live.read().backend_id(), "script");
        assert_eq!(control.active_topology().model_backend_id, "script");
    });
    assert_eq!(logged, Vec::<String>::new());
}

#[cfg(not(feature = "script-backend"))]
#[test]
fn a_config_naming_the_script_backend_is_reported_and_kept() {
    live_log::init_logger(log::LevelFilter::Warn, false).expect("the only logger");
    let line = |key: &str, used: &str| {
        format!(
            "config: {key} = \"script\" is not in this build (the Lua script backend, left out: \
             no `script-backend` feature); using \"{used}\". The config file keeps the setting"
        )
    };
    let params = "  backend_params:\n    script:\n      path: panner.lua\n      width: 0.5\n";
    for (keys, expected) in [
        (
            "  render_backend: script\n",
            vec![line("render_backend", "vbap")],
        ),
        (
            "  render_backend: hybrid\n  hybrid_external_backend: script\n  \
             hybrid_internal_backend: script\n",
            vec![
                line("hybrid_external_backend", "vbap"),
                line("hybrid_internal_backend", "barycenter"),
            ],
        ),
    ] {
        let mut file = config(&format!("render:\n{keys}{params}"));
        let render = file.render.clone().expect("a section");

        let mut control = None;
        let logged = warnings(|| control = Some(boot(&render)));
        let control = control.expect("booted");
        assert_eq!(logged, expected, "a boot on\n{keys}");
        assert!(!control.has_backend("script"));

        apply_render_config_live(&control, &RenderConfig::default()).expect("switch");
        let logged = warnings(|| apply_render_config_live(&control, &render).expect("switch"));
        assert_eq!(logged, expected, "a switch to\n{keys}");

        runtime_control::persist::store_live_into_config(&control, None, &mut file);
        let saved = file.render.expect("a section");
        assert_eq!(saved.render_backend, render.render_backend);
        assert_eq!(
            saved.hybrid_external_backend,
            render.hybrid_external_backend
        );
        assert_eq!(
            saved.hybrid_internal_backend,
            render.hybrid_internal_backend
        );
        assert_eq!(saved.backend_params, render.backend_params);
    }
}
