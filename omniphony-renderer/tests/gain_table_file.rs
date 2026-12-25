//! A renderer started from a gain table file: the same samples as without it,
//! from the `orender` CLI (`--vbap-table`) and from the embedded engine that
//! `liborender` runs inside mpv (`vbap_table` in its config); and what each
//! says of a file it cannot use.
//!
//! Runs with the reference bridge, which the dev-dependency builds, and the
//! demo in the repository: no external media.

mod common;
#[path = "common/process.rs"]
mod process;

use common::reference_bridge_path;
use orender_engine::Engine;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

/// Three crossover bands, on a grid small enough for a debug build and with
/// two object sizes.
const CONFIG: &str = "render:
  osc: false
  evaluation_grid: custom
  render_evaluation_mode: precomputed_cartesian
  evaluation_cartesian_x_size: 8
  evaluation_cartesian_y_size: 8
  evaluation_cartesian_z_size: 4
  evaluation_cartesian_z_neg_size: 1
  evaluation_object_size_intervals: 1
";

const LAYOUT: &str = "speakers:
  - { name: SW1, azimuth: -45, elevation: 0, freq_high: 80 }
  - { name: SW2, azimuth: 45, elevation: 0, freq_high: 80 }
  - { name: FL, azimuth: -30, elevation: 0, freq_low: 80 }
  - { name: FR, azimuth: 30, elevation: 0, freq_low: 80 }
  - { name: BL, azimuth: -135, elevation: 0, freq_low: 80 }
  - { name: BR, azimuth: 135, elevation: 0, freq_low: 80 }
  - { name: TFL, azimuth: -45, elevation: 45, freq_low: 200 }
  - { name: TFR, azimuth: 45, elevation: 45, freq_low: 200 }
";

const BANDS: usize = 3;
const TAKEN: &str = ": taken from the file";
const COMPUTED: &str = ": computed, as the file has none for it";

fn demo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/demo/spatial-demo.wav")
}

/// A directory with a config, a layout and the tables of the two.
struct Room(PathBuf);

impl Room {
    fn new(name: &str) -> Self {
        let work = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("gain_table_file_{name}"));
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).unwrap();
        let room = Self(work);
        room.configure(CONFIG);
        std::fs::write(room.path("room.yaml"), LAYOUT).unwrap();
        let (status, log) = room.orender(&["generate-vbap", "-o", "room.vbap"]);
        assert!(status.success(), "{log}");
        room
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn configure(&self, config: &str) {
        std::fs::write(self.path("config.yaml"), config).unwrap();
    }

    fn orender(&self, args: &[&str]) -> (ExitStatus, String) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_orender"));
        command
            .current_dir(&self.0)
            .args(["--config", "config.yaml"])
            .args(args)
            .args(["--speaker-layout", "room.yaml", "--bridge-path"])
            .arg(reference_bridge_path());
        process::run(&mut command, &self.path("orender.log"))
    }

    /// The CLI rendering the demo to a file: a run that ends by itself.
    fn run(&self, args: &[&str]) -> (ExitStatus, String) {
        let demo = demo();
        let mut all = vec![
            "render",
            demo.to_str().expect("utf-8 path"),
            "--enable-vbap",
        ];
        all.extend(["--output-backend", "file", "--output-file", "out.f32"]);
        all.extend(["--output-file-format", "raw-f32", "--loglevel", "info"]);
        all.extend(args);
        self.orender(&all)
    }

    /// The demo rendered by the CLI, and what it logged.
    fn render(&self, args: &[&str]) -> (Vec<u8>, String) {
        let (status, log) = self.run(args);
        assert!(status.success(), "{log}");
        let samples = std::fs::read(self.path("out.f32")).unwrap();
        assert!(samples.iter().any(|byte| *byte != 0), "a silent render");
        (samples, log)
    }

    /// The demo rendered by the embedded engine, and what it logged.
    fn render_embedded(&self) -> (Vec<u8>, String) {
        let last = live_log::records_since(0).last().map_or(0, |r| r.seq);
        let mut engine = Engine::from_paths(
            Some(&self.path("config.yaml")),
            Some(&self.path("room.yaml")),
            &[reference_bridge_path()],
            None,
            48_000,
        )
        .expect("an engine");
        let logged: Vec<String> = live_log::records_since(last)
            .into_iter()
            .map(|record| record.message)
            .collect();
        let mut samples = Vec::new();
        let mut take = |blocks: Vec<orender_engine::RenderedAudio>| {
            for sample in blocks.iter().flat_map(|block| &block.samples) {
                samples.extend_from_slice(&sample.to_le_bytes());
            }
            !blocks.is_empty()
        };
        for chunk in std::fs::read(demo()).unwrap().chunks(64 * 1024) {
            take(engine.process_raw(chunk).expect("process"));
        }
        while take(engine.drain().expect("drain")) {}
        (samples, logged.join("\n"))
    }
}

