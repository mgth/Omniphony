//! `orender generate-vbap`: the gain tables of a config, in a file.

use renderer::gain_tables::GainTables;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A grid small enough for a debug build.
const GRID: &str = "render:
  evaluation_grid: custom
  render_evaluation_mode: precomputed_cartesian
  evaluation_cartesian_x_size: 6
  evaluation_cartesian_y_size: 6
  evaluation_cartesian_z_size: 3
  evaluation_cartesian_z_neg_size: 1
";

/// A layout of three crossover bands: two subs, large ears, small heights.
const BANDED: &str = "speakers:
  - { name: SW1, azimuth: -45, elevation: 0, freq_high: 80 }
  - { name: SW2, azimuth: 45, elevation: 0, freq_high: 80 }
  - { name: FL, azimuth: -30, elevation: 0, freq_low: 80 }
  - { name: FR, azimuth: 30, elevation: 0, freq_low: 80 }
  - { name: BL, azimuth: -135, elevation: 0, freq_low: 80 }
  - { name: BR, azimuth: 135, elevation: 0, freq_low: 80 }
  - { name: TFL, azimuth: -45, elevation: 45, freq_low: 200 }
  - { name: TFR, azimuth: 45, elevation: 45, freq_low: 200 }
";

struct Run {
    output: Output,
    file: PathBuf,
}

impl Run {
    /// `orender generate-vbap` in a directory of its own, on `config`, for
    /// the banded layout.
    fn new(name: &str, config: &str, args: &[&str]) -> Self {
        Self::with_config(name, config, "config.yaml", args)
    }

    /// [`Self::new`], with `named` given as the config file.
    fn with_config(name: &str, config: &str, named: &str, args: &[&str]) -> Self {
        let work = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("generate_vbap_{name}"));
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("config.yaml"), config).unwrap();
        std::fs::write(work.join("room.yaml"), BANDED).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_orender"))
            .current_dir(&work)
            .args(["--config", named, "generate-vbap"])
            .args(["--speaker-layout", "room.yaml", "-o", "room.vbap"])
            .args(args)
            .env_remove("ORENDER_BRIDGE_FILE")
            .env_remove("ORENDER_BRIDGE_DIR")
            .output()
            .expect("run orender");
        Self {
            output,
            file: work.join("room.vbap"),
        }
    }

    fn text(&self) -> String {
        [&self.output.stdout, &self.output.stderr]
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .concat()
    }

    fn refused(&self, reason: &str) {
        assert!(!self.output.status.success(), "{}", self.text());
        assert!(self.text().contains(reason), "{}", self.text());
        assert!(!self.file.exists(), "a refusal leaves no file");
    }
}

#[test]
fn a_banded_layout_makes_a_file_with_a_table_per_band() {
    let run = Run::new("banded", GRID, &[]);
    assert!(run.output.status.success(), "{}", run.text());
    let tables = GainTables::read(&run.file).expect("a file this build reads");
    assert_eq!(tables.len(), 3, "{}", run.text());
}

#[test]
fn what_makes_no_table_is_refused_with_the_reason() {
    let realtime = GRID.replace("precomputed_cartesian", "realtime");
    Run::new("realtime", &realtime, &[]).refused("realtime");
    Run::new("broken_config", "render: [", &[]).refused("fix it first");
    Run::new("old_grid_flag", GRID, &["--az-res", "2"]).refused("evaluation_grid");
}

/// What was asked for by name is not replaced by a default.
#[test]
fn a_file_named_and_not_there_is_refused() {
    Run::new("bridge", GRID, &["--bridge-path", "missing-bridge.so"]).refused("missing-bridge.so");
    let config = Run::with_config("config", GRID, "typo.yaml", &[]);
    config.refused("no config file at typo.yaml");
}
