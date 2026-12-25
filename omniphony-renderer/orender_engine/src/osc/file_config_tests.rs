//! A renderer on the config of a gain table file (`render.vbap_table_config`):
//! what it plays, and what its Saves leave in the device's config
//! (docs/persistence-policy.md, "The config of a gain table file").

use super::client_registry::OscClientRegistry;
use super::gaintable::GaintableCache;
use super::profiles::{handle_profile_message, reload_config_in_place};
use crate::degraded::{NO_BRIDGE_PREFERRED_MODE, NO_BRIDGE_VBAP_DEFAULTS};
use crate::{NoBridgeRuntime, NoBridgeSetup};
use renderer::config::{Config, RenderConfig};
use renderer::gain_tables::file_config::TableKeys;
use renderer::gain_tables::{GainTables, files_read_by};
use renderer::live_params::RendererControl;
use renderer::speaker_layout::SpeakerLayout;
use renderer::test_support::TempDir;
use rosc::{OscMessage, OscType};
use runtime_control::osc_contract;
use serde_yaml_ng::Value;
use std::collections::BTreeMap;
use std::net::UdpSocket;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// The config the file is made from.
const STUDIO: &str = "
current_layout:
  radius_m: 1.0
  speakers:
    - { name: FL, azimuth: -30, elevation: 0, gain_db: -3 }
    - { name: FR, azimuth: 30, elevation: 0, delay_ms: 2 }
    - { name: BL, azimuth: -120, elevation: 0 }
    - { name: BR, azimuth: 120, elevation: 0 }
room_width_m: 6.0
room_front_m: 5.0
room_rear_m: 4.0
room_height_m: 3.0
render_backend: barycenter
backend_params: { barycenter: { localize: 0.75 } }
distance_diffuse_threshold: 0.75
crossover_type: fir
evaluation_grid: custom
render_evaluation_mode: precomputed_cartesian
evaluation_cartesian_x_size: 5
evaluation_cartesian_y_size: 5
evaluation_cartesian_z_size: 3
evaluation_cartesian_z_neg_size: 0
master_gain: -20
";

/// The device's own.
const DEVICE: &str = "
  osc: false
  master_gain: -6
  current_layout:
    radius_m: 2.0
    speakers:
      - { name: L, azimuth: -45, elevation: 0 }
      - { name: R, azimuth: 45, elevation: 0 }
      - { name: C, azimuth: 0, elevation: 0 }
  room_width_m: 4.0
  room_height_m: 2.5
  distance_diffuse_threshold: 0.5
  evaluation_grid: custom
  evaluation_cartesian_x_size: 7
  evaluation_cartesian_y_size: 7
  evaluation_cartesian_z_size: 3
";

/// The keys a file can carry which either of the two configs has.
const CARRIED: &[&str] = &[
    "current_layout",
    "speaker_layout",
    "room_width_m",
    "room_front_m",
    "room_rear_m",
    "room_height_m",
    "room_lower_m",
    "room_scale_m",
    "room_ratio",
    "room_ratio_rear",
    "room_ratio_lower",
    "render_backend",
    "backend_params",
    "distance_diffuse_threshold",
    "crossover_type",
    "evaluation_grid",
    "render_evaluation_mode",
    "evaluation_cartesian_x_size",
    "evaluation_cartesian_z_neg_size",
];

struct Device {
    dir: TempDir,
    path: PathBuf,
}

impl Device {
    /// A device whose config runs on the file, beside a profile `plain` that
    /// does not.
    fn new(tag: &str) -> Self {
        Self::with_keys(tag, "  vbap_table: TABLE\n  vbap_table_config: true\n")
    }

    fn with_keys(tag: &str, keys: &str) -> Self {
        let dir = TempDir::new(&format!("orender-file-config-{tag}"));
        let studio: RenderConfig = serde_yaml_ng::from_str(STUDIO).unwrap();
        let hint = (NO_BRIDGE_VBAP_DEFAULTS, NO_BRIDGE_PREFERRED_MODE);
        let tables = crate::table_file::sample_tables(studio, None, Ok(hint)).expect("tables");
        let table = dir.join("room.vbap");
        std::fs::write(&table, tables.to_bytes().unwrap()).unwrap();
        let path = dir.join("config.yaml");
        let keys = keys.replace("TABLE", &serde_json::to_string(&table).unwrap());
        let plain = DEVICE.replace("\n  ", "\n      ");
        let text = format!(
            "active_profile: Main\nrender:{DEVICE}{keys}profiles:\n  Main: {{}}\n  plain:{plain}"
        );
        std::fs::write(&path, text).unwrap();
        Self { dir, path }
    }

