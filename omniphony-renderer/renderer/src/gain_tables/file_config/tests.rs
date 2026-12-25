use super::*;
use crate::speaker_layout::SpeakerLayout;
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

/// `count` speakers around the listener, and a subwoofer below them.
fn crossed_over(count: usize) -> SpeakerLayout {
    let mut speakers: Vec<Value> = (0..count as i32)
        .map(
            |n| json!({ "name": n.to_string(), "azimuth": n - 100, "elevation": n % 80, "freq_low": 80 }),
        )
        .collect();
    speakers.push(json!({ "name": "SUB", "azimuth": 0, "elevation": 0, "freq_high": 80 }));
    serde_json::from_value(json!({ "speakers": speakers })).expect("a layout")
}

fn over_the_budget(render: &RenderConfig, why: &str) {
    let error = to_value(render).expect_err(why);
    assert!(format!("{error:#}").contains("budget"), "{why}: {error:#}");
}

/// What `generate-vbap` can make tables for can be run on.
#[test]
fn the_size_refused_is_the_one_that_would_be_built() {
    let mut render = machine();
    // Two bands of three speakers and two, merged into six gains a cell, on
    // one position more along each axis than the grid has cells.
    render.evaluation_cartesian_x_size = Some(222);
    render.evaluation_cartesian_y_size = Some(222);
    render.evaluation_cartesian_z_size = Some(222);
    render.evaluation_cartesian_z_neg_size = Some(0);
    to_value(&render).expect("253 MiB");
    render.evaluation_cartesian_z_neg_size = Some(3);
    over_the_budget(&render, "257 MiB");
    render.render_evaluation_mode = Some("realtime".into());
    to_value(&render).expect("no table");
    render.render_backend = Some("script".into());
    to_value(&render).expect_err("not a backend a file may name");
}

/// Each band has the gains of its own speakers, and the sizes only where it has
/// a panner: the subwoofer's has one table.
#[test]
fn a_band_counts_for_the_speakers_it_has() {
    let mut render = machine();
    render.current_layout = Some(crossed_over(24));
    render.evaluation_cartesian_x_size = None;
    render.render_evaluation_mode = Some("precomputed_cartesian".into());
    for backend in [None, Some("vbap"), Some("volumetric")] {
        render.render_backend = backend.map(str::to_string);
        render.evaluation_object_size_intervals = Some(23);
        to_value(&render).expect("24 tables of 24 speakers and one of the subwoofer");
        render.evaluation_object_size_intervals = Some(60);
        over_the_budget(&render, "61 tables of 24 speakers");
    }
    render.render_backend = Some("barycenter".into());
    to_value(&render).expect("one table a band, whatever the sizes");

    assert_eq!(gains_per_cell(&[24, 1], 25, 24), 24 * 24 + 1);
    assert_eq!(gains_per_cell(&[24, 2], 25, 24), 24 * 24 + 2);
    assert_eq!(gains_per_cell(&[24, 3], 25, 24), 24 * 24 + 3 * 24);
    // Merged: every speaker in every band.
    assert_eq!(gains_per_cell(&[24, 1], 25, 1), 2 * 25);
    assert_eq!(gains_per_cell(&[2, 1], 25, 24), 2 * 25);
    // Not merged with a band that has sizes, or past one without a speaker.
    assert_eq!(gains_per_cell(&[3, 1, 1, 1], 6, 4), 3 * 4 + 3);
    assert_eq!(gains_per_cell(&[24, 0, 1], 25, 1), 25);
}

/// One speaker in each of many bands: small tables, merged into a large one.
#[test]
fn the_merged_table_counts() {
    let mut render = machine();
    render.evaluation_cartesian_x_size = None;
    render.render_evaluation_mode = Some("precomputed_cartesian".into());
    let speakers: Vec<Value> = (0..100)
        .map(|n| {
            let mut speaker = json!({ "name": n.to_string(), "azimuth": n, "elevation": 0 });
            if n > 0 {
                speaker["freq_low"] = json!(100 * n);
            }
            if n < 99 {
                speaker["freq_high"] = json!(100 * (n + 1));
            }
            speaker
        })
        .collect();
    render.current_layout = serde_json::from_value(json!({ "speakers": speakers })).unwrap();
    over_the_budget(&render, "100 bands of 100 speakers");
}

/// A key the section leaves out is what the build puts there, not nothing.
#[test]
fn a_grid_left_out_is_the_one_a_build_has() {
    let mut render = machine();
    render.render_backend = None;
    render.current_layout = Some(crossed_over(200));
    render.render_evaluation_mode = Some("precomputed_polar".into());
    over_the_budget(&render, "a degree apart on 200 speakers");
    // Said by the bridge, which may ask for the polar one.
    render.render_evaluation_mode = Some("auto".into());
    over_the_budget(
        &render,
        "a degree apart on 200 speakers, if the bridge says so",
    );
    render.vbap_azimuth_resolution = Some(90);
    render.vbap_elevation_resolution = Some(45);
    to_value(&render).expect("four degrees apart");

    render.render_evaluation_mode = Some("precomputed_cartesian".into());
    render.evaluation_cartesian_x_size = None;
    render.evaluation_object_size_intervals = Some(9);
    over_the_budget(&render, "10 tables of 200 speakers on the default grid");
    render.evaluation_cartesian_x_size = Some(6);
    to_value(&render).expect("a tenth of it");
}

/// The bounds of a config hold for the size check as for the build.
#[test]
fn no_grid_a_file_asks_for_is_too_much_to_check() {
    for mode in ["auto", "precomputed_polar", "precomputed_cartesian"] {
        for (cells, resolution) in [
            (json!(0), json!(i32::MIN)),
            (json!(0), json!(0)),
            (json!(usize::MAX), json!(i32::MAX)),
        ] {
            let mut section = section();
            section["render_evaluation_mode"] = json!(mode);
            for key in ["x_size", "y_size", "z_size", "z_neg_size"] {
                section[format!("evaluation_cartesian_{key}")] = cells.clone();
            }
            section["evaluation_object_size_intervals"] = cells.clone();
            for key in ["azimuth_resolution", "elevation_resolution", "distance_res"] {
                section[format!("vbap_{key}")] = resolution.clone();
            }
            for reach in [0.0, -1.0, 1e39] {
                section["vbap_distance_max"] = json!(reach);
                let _ = from_value(&section);
            }
        }
    }
}

/// The backends said to have a table per object size are those that have one.
#[test]
fn the_size_steps_are_those_of_the_model() {
    let control = crate::test_support::fixture_control();
    let mut render = machine();
    render.evaluation_object_size_intervals = Some(4);
    let mut sized = 0;
    for id in BackendRegistry::builtin().ids() {
        control.live.write().backend_id = id.to_string();
        let plan = control.prepare_topology_rebuild().expect("a plan");
        let mut config = plan.evaluation_build_config;
        config.object_size_intervals = 4;
        let model = plan.build_topology().expect("a topology");
        let has = model.backend.capabilities().supports_event_size;
        render.render_backend = Some(id.to_string());
        assert_eq!(
            size_steps(&render, &config),
            if has { 5 } else { 1 },
            "{id}"
        );
        sized += usize::from(has);
    }
    assert!(sized >= 2, "{sized} backends with object sizes");
}