fn count(log: &str, line: &str) -> usize {
    log.matches(line).count()
}

#[test]
fn the_cli_renders_the_same_from_the_file() {
    let room = Room::new("cli");
    let (computed, log) = room.render(&[]);
    assert_eq!(count(&log, TAKEN), 0, "{log}");

    let (loaded, log) = room.render(&["--vbap-table", "room.vbap"]);
    assert_eq!(count(&log, TAKEN), BANDS, "{log}");
    assert_eq!(count(&log, COMPUTED), 0, "{log}");
    assert!(loaded == computed, "the file changes what is rendered");

    // Another room: no table of the file is its own.
    room.configure(&format!("{CONFIG}  room_ratio: \"1,1.7,0.6\"\n"));
    let (other, _) = room.render(&[]);
    let (mismatched, log) = room.render(&["--vbap-table", "room.vbap"]);
    assert_eq!(count(&log, TAKEN), 0, "{log}");
    assert_eq!(count(&log, COMPUTED), BANDS, "{log}");
    assert!(log.contains("room ratio is 1 1.7 0.6 here and"), "{log}");
    assert!(
        mismatched == other,
        "a table that does not match was rendered"
    );
    assert!(other != computed, "the room changes nothing here");
}

#[test]
fn the_cli_refuses_a_flag_naming_a_file_it_cannot_use() {
    let room = Room::new("cli_refusal");
    let mut damaged = std::fs::read(room.path("room.vbap")).unwrap();
    let middle = damaged.len() / 2;
    damaged[middle] ^= 1;
    std::fs::write(room.path("damaged.vbap"), damaged).unwrap();
    for (file, reason) in [
        ("missing.vbap", "missing.vbap"),
        ("damaged.vbap", "truncated or damaged"),
        ("room.yaml", "not a gain table file"),
    ] {
        let (status, log) = room.run(&["--vbap-table", file]);
        assert!(!status.success(), "{file}: rendered");
        assert!(log.contains(reason), "{log}");
        assert!(!room.path("out.f32").exists(), "{file}: output opened");
    }
}

/// What mpv gets: the key of the config, no flag. One test, as the logger is
/// the process's.
#[test]
fn the_embedded_engine_renders_the_same_from_the_file() {
    live_log::init_logger(log::LevelFilter::Info, false).expect("the only logger");
    let room = Room::new("embedded");
    let (computed, _) = room.render_embedded();

    let key = |file: &str| {
        let path = serde_json::to_string(&room.path(file)).expect("a path");
        format!("{CONFIG}  vbap_table: {path}\n")
    };
    room.configure(&key("room.vbap"));
    let (loaded, log) = room.render_embedded();
    assert_eq!(count(&log, TAKEN), BANDS, "{log}");
    assert_eq!(count(&log, COMPUTED), 0, "{log}");
    assert!(loaded == computed, "the file changes what is rendered");

    // A player goes on without the file, and says so.
    room.configure(&key("missing.vbap"));
    let (without, log) = room.render_embedded();
    assert_eq!(count(&log, TAKEN), 0, "{log}");
    assert!(log.contains("are computed instead"), "{log}");
    assert!(without == computed);
}