    /// Make the file again, from [`STUDIO`] with `keys` over its own.
    fn make_file(&self, keys: &str) {
        let studio = serde_yaml_ng::from_str(&format!("{STUDIO}{keys}")).unwrap();
        let hint = (NO_BRIDGE_VBAP_DEFAULTS, NO_BRIDGE_PREFERRED_MODE);
        let tables = crate::table_file::sample_tables(studio, None, Ok(hint)).expect("tables");
        std::fs::write(self.dir.join("room.vbap"), tables.to_bytes().unwrap()).unwrap();
    }

    /// A start on the command line's flags, on what is there to load.
    fn start_forced(&self) -> NoBridgeRuntime {
        let (mut config, restored) = Config::load_or_default_with_live(&self.path);
        let render = config.render.as_mut().unwrap();
        crate::table_file::take_file_config(render, &self.flags()).expect("the file");
        self.start_on(config, restored)
    }

    // For the scan of the persistence policy, which takes a file on its own.
    #[cfg(test)]
    fn hand_over(&self, control: &Arc<RendererControl>) {
        let sidecar = renderer::config::live_sidecar_path(&self.path);
        runtime_control::persist::save_live_config_to_path(control, None, &self.path, &sidecar)
            .expect("a handoff");
    }

    /// The command line that runs on the file.
    fn flags(&self) -> TableKeys {
        TableKeys {
            table: Some(self.dir.join("room.vbap")),
            config: Some(true),
        }
    }

    fn start(&self) -> NoBridgeRuntime {
        let (config, restored) = Config::load_or_default_with_live(&self.path);
        self.start_on(config, restored)
    }

    fn start_on(&self, config: Config, restored: bool) -> NoBridgeRuntime {
        NoBridgeRuntime::build(NoBridgeSetup::embedded(
            Some(self.path.clone()),
            Some(config),
            restored,
            None,
            Vec::new(),
            48_000,
            "no bridge".to_string(),
            None,
        ))
        .expect("a runtime")
    }

    /// The section of `profile` as the file on disk has it, but for its
    /// layout, which a write spells out.
    fn section(&self, profile: &str) -> Value {
        let text = std::fs::read_to_string(&self.path).unwrap();
        let file: Value = serde_yaml_ng::from_str(&text).unwrap();
        let mut section = match file["active_profile"].as_str() == Some(profile) {
            true => file["render"].clone(),
            false => file["profiles"][profile].clone(),
        };
        let layout: SpeakerLayout =
            serde_yaml_ng::from_value(section["current_layout"].clone()).unwrap();
        section["current_layout"] = serde_yaml_ng::to_value(&layout).unwrap();
        section
    }

    fn message(&self, control: &Arc<RendererControl>, addr: &str, name: &str) {
        let msg = OscMessage {
            addr: addr.into(),
            args: vec![OscType::String(name.into())],
        };
        let (socket, clients, cache) = wire();
        assert!(handle_profile_message(
            &msg, control, None, &socket, &clients, &cache
        ));
    }

    fn switch(&self, control: &Arc<RendererControl>, name: &str) {
        self.message(control, osc_contract::CONTROL_PROFILE_SWITCH, name);
        assert_eq!(control.running_profile().as_deref(), Some(name));
    }
}

fn wire() -> (Arc<UdpSocket>, Arc<OscClientRegistry>, Arc<GaintableCache>) {
    (
        Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
        Arc::new(OscClientRegistry::new(Duration::from_secs(5))),
        Arc::new(GaintableCache::new()),
    )
}

// For the scan of the persistence policy, which takes a file on its own.
#[cfg(test)]
fn save(control: &Arc<RendererControl>) {
    runtime_control::persist::save_live_config(control, None).expect("a save");
}

fn threshold(control: &RendererControl) -> f32 {
    control.live.read().distance_diffuse_threshold
}

fn set_threshold(control: &RendererControl, value: f32) {
    control.live.write().distance_diffuse_threshold = value;
    control.mark_dirty();
}

fn speakers(control: &RendererControl) -> String {
    control.editable_layout().speaker_names().join(" ")
}

fn changes(section: &Value) -> Vec<String> {
    match section.get("vbap_table_config_changes") {
        Some(changes) => serde_yaml_ng::from_value(changes["groups"].clone()).unwrap(),
        None => Vec::new(),
    }
}

