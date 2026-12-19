//! The engine publishes the load status of the config it runs, taken from
//! that config and whether it came from a live handoff, as the decoder-less
//! runtime does (mgth/Omniphony#967): not from a second look at the
//! process's cached handoff, which can have changed since the host's read.

mod common;

use orender_engine::Engine;
use renderer::config::Config;

const CONFIG: &str = "render:\n  evaluation_cartesian_x_size: 9\n  evaluation_cartesian_y_size: 9\n  evaluation_cartesian_z_size: 5\n";

fn status_of(path: &std::path::Path, config: Config, live_restored: bool) -> Option<String> {
    let bridge = common::reference_bridge_path();
    let engine = Engine::from_config(
        Some(path),
        Some(config),
        live_restored,
        None,
        std::slice::from_ref(&bridge),
        None,
        48_000,
    )
    .expect("build engine");
    engine.renderer_control().config_status()
}

/// A handed-over state that was its instance's parse-error fallback keeps
/// `parse_error`, and the Save refusal with it, once the cache is gone.
#[test]
fn a_handed_over_parse_error_fallback_keeps_its_status() {
    let dir = renderer::test_support::TempDir::new("orender-engine-status-handoff");
    let path = dir.join("config.yaml");
    std::fs::write(&path, CONFIG).unwrap();
    let config = Config {
        live_from_parse_error: true,
        ..Config::load(&path).expect("the file")
    };
    assert!(!renderer::config::live_overlay_active(&path));
    assert_eq!(
        status_of(&path, config, true).as_deref(),
        Some("parse_error")
    );
}

/// A host running the file is not given the status of a handoff the process
/// cached for that path and the host does not run.
#[test]
fn a_host_on_the_file_ignores_a_cached_handoff() {
    let dir = renderer::test_support::TempDir::new("orender-engine-status-file");
    let path = dir.join("config.yaml");
    std::fs::write(&path, CONFIG).unwrap();
    let file = Config::load(&path).expect("the file");
    std::fs::write(
        renderer::config::live_sidecar_path(&path),
        format!("live_from_parse_error: true\n{CONFIG}"),
    )
    .unwrap();
    let (_, restored) = Config::load_or_default_with_live(&path);
    assert!(restored, "a handoff is cached for the path");
    let status = status_of(&path, file, false);
    renderer::config::discard_live_sidecar(&path);
    assert_eq!(status.as_deref(), Some("loaded"));
}
