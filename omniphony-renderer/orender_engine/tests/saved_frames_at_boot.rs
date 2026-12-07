//! A boot whose config is not the file as saved (command-line flags, a
//! live-handoff sidecar) still knows the saved profile's head-tracking
//! frames, under the sensors that profile names.

mod common;

use orender_engine::Engine;
use renderer::binaural::{HeadPose, HeadTrackingSource, SensorFrame};
use renderer::config::Config;

const Q: [f32; 4] = [0.5, 0.5, 0.5, 0.5];
const R: [f32; 4] = [0.0, 1.0, 0.0, 0.0];

/// Boot on `running` with `saved` as the file, and the frame each source
/// has once `address` is selected again.
fn boot(saved: &str, running: &str, address: &str) -> (SensorFrame, SensorFrame) {
    let path = common::private_config_dir().join("config.yaml");
    std::fs::write(&path, saved).unwrap();
    let running: Config = serde_yaml_ng::from_str(running).unwrap();
    let engine = Engine::from_config(
        Some(&path),
        Some(running),
        true,
        None,
        &[common::reference_bridge_path()],
        None,
        48_000,
    )
    .expect("build engine");
    let control = engine.renderer_control();
    control.live.write().binaural.tracking.address = Some(address.into());
    let tracking = &control.live.read().binaural.tracking;
    (
        tracking.frame_of(HeadTrackingSource::Osc),
        tracking.frame_of(HeadTrackingSource::Nx),
    )
}

#[test]
fn the_saved_sensors_keep_their_frames_under_another_running_sensor() {
    let saved = "render:\n  binaural:\n    head_tracking:\n      osc_address: /first\n      reference_quat: [0.5, 0.5, 0.5, 0.5]\n      sensors:\n        nx:\n          axes_quat: [0.0, 1.0, 0.0, 0.0]\n";
    // A flag or a handoff naming another address: /first is still calibrated.
    let running = "render:\n  binaural:\n    head_tracking:\n      osc_address: /second\n";
    let (osc, nx) = boot(saved, running, "/first");
    assert_eq!(osc.reference, HeadPose::from_quat_array(Q));
    // The Nx sensor is the running config's too, and neutral there.
    assert_eq!(nx, SensorFrame::default());
    let (osc, _) = boot(saved, running, "/second");
    assert_eq!(osc, SensorFrame::default());

    // The same sensor in both: the running config's frame wins.
    let running = "render:\n  binaural:\n    head_tracking:\n      osc_address: /first\n      axes_quat: [0.0, 1.0, 0.0, 0.0]\n";
    let (osc, _) = boot(saved, running, "/first");
    assert_eq!(
        osc,
        SensorFrame {
            reference: HeadPose::identity(),
            axes: HeadPose::from_quat_array(R),
        }
    );
}

/// A sensor the running config names is its own, neutral included: a
/// reset not saved yet (stored as no frame) is not undone by the file.
#[test]
fn a_sensor_the_running_config_names_keeps_its_neutral_frame() {
    let saved = "render:\n  binaural:\n    head_tracking:\n      osc_address: /first\n      reference_quat: [0.5, 0.5, 0.5, 0.5]\n      sensors:\n        nx:\n          axes_quat: [0.0, 1.0, 0.0, 0.0]\n";
    for running in [
        "render:\n  binaural:\n    head_tracking:\n      osc_address: /first\n",
        "render:\n  binaural:\n    head_tracking:\n      osc_sensor: /first\n",
    ] {
        let (osc, nx) = boot(saved, running, "/first");
        assert_eq!(osc, SensorFrame::default(), "{running}");
        assert_eq!(nx, SensorFrame::default(), "{running}");
    }
    // No head tracking at all: the default sensors (Nx among them) are named.
    let (_, nx) = boot(saved, "render: {}\n", "/first");
    assert_eq!(nx, SensorFrame::default());
}

#[test]
fn the_saved_frames_are_the_running_profiles() {
    // The file now active on B; the handoff runs A: A's saved frames, not B's.
    let saved = "active_profile: b\nrender:\n  binaural:\n    head_tracking:\n      osc_address: /b\n      reference_quat: [0.0, 1.0, 0.0, 0.0]\nprofiles:\n  a:\n    binaural:\n      head_tracking:\n        osc_address: /first\n        reference_quat: [0.5, 0.5, 0.5, 0.5]\n";
    let running =
        "active_profile: a\nrender:\n  binaural:\n    head_tracking:\n      osc_address: /second\n";
    let (osc, _) = boot(saved, running, "/first");
    assert_eq!(osc.reference, HeadPose::from_quat_array(Q));
    let (osc, _) = boot(saved, running, "/b");
    assert_eq!(osc, SensorFrame::default());
}

/// The decoder-less start (no bridge) seeds the saved frames too.
#[test]
fn a_decoder_less_start_keeps_the_saved_sensors_frames() {
    let path = common::private_config_dir().join("config.yaml");
    std::fs::write(
        &path,
        "render:\n  binaural:\n    head_tracking:\n      osc_address: /first\n      reference_quat: [0.5, 0.5, 0.5, 0.5]\n",
    )
    .unwrap();
    let running: renderer::config::RenderConfig =
        serde_yaml_ng::from_str("binaural:\n  head_tracking:\n    osc_address: /second\n").unwrap();
    let runtime = orender_engine::NoBridgeRuntime::build(orender_engine::NoBridgeSetup::embedded(
        Some(path),
        Some(Config {
            render: Some(running),
            ..Default::default()
        }),
        true,
        None,
        vec![],
        48_000,
        "no bridge".into(),
        None,
    ))
    .expect("no-bridge runtime");
    let control = runtime.control();
    control.live.write().binaural.tracking.address = Some("/first".into());
    let osc = control
        .live
        .read()
        .binaural
        .tracking
        .frame_of(HeadTrackingSource::Osc);
    assert_eq!(osc.reference, HeadPose::from_quat_array(Q));
}