/// The carried keys on which two sections differ.
fn differing(a: &Value, b: &Value) -> Vec<&'static str> {
    CARRIED
        .iter()
        .copied()
        .filter(|key| a.get(key) != b.get(key))
        .collect()
}

#[track_caller]
fn assert_plays_the_file(control: &RendererControl) {
    assert_eq!(speakers(control), "FL FR BL BR");
    let live = control.live.read();
    assert_eq!(live.backend_id(), "barycenter");
    assert_eq!(live.options.crossover_type.as_str(), "fir");
    assert!((live.speakers[&1].delay_ms - 2.0).abs() < 1e-6);
    assert_eq!(live.evaluation.cartesian.x_size, 5);
    assert_eq!(control.editable_layout().radius_m, 3.0);
}

#[test]
fn a_start_takes_the_settings_of_the_file_and_a_save_leaves_the_device_s() {
    let device = Device::new("unchanged");
    let before = device.section("Main");
    let runtime = device.start();
    let control = runtime.control();
    assert_plays_the_file(&control);
    assert_eq!(threshold(&control), 0.75);
    // Not a setting of the room.
    let gain = runtime_control::persist::live_section(&control).master_gain;
    assert_eq!(gain, Some(-6.0));
    let dirty = control
        .config_dirty
        .load(std::sync::atomic::Ordering::Relaxed);
    assert!(!dirty, "nothing is unsaved");

    for _ in 0..2 {
        save(&control);
        let after = device.section("Main");
        assert_eq!(differing(&before, &after), [""; 0]);
        assert_eq!(changes(&after), [""; 0]);
        assert_eq!(after["vbap_table_config"], Value::from(true));
    }
    // Without the file, the device is what it was.
    assert_plays_the_file(&device.start().control());
}

#[test]
fn a_changed_setting_is_saved_and_wins_until_it_is_changed_back() {
    let device = Device::new("changed");
    let before = device.section("Main");
    let runtime = device.start();
    let control = runtime.control();
    set_threshold(&control, 0.25);
    save(&control);
    let after = device.section("Main");
    assert_eq!(differing(&before, &after), [""; 0]);
    assert_eq!(changes(&after), ["distance"]);

    // The next start, and a Save there that changes nothing.
    let runtime = device.start();
    let control = runtime.control();
    assert_plays_the_file(&control);
    assert_eq!(threshold(&control), 0.25);
    save(&control);
    assert_eq!(differing(&after, &device.section("Main")), [""; 0]);
    assert_eq!(changes(&device.section("Main")), ["distance"]);

    // The command line of an ordinary run: the device as it was.
    let mut config = Config::load(&device.path).unwrap();
    config.render.as_mut().unwrap().vbap_table_config = None;
    let own = device.start_on(config, false);
    assert_eq!(speakers(&own.control()), "L R C");
    assert_eq!(threshold(&own.control()), 0.5);

    // Back on the file's value: the file decides again.
    set_threshold(&control, 0.75);
    save(&control);
    assert_eq!(changes(&device.section("Main")), [""; 0]);
    assert_eq!(threshold(&device.start().control()), 0.75);
}

#[test]
fn a_change_undone_before_the_save_leaves_the_device_s_config() {
    let device = Device::new("undone");
    let before = device.section("Main");
    let runtime = device.start();
    let control = runtime.control();
    set_threshold(&control, 0.25);
    set_threshold(&control, 0.75);
    save(&control);
    assert_eq!(differing(&before, &device.section("Main")), [""; 0]);
    assert_eq!(changes(&device.section("Main")), [""; 0]);
}

/// The device's own layout is still there, for the day it runs without the
/// file.
#[test]
fn a_changed_speaker_is_saved_beside_the_device_s_layout() {
    let device = Device::new("speaker");
    let before = device.section("Main");
    let runtime = device.start();
    let control = runtime.control();
    control.live.write().speakers.get_mut(&0).unwrap().gain = 0.5;
    save(&control);
    let after = device.section("Main");
    assert_eq!(differing(&before, &after), [""; 0]);
    assert_eq!(changes(&after), ["layout"]);
    let runtime = device.start();
    let control = runtime.control();
    assert_eq!(speakers(&control), "FL FR BL BR");
    assert!((control.live.read().speakers[&0].gain - 0.5).abs() < 1e-2);
}

