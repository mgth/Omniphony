use super::*;
use serde_json::json;

/// A config with something of everything, as a machine has it.
const MACHINE: &str = "
speaker_layout: /home/someone/room.yaml
current_layout:
  radius_m: 2.0
  speakers:
    - { name: FL, azimuth: -30, elevation: 0, gain_db: -3, correction_filter: /home/someone/fl.wav }
    - { name: FR, azimuth: 30, elevation: 0, delay_ms: 1.5 }
    - { name: SUB, azimuth: 0, elevation: 0, freq_high: 80 }
room_width_m: 4.0
crossover_type: fir
vbap_distance_model: linear
render_backend: barycenter
backend_params:
  barycenter: { localize: 0.25, made_up: 3 }
  script: { path: /home/someone/gains.rhai }
evaluation_grid: custom
evaluation_cartesian_x_size: 6
input_pipe: /run/someone/pipe
bridge_paths: [/home/someone/bridge.so]
output_device: someone's card
osc_rx_port: 9123
remote_control_bind: 0.0.0.0
vbap_table: /home/someone/room.vbap
master_gain: 0.5
binaural: { hrtf_sofa_path: /home/someone/ears.sofa }
unheard_of: someone
";

fn machine() -> RenderConfig {
    serde_yaml_ng::from_str(MACHINE).expect("a config")
}

fn section() -> Value {
    to_value(&machine()).expect("a section")
}

/// A file can be given away: it says nothing of the machine it was made on.
#[test]
fn a_file_carries_the_listed_settings_and_nothing_else() {
    let section = section();
    let text = section.to_string();
    for private in ["someone", "9123", "0.0.0.0", "script", "made_up"] {
        assert!(!text.contains(private), "{private} is in {text}");
    }
    let keys: Vec<&str> = section
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "backend_params",
            "crossover_type",
            "current_layout",
            "evaluation_cartesian_x_size",
            "evaluation_grid",
            "render_backend",
            "room_width_m",
            "vbap_distance_model",
        ]
    );
    let speakers = &section["current_layout"]["speakers"];
    assert_eq!(speakers[0]["gain_db"], json!(-3.0));
    assert_eq!(speakers[1]["delay_ms"], json!(1.5));
    assert_eq!(speakers[2]["freq_high"], json!(80.0));
}

#[test]
fn a_file_cannot_set_what_it_may_not_carry() {
    let mut section = section();
    for (key, value) in [
        ("osc_rx_port", json!(1)),
        ("osc_bind", json!("0.0.0.0")),
        ("bridge_path", json!("evil.so")),
        ("speaker_layout", json!("/dev/zero")),
        ("vbap_table_config_changes", json!({ "groups": ["room"] })),
        ("made_up", json!(1)),
    ] {
        section[key] = value;
    }
    section["backend_params"]["script"] = json!({ "path": "evil.rhai" });
    let (render, ignored) = from_value(&section).expect("a config");
    let keys = |render: &RenderConfig| serde_json::to_value(render).expect("keys");
    let (expected, _) = from_value(&self::section()).expect("a config");
    assert_eq!(keys(&render), keys(&expected));
    assert_eq!(ignored.len(), 6, "{ignored:?}");
}

#[test]
fn a_config_that_cannot_be_used_is_refused_whole() {
    let with = |path: &str, value: Value| {
        let mut section = section();
        *section.pointer_mut(path).expect(path) = value;
        section
    };
    let speaker = json!({ "name": "FL", "azimuth": 0, "elevation": 0 });
    let crowd: Vec<Value> = (0..=MAX_SPEAKERS)
        .map(|n| json!({ "name": n.to_string(), "azimuth": 0, "elevation": 0 }))
        .collect();
    for (section, reason) in [
        (json!([1]), "not a list of settings"),
        (
            with("/evaluation_cartesian_x_size", json!(1_000_000_000)),
            "budget",
        ),
        (
            with("/current_layout/speakers", json!(crowd)),
            "257 speakers",
        ),
        (json!({}), "no speaker layout"),
        (with("/render_backend", json!("script")), "'script' backend"),
        (with("/render_backend", json!(["vbap"])), "cannot be read"),
        (with("/crossover_type", json!("lr99")), "does not know"),
        (with("/room_width_m", json!("wide")), "cannot be read"),
        (
            with("/evaluation_cartesian_x_size", json!(-1)),
            "cannot be read",
        ),
        (
            with("/current_layout/speakers", json!([])),
            "at least one speaker",
        ),
        (
            with(
                "/current_layout/speakers",
                json!([speaker, speaker, speaker]),
            ),
            "Duplicate",
        ),
        (
            with("/current_layout/speakers/0/azimuth", json!(1e9)),
            "out of range",
        ),
    ] {
        let error = from_value(&section).expect_err(reason);
        assert!(format!("{error:#}").contains(reason), "{error:#}");
    }
}

/// What `generate-vbap` can make tables for can be run on.
#[test]
fn the_size_refused_is_the_one_that_would_be_built() {
    let mut render = machine();
    render.evaluation_cartesian_x_size = Some(100);
    render.evaluation_cartesian_y_size = Some(100);
    render.evaluation_cartesian_z_size = Some(100);
    render.evaluation_object_size_intervals = Some(60);
    // This model has one table whatever the sizes.
    to_value(&render).expect("12 MB");
    // One for each band.
    let mut bands = render.clone();
    let layout = bands.current_layout.as_mut().unwrap();
    layout.speakers = (0..24)
        .map(|n| {
            let speaker = json!({ "name": n.to_string(), "azimuth": n, "freq_low": 20 + 5 * n });
            serde_json::from_value(speaker).expect("a speaker")
        })
        .collect();
    let error = to_value(&bands).expect_err("25 bands of 96 MB");
    assert!(format!("{error:#}").contains("budget"), "{error:#}");
    render.render_backend = Some("vbap".into());
    let error = to_value(&render).expect_err("61 tables of 12 MB");
    assert!(format!("{error:#}").contains("budget"), "{error:#}");
    render.render_evaluation_mode = Some("realtime".into());
    to_value(&render).expect("no table");
    render.render_backend = Some("script".into());
    to_value(&render).expect_err("not a backend a file may name");
}