/// The next host (mpv after the CLI, the next track) goes on with what was
/// changed and not saved, on the file for the rest.
#[test]
fn an_unsaved_change_is_handed_over() {
    let device = Device::new("handoff");
    let before = device.section("Main");
    {
        let runtime = device.start();
        let control = runtime.control();
        set_threshold(&control, 0.25);
        device.hand_over(&control);
    }
    let runtime = device.start();
    let control = runtime.control();
    assert_plays_the_file(&control);
    assert_eq!(threshold(&control), 0.25);
    assert_eq!(differing(&before, &device.section("Main")), [""; 0]);
    save(&control);
    let after = device.section("Main");
    assert_eq!(differing(&before, &after), [""; 0]);
    assert_eq!(changes(&after), ["distance"]);
}

#[test]
fn a_profile_runs_on_the_file_only_if_it_says_so() {
    let device = Device::new("switch");
    let main = device.section("Main");
    let plain = device.section("plain");
    let runtime = device.start();
    let control = runtime.control();
    device.switch(&control, "plain");
    assert_eq!(speakers(&control), "L R C");
    assert_eq!(threshold(&control), 0.5);
    assert!(control.file_config().is_none());
    set_threshold(&control, 0.25);
    save(&control);
    let saved = device.section("plain");
    assert!(differing(&plain, &saved).contains(&"distance_diffuse_threshold"));
    assert_eq!(changes(&saved), [""; 0]);

    device.switch(&control, "Main");
    assert_plays_the_file(&control);
    assert_eq!(threshold(&control), 0.75);
    save(&control);
    assert_eq!(differing(&main, &device.section("Main")), [""; 0]);

    // A reload is the same as a start.
    set_threshold(&control, 0.25);
    let (socket, clients, cache) = wire();
    reload_config_in_place(&control, None, &socket, &clients, &cache);
    assert_plays_the_file(&control);
    assert_eq!(threshold(&control), 0.75);
    save(&control);
    assert_eq!(differing(&main, &device.section("Main")), [""; 0]);
}

/// The file can be tens of megabytes on a slow card: what checks it, takes its
/// config and builds on its tables reads it once between them, and a reload
/// reads the one that is there then.
#[test]
fn the_file_is_read_once_each_time_it_is_needed() {
    let device = Device::new("reads");
    let mut config = Config::load(&device.path).unwrap();
    let mut tables_alone = config.render.clone().unwrap();
    tables_alone.vbap_table_config = None;
    config.profiles.insert("tables".into(), tables_alone);
    config.save(&device.path).unwrap();

    let mut runtime = None;
    let reads = files_read_by(|| runtime = Some(device.start()));
    assert_eq!(reads, 1, "a start");
    let control = runtime.as_ref().unwrap().control();
    let held = |tables: usize| {
        let file = control.table_file();
        assert_eq!(file.map_or(0, |file| file.len()), tables);
    };
    held(1);
    for (profile, reads, tables) in [("plain", 0, 0), ("Main", 1, 1), ("tables", 1, 1)] {
        let read = files_read_by(|| device.switch(&control, profile));
        assert_eq!(read, reads, "a switch to {profile}");
        held(tables);
    }
    device.switch(&control, "Main");
    device.make_file("");
    let (socket, clients, cache) = wire();
    let before = control.table_file().unwrap();
    let read = files_read_by(|| {
        reload_config_in_place(&control, None, &socket, &clients, &cache);
    });
    assert_eq!(read, 1, "a reload");
    assert!(!Arc::ptr_eq(&before, &control.table_file().unwrap()));

    let forced = files_read_by(|| drop(device.start_forced()));
    assert_eq!(forced, 1, "a start on the command line's flags");
}

/// A file whose config cannot be taken still has its tables, and is not read
/// again for them.
#[test]
fn a_file_without_a_config_is_read_once() {
    let device = Device::new("reads-no-config");
    let bytes = GainTables::default().to_bytes().unwrap();
    std::fs::write(device.dir.join("room.vbap"), bytes).unwrap();
    let read = files_read_by(|| {
        let control = device.start().control();
        assert!(control.file_config().is_none());
        assert!(control.table_file().is_some());
    });
    assert_eq!(read, 1);
}

/// The layout the profile names itself is not played: that it is gone is no
/// reason to refuse the switch.
#[test]
fn a_switch_to_the_file_does_not_need_the_device_s_layout() {
    let device = Device::new("no-layout");
    let mut config = Config::load(&device.path).unwrap();
    let mut gone = config.render.clone().unwrap();
    gone.current_layout = None;
    gone.speaker_layout = Some(device.dir.join("gone.yaml"));
    config.profiles.insert("gone".into(), gone);
    config.save(&device.path).unwrap();
    let runtime = device.start();
    let control = runtime.control();
    device.switch(&control, "plain");
    device.switch(&control, "gone");
    assert_plays_the_file(&control);
}

/// The tables of a config that follows its bridge are on that bridge's grid,
/// and a device whose bridge asks for another plays on theirs.
#[test]
fn the_grid_taken_is_the_one_of_the_tables() {
    let device = Device::new("bridge-grid");
    let grid = STUDIO.find("evaluation_grid").unwrap()..STUDIO.find("master_gain").unwrap();
    let mut studio = STUDIO.to_string();
    studio.replace_range(grid, "evaluation_grid: bridge\n");
    let mut hint = NO_BRIDGE_VBAP_DEFAULTS;
    (hint.x_size, hint.y_size, hint.z_size) = (4, 5, 3);
    let tables = crate::table_file::sample_tables(
        serde_yaml_ng::from_str(&studio).unwrap(),
        None,
        Ok((hint, NO_BRIDGE_PREFERRED_MODE)),
    )
    .expect("tables");
    std::fs::write(device.dir.join("room.vbap"), tables.to_bytes().unwrap()).unwrap();
    let control = device.start().control();
    assert_eq!(control.live.read().evaluation.cartesian.x_size, 4);
}

/// A profile made from what is heard is heard the same, also when it is the
/// command line that asked for the file: the section then has no key of it.
#[test]
fn a_profile_created_on_the_file_runs_on_it() {
    let device = Device::with_keys("create", "");
    let mut config = Config::load(&device.path).unwrap();
    let render = config.render.as_mut().unwrap();
    render.vbap_table = Some(device.dir.join("room.vbap"));
    render.vbap_table_config = Some(true);
    let runtime = device.start_on(config, false);
    let control = runtime.control();
    set_threshold(&control, 0.25);
    device.message(&control, osc_contract::CONTROL_PROFILE_CREATE, "heard");
    assert_eq!(changes(&device.section("heard")), ["distance"]);
    device.switch(&control, "plain");
    device.switch(&control, "heard");
    assert_plays_the_file(&control);
    assert_eq!(threshold(&control), 0.25);
}

/// A player goes on, on the device's own config, which its Saves then write.
#[test]
fn a_file_that_cannot_be_used_leaves_the_device_on_its_own_config() {
    for (tag, damage) in [("damaged", 1), ("missing", 0)] {
        let device = Device::new(tag);
        let table = device.dir.join("room.vbap");
        match damage {
            0 => std::fs::remove_file(&table).unwrap(),
            _ => {
                let mut bytes = std::fs::read(&table).unwrap();
                bytes[40] ^= 1;
                std::fs::write(&table, bytes).unwrap();
            }
        }
        let runtime = device.start();
        let control = runtime.control();
        assert_eq!(speakers(&control), "L R C", "{tag}");
        set_threshold(&control, 0.25);
        save(&control);
        let section = device.section("Main");
        assert_eq!(section["distance_diffuse_threshold"], Value::from(0.25));
        assert_eq!(section["vbap_table_config"], Value::from(true));
    }
}

/// Another host left an edit of the device's own room, unsaved, to one that
/// runs on the file: it is not heard there, and not lost.
#[test]
fn an_unsaved_edit_of_the_device_s_own_settings_survives_a_run_on_the_file() {
    let device = Device::with_keys("own-edit", "");
    {
        let runtime = device.start();
        let control = runtime.control();
        set_threshold(&control, 0.25);
        device.hand_over(&control);
    }
    let forced = |save_it: bool| {
        let (mut config, restored) = Config::load_or_default_with_live(&device.path);
        assert!(restored);
        crate::table_file::take_file_config(config.render.as_mut().unwrap(), &device.flags())
            .expect("the file");
        let runtime = device.start_on(config, restored);
        let control = runtime.control();
        assert_plays_the_file(&control);
        assert_eq!(threshold(&control), 0.75);
        match save_it {
            true => save(&control),
            false => device.hand_over(&control),
        }
    };
    forced(false);
    forced(true);
    let section = device.section("Main");
    assert_eq!(section["distance_diffuse_threshold"], Value::from(0.25));
    assert_eq!(section.get("vbap_table_config"), None);
    assert_eq!(changes(&section), [""; 0]);
}

/// The section goes from the file under the renderer: what it loaded is written
/// back, not a section with no layout.
#[test]
fn a_save_makes_a_missing_config_whole_again() {
    // A profile made first remakes the file, with little in it; on a state that
    // is unsaved already or not.
    for (tag, create, edit) in [
        ("removed", false, false),
        ("remade", true, false),
        ("remade-edited", true, true),
    ] {
        let device = Device::new(tag);
        let before = device.section("Main");
        let runtime = device.start();
        let control = runtime.control();
        if edit {
            set_threshold(&control, 0.25);
        }
        std::fs::remove_file(&device.path).unwrap();
        if create {
            device.message(&control, osc_contract::CONTROL_PROFILE_CREATE, "other");
        }
        save(&control);
        let after = device.section("Main");
        assert_eq!(differing(&before, &after), [""; 0], "{tag}");
        for key in ["vbap_table", "vbap_table_config"] {
            assert_eq!(before[key], after[key], "{tag}: {key}");
        }
        assert_eq!(changes(&after).len(), usize::from(edit), "{tag}");
    }
}

/// An instance told to run on the file by its command line is still told so
/// when it takes its place back from another.
#[test]
fn a_resume_keeps_the_flags() {
    let device = Device::with_keys("resume", "");
    let mut config = Config::load(&device.path).unwrap();
    crate::table_file::take_file_config(config.render.as_mut().unwrap(), &device.flags())
        .expect("the file");
    let runtime = device.start_on(config, false);
    let control = runtime.control();
    let (socket, clients, cache) = wire();
    super::profiles::adopt_handoff_live_state(&control, &socket, &clients, &cache);
    assert_plays_the_file(&control);
    save(&control);
    assert_eq!(device.section("Main").get("vbap_table_config"), None);
}

/// A flag over the file is heard, and not saved; a profile made from what is
/// heard has it.
#[test]
fn a_flag_over_the_file_is_only_in_a_created_profile() {
    let device = Device::with_keys("flag-over", "");
    let mut config = Config::load(&device.path).unwrap();
    let render = config.render.as_mut().unwrap();
    crate::table_file::take_file_config(render, &device.flags()).expect("the file");
    render.distance_diffuse_threshold = Some(0.25);
    let runtime = device.start_on(config, false);
    let control = runtime.control();
    save(&control);
    assert_eq!(changes(&device.section("Main")), [""; 0]);
    device.message(&control, osc_contract::CONTROL_PROFILE_CREATE, "heard");
    device.switch(&control, "heard");
    assert_plays_the_file(&control);
    assert_eq!(threshold(&control), 0.25);
}

/// This runtime has no bridge to settle the grid, so its Saves leave the grid's
/// size out: the one of the file stays with what is changed beside it.
#[test]
fn a_changed_grid_keeps_the_size_the_file_gives_it() {
    let device = Device::new("grid");
    let runtime = device.start();
    let control = runtime.control();
    let interpolation = {
        let mut live = control.live.write();
        let on = &mut live.evaluation.position_interpolation;
        *on = !*on;
        *on
    };
    save(&control);
    assert_eq!(changes(&device.section("Main")), ["grid"]);
    let control = device.start().control();
    assert_plays_the_file(&control);
    let live = control.live.read();
    assert_eq!(live.evaluation.position_interpolation, interpolation);
}

/// A size changed on a start with a bridge is still there after one without.
#[test]
fn a_saved_grid_survives_a_save_without_a_bridge() {
    let device = Device::new("saved-grid");
    let mut config = Config::load(&device.path).unwrap();
    let render = config.render.as_mut().unwrap();
    crate::table_file::take_file_config(render, &TableKeys::default()).unwrap();
    let file = render.file_config.clone().unwrap();
    file.set_baseline(Box::new(render.clone()), false);
    let mut now = render.clone();
    now.evaluation_cartesian_x_size = Some(9);
    let mut saved = Config::load(&device.path).unwrap();
    let own = saved.render.clone().unwrap();
    file.keep_own(saved.render.as_mut().unwrap(), &now, &own, false);
    saved.save(&device.path).unwrap();
    let before = device.section("Main");
    assert_eq!(changes(&before), ["grid"]);

    let runtime = device.start();
    let control = runtime.control();
    assert_eq!(control.live.read().evaluation.cartesian.x_size, 9);
    save(&control);
    let after = device.section("Main");
    let key = "vbap_table_config_changes";
    assert_eq!(before[key], after[key]);
}

/// From a host on the file, through one that is not, and back.
#[test]
fn an_unsaved_change_survives_a_host_that_is_not_on_the_file() {
    for save_it in [false, true] {
        let device = Device::with_keys(&format!("through-{save_it}"), "");
        {
            let runtime = device.start_forced();
            let control = runtime.control();
            set_threshold(&control, 0.25);
            device.hand_over(&control);
        }
        {
            let runtime = device.start();
            let control = runtime.control();
            assert_eq!(speakers(&control), "L R C");
            assert_eq!(threshold(&control), 0.5);
            match save_it {
                true => save(&control),
                false => device.hand_over(&control),
            }
        }
        let runtime = device.start_forced();
        let control = runtime.control();
        assert_plays_the_file(&control);
        assert_eq!(threshold(&control), 0.25);
    }
}

/// What another host saved while this one ran on the file is not undone by a
/// Save of this one, which plays none of it; nor once it has saved what was
/// handed over to it.
#[test]
fn a_save_leaves_what_another_host_saved() {
    for handed_over in [false, true] {
        let device = Device::new(&format!("two-hosts-{handed_over}"));
        if handed_over {
            let runtime = device.start();
            set_threshold(&runtime.control(), 0.25);
            device.hand_over(&runtime.control());
        }
        let runtime = device.start();
        let control = runtime.control();
        if handed_over {
            save(&control);
        }
        let text = std::fs::read_to_string(&device.path).unwrap();
        let mut other: Value = serde_yaml_ng::from_str(&text).unwrap();
        let render = other["render"].as_mapping_mut().unwrap();
        render["current_layout"]["speakers"][2]["name"] = "M".into();
        render.remove("vbap_table_config");
        std::fs::write(&device.path, serde_yaml_ng::to_string(&other).unwrap()).unwrap();
        let before = device.section("Main");
        save(&control);
        let after = device.section("Main");
        assert_eq!(differing(&before, &after), [""; 0]);
        assert_eq!(after.get("vbap_table_config"), None);
    }
}

/// Off the file, a section without a layout is on the one a start gives it.
#[test]
fn the_layout_of_the_file_does_not_outlive_it() {
    let device = Device::new("no-own-layout");
    let config = |on: bool| {
        let table = serde_json::to_string(&device.dir.join("room.vbap")).unwrap();
        let text =
            format!("render:\n  osc: false\n  vbap_table: {table}\n  vbap_table_config: {on}\n");
        std::fs::write(&device.path, text).unwrap();
    };
    config(true);
    let runtime = device.start();
    let control = runtime.control();
    assert_plays_the_file(&control);
    config(false);
    let (socket, clients, cache) = wire();
    reload_config_in_place(&control, None, &socket, &clients, &cache);
    assert_eq!(control.editable_layout().speakers.len(), 12);
    let runtime = device.start();
    assert_eq!(speakers(&control), speakers(&runtime.control()));
}

/// A measured filter, not saved yet.
fn measure(control: &RendererControl, speaker: &str) {
    let taps = renderer::output_correction::FilterSamples::new(48_000, vec![0.5], 48_000).unwrap();
    control.live.write().inline_filters =
        Arc::new(BTreeMap::from([(speaker.to_string(), Arc::new(taps))]));
    control.mark_dirty();
}

fn filter_of(layout: &Value, speaker: &str) -> Option<String> {
    let layout: SpeakerLayout = serde_yaml_ng::from_value(layout.clone()).unwrap();
    let speaker = layout.speakers.into_iter().find(|s| s.name == speaker);
    speaker.and_then(|speaker| speaker.correction_filter)
}

/// The filter is the room's: it goes to the speaker of the device's own layout,
/// and is still used once the file has been made again.
#[test]
fn a_filter_measured_on_the_file_is_the_device_s() {
    let device = Device::new("filter");
    let mut config = Config::load(&device.path).unwrap();
    let own = config.render.as_mut().unwrap().current_layout.as_mut();
    own.unwrap().speakers[0].name = "FL".into();
    config.save(&device.path).unwrap();
    {
        let runtime = device.start();
        let control = runtime.control();
        measure(&control, "FL");
        save(&control);
    }
    let section = device.section("Main");
    assert!(filter_of(&section["current_layout"], "FL").is_some());
    assert_eq!(changes(&section), [""; 0]);

    // Also where the layout was changed on the file before the filter was: it is
    // the device's that is used.
    {
        let runtime = device.start();
        let control = runtime.control();
        control.live.write().speakers.get_mut(&1).unwrap().delay_ms = 4.0;
        save(&control);
    }
    let mut config = Config::load(&device.path).unwrap();
    let own = config.render.as_mut().unwrap().current_layout.as_mut();
    own.unwrap().speakers[0].correction_filter = Some("newer.wav".into());
    config.save(&device.path).unwrap();
    let control = device.start().control();
    assert_eq!(control.live.read().speakers[&1].delay_ms, 4.0);
    let filter = control.editable_layout().speakers[0]
        .correction_filter
        .clone();
    assert_eq!(filter.as_deref(), Some("newer.wav"));

    device.make_file("vbap_distance_model: linear\n");
    let control = device.start().control();
    assert!(
        control.editable_layout().speakers[0]
            .correction_filter
            .is_some()
    );
}

/// A speaker only the file has keeps its filter with the changed layout, and a
/// created profile has it too, delay edit or not.
#[test]
fn a_filter_of_a_speaker_the_device_does_not_have_is_kept() {
    for edit in [false, true] {
        let device = Device::new(&format!("filter-file-{edit}"));
        let runtime = device.start();
        let control = runtime.control();
        measure(&control, "BL");
        if edit {
            control.live.write().speakers.get_mut(&0).unwrap().delay_ms = 4.0;
        }
        device.message(&control, osc_contract::CONTROL_PROFILE_CREATE, "heard");
        save(&control);
        for profile in ["heard", "Main"] {
            let section = device.section(profile);
            assert_eq!(changes(&section), ["layout"], "{profile}");
            let layout = &section["vbap_table_config_changes"]["settings"]["current_layout"];
            assert!(filter_of(layout, "BL").is_some(), "{profile}");
        }
        let control = device.start().control();
        assert_plays_the_file(&control);
        assert!(
            control.editable_layout().speakers[2]
                .correction_filter
                .is_some()
        );
    }
}

/// Made while the file cannot be used, a profile is the device's own settings,
/// also once the file is back.
#[test]
fn a_profile_created_without_the_file_does_not_ask_for_it() {
    let device = Device::new("create-own");
    let table = device.dir.join("room.vbap");
    let bytes = std::fs::read(&table).unwrap();
    std::fs::remove_file(&table).unwrap();
    let runtime = device.start();
    let control = runtime.control();
    device.message(&control, osc_contract::CONTROL_PROFILE_CREATE, "heard");
    std::fs::write(&table, bytes).unwrap();
    device.switch(&control, "heard");
    assert_eq!(speakers(&control), "L R C");
}

/// What the command line plays in the place of a saved change is not saved in
/// its place.
#[test]
fn a_flag_does_not_replace_a_saved_change() {
    let device = Device::new("flag-over-change");
    {
        let runtime = device.start();
        set_threshold(&runtime.control(), 0.25);
        save(&runtime.control());
    }
    let before = device.section("Main");
    // Another value than the file's, and the file's own.
    for flag in [0.5, 0.75] {
        let mut config = Config::load(&device.path).unwrap();
        let render = config.render.as_mut().unwrap();
        crate::table_file::take_file_config(render, &TableKeys::default()).unwrap();
        render.distance_diffuse_threshold = Some(flag);
        let runtime = device.start_on(config, false);
        let control = runtime.control();
        assert_eq!(threshold(&control), flag);
        control.live.write().master_gain = 0.25;
        save(&control);
        let after = device.section("Main");
        let key = "vbap_table_config_changes";
        assert_eq!(before[key], after[key], "{flag}");
    }
}

/// The host's own layout plays on, whatever its speakers are called: a start
/// has it too.
#[test]
fn a_layout_the_host_was_given_outlives_the_file() {
    let device = Device::new("host-layout");
    let layout = device.dir.join("host.yaml");
    let speakers_of = "speakers:
  - { name: FL, azimuth: -40, elevation: 0 }
  - { name: FR, azimuth: 40, elevation: 0 }
  - { name: BL, azimuth: -100, elevation: 0 }
  - { name: BR, azimuth: 100, elevation: 0 }
";
    std::fs::write(&layout, speakers_of).unwrap();
    let mut config = Config::load(&device.path).unwrap();
    let bare: RenderConfig = serde_yaml_ng::from_str("osc: false").unwrap();
    config.profiles.insert("bare".into(), bare);
    config.save(&device.path).unwrap();
    let config = Config::load(&device.path).unwrap();
    let runtime = NoBridgeRuntime::build(NoBridgeSetup::embedded(
        Some(device.path.clone()),
        Some(config),
        false,
        Some(layout),
        Vec::new(),
        48_000,
        "no bridge".to_string(),
        None,
    ))
    .expect("a runtime");
    let control = runtime.control();
    device.switch(&control, "bare");
    assert_eq!(speakers(&control), "FL FR BL BR");
    assert_eq!(control.editable_layout().speakers[0].azimuth, -40.0);
}
