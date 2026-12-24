//! `orender render <file> --output-backend file`: an offline render, driven
//! through the built binary with the reference bridge and the bundled demo.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Far above what the 2.5 s demo takes even in a debug build; only a run that
/// does not end on its own gets near it.
const EXIT_DEADLINE: Duration = Duration::from_secs(60);

/// Speakers in `layouts/7.1.4.yaml`, i.e. the rendered channel count.
const LAYOUT_CHANNELS: u64 = 12;

fn manifest_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn reference_bridge_path() -> PathBuf {
    let exe = Path::new(env!("CARGO_BIN_EXE_orender"));
    find_reference_bridge(exe.parent().expect("binary directory"))
        .unwrap_or_else(|| panic!("reference bridge not built near {}", exe.display()))
}

/// The reference bridge cdylib cargo built for this run, searched from `start`
/// upwards. Cargo puts a dependency's cdylib in `deps/` beside the binaries
/// (a workspace build also copies it next to them); the newer build-dir layout
/// (cargo nightly) puts it in `build/reference_bridge/<hash>/out/` under the
/// profile directory instead. The most recent of several builds wins.
fn find_reference_bridge(start: &Path) -> Option<PathBuf> {
    let name = format!(
        "{}reference_bridge{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let modified = |p: &Path| p.metadata().and_then(|m| m.modified()).ok();
    for dir in start.ancestors().take(5) {
        let mut found: Vec<PathBuf> = vec![dir.join(&name), dir.join("deps").join(&name)];
        if let Ok(entries) = std::fs::read_dir(dir.join("build").join("reference_bridge")) {
            found.extend(entries.flatten().map(|e| e.path().join("out").join(&name)));
        }
        if let Some(path) = found
            .into_iter()
            .filter(|p| p.is_file())
            .max_by_key(|p| modified(p))
        {
            return Some(path);
        }
    }
    None
}

/// Audio frames in a canonical PCM WAV: the `data` chunk over the block align.
fn wav_frame_count(wav: &[u8]) -> u64 {
    let block_align = u16::from_le_bytes([wav[32], wav[33]]) as u64;
    let mut pos = 12;
    while pos + 8 <= wav.len() {
        let id = &wav[pos..pos + 4];
        let len = u32::from_le_bytes(wav[pos + 4..pos + 8].try_into().unwrap()) as usize;
        if id == b"data" {
            return len as u64 / block_align;
        }
        pos += 8 + len + (len & 1);
    }
    panic!("no data chunk");
}

/// Render the demo offline with `config` (a `config.yaml`, or none) through
/// the 7.1.4 layout, in a fresh work directory named `name`; returns the raw
/// f32 output. Panics when the run fails or does not end on its own.
fn render_demo(name: &str, config: Option<&str>) -> Vec<u8> {
    render_demo_on(name, config, &manifest_dir().join("../layouts/7.1.4.yaml"))
}

/// [`render_demo`] through the layout file `layout`.
fn render_demo_on(name: &str, config: Option<&str>, layout: &Path) -> Vec<u8> {
    run_demo(name, config, layout, &[]).0
}

/// [`render_demo_on`] with `flags` added to the command line; returns the
/// output and what the run logged (warnings and errors).
fn run_demo(name: &str, config: Option<&str>, layout: &Path, flags: &[&str]) -> (Vec<u8>, String) {
    let input = manifest_dir().join("assets/demo/spatial-demo.wav");
    let work = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&work);
    // A config directory of its own keeps the run off any per-user config.
    let config_dir = work.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    if let Some(config) = config {
        std::fs::write(config_dir.join("config.yaml"), config).unwrap();
    }
    let output = work.join("out.f32");
    let log = work.join("stderr.log");

    let mut child = Command::new(env!("CARGO_BIN_EXE_orender"))
        .arg("render")
        .arg(&input)
        .arg("--bridge-path")
        .arg(reference_bridge_path())
        .args(["--enable-vbap", "--speaker-layout"])
        .arg(layout)
        .args(["--output-backend", "file", "--output-file"])
        .arg(&output)
        .args(["--output-file-format", "raw-f32"])
        .args(["--no-osc", "--loglevel", "warn"])
        .args(flags)
        .env("OMNIPHONY_CONFIG_DIR", &config_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .expect("spawn orender");

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait on orender") {
            break status;
        }
        if started.elapsed() > EXIT_DEADLINE {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "orender still running {EXIT_DEADLINE:?} after start: the render did not end \
                 at the end of its input\n{}",
                std::fs::read_to_string(&log).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        status.success(),
        "orender exited with {status}\n{}",
        std::fs::read_to_string(&log).unwrap_or_default()
    );
    (
        std::fs::read(&output).unwrap(),
        std::fs::read_to_string(&log).unwrap(),
    )
}

/// A non-continuous file render ends by itself once the input is exhausted,
/// successfully, with every input frame rendered. The CLI used to keep a frame
/// sender of its own beside the decoder thread's, so the channel never closed
/// at the end of the file and the process idled until it was killed.
#[test]
fn file_render_exits_at_end_of_input_with_full_output() {
    let output = render_demo("file_render_exits_at_eof", None);
    let input = manifest_dir().join("assets/demo/spatial-demo.wav");
    let frames = wav_frame_count(&std::fs::read(&input).unwrap());
    assert_eq!(
        output.len() as u64,
        frames * LAYOUT_CHANNELS * 4,
        "rendered output is not the whole input ({frames} frames x {LAYOUT_CHANNELS} channels)"
    );
}

/// An offline binaural render is reproducible, and renders the HRIR set it
/// was asked for from its first frame. The set is built off the audio thread
/// for a live stream; an offline render used to take the swap at whichever
/// block the build happened to finish by, so it opened on the default set
/// and two renders of one file differed.
#[test]
fn binaural_file_render_is_deterministic_from_the_first_frame() {
    const PINNA: &str = "render:\n  binaural:\n    output_mode: binaural\n    \
                         hrir_source: \"pinna:rd:120:70\"\n";
    const DEFAULT_SET: &str = "render:\n  binaural:\n    output_mode: binaural\n";
    let first = render_demo("binaural_determinism_a", Some(PINNA));
    let second = render_demo("binaural_determinism_b", Some(PINNA));
    assert!(
        first == second,
        "two offline renders of the same file differ"
    );
    let default_set = render_demo("binaural_determinism_default", Some(DEFAULT_SET));
    assert_eq!(first.len(), default_set.len());
    // The demo is not silent at its start: the requested set shows from the
    // first stereo frame (8 bytes), not once a build lands.
    let first_difference = first
        .iter()
        .zip(&default_set)
        .position(|(a, b)| a != b)
        .expect("the requested set is never heard");
    assert!(
        first_difference < 8 * 480,
        "the render opens on the default set (first difference at byte {first_difference})"
    );
}

/// A correction filter named in the layout file reaches the render: the
/// speaker it belongs to comes out through it (half the level, two samples
/// later), and every output, filtered or not, one block of the correction
/// stage (127 samples) later than without it.
#[test]
fn a_correction_filter_in_the_layout_filters_its_speaker() {
    let work = Path::new(env!("CARGO_TARGET_TMPDIR")).join("correction_layout");
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).unwrap();
    let filter = work.join("fl.wav");
    let taps = [0.0f32, 0.0, 0.5];
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36u32 + 12).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&3u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&48_000u32.to_le_bytes());
    wav.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
    wav.extend_from_slice(&4u16.to_le_bytes());
    wav.extend_from_slice(&32u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&12u32.to_le_bytes());
    for t in taps {
        wav.extend_from_slice(&t.to_le_bytes());
    }
    std::fs::write(&filter, wav).unwrap();
    // The first speaker of the layout (FL) takes the filter.
    let original = manifest_dir().join("../layouts/7.1.4.yaml");
    // Line endings as checked out (CRLF on Windows) normalised first, so the
    // edit below finds its line on every platform.
    let text = std::fs::read_to_string(&original)
        .unwrap()
        .replace("\r\n", "\n");
    let filtered = text.replacen(
        "    delay_ms: 0\n",
        &format!(
            "    delay_ms: 0\n    correction_filter: {:?}\n",
            filter.to_string_lossy()
        ),
        1,
    );
    assert_ne!(filtered, text);
    let layout = work.join("layout.yaml");
    std::fs::write(&layout, filtered).unwrap();

    let samples = |bytes: Vec<u8>| -> Vec<f32> {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect()
    };
    let dry = samples(render_demo_on("correction_dry", None, &original));
    let wet = samples(render_demo_on("correction_wet", None, &layout));
    assert_eq!(dry.len(), wet.len());
    let channels = LAYOUT_CHANNELS as usize;
    let frames = dry.len() / channels;
    let at = |s: &[f32], n: usize, c: usize| s[n * channels + c];
    let latency = 127;
    let fl_energy: f32 = (0..frames).map(|n| at(&dry, n, 0).powi(2)).sum();
    assert!(fl_energy > 1e-3, "the demo reaches FL");
    for n in latency + 2..frames {
        let want = 0.5 * at(&dry, n - latency - 2, 0);
        assert!((at(&wet, n, 0) - want).abs() < 1e-5, "FL at {n}");
        for c in 1..channels {
            assert!(
                (at(&wet, n, c) - at(&dry, n - latency, c)).abs() < 1e-6,
                "channel {c} at {n}"
            );
        }
    }
}

/// The command line reads the section into a scratch state of its own before
/// the renderer is seeded from it: a value the option does not take is logged
/// once all the same, with the value the run uses; not at all when a flag
/// replaces it, or when the section says nothing.
#[test]
fn a_config_value_out_of_range_is_logged_once() {
    let layout = manifest_dir().join("../layouts/7.1.4.yaml");
    let logged = |name: &str, config: &str, flags: &[&str]| -> Vec<String> {
        let (_, log) = run_demo(name, Some(config), &layout, flags);
        log.lines()
            .filter_map(|line| line.find("config: ").map(|at| line[at..].to_owned()))
            .collect()
    };
    let hostile = "render:\n  drc_weight: -.inf\n  hybrid_curve_smoothing: 2\n";
    let smoothing = "config: hybrid_curve_smoothing = 2 is outside what the option accepts; \
                     using 1.0";
    let weight = "config: drc_weight = -inf is outside what the option accepts; using 1.0";
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut lines = logged("log_hostile", hostile, &[]);
            lines.sort();
            assert_eq!(lines, [weight, smoothing]);
        });
        scope.spawn(|| {
            let lines = logged("log_overridden", hostile, &["--drc-weight", "0.5"]);
            assert_eq!(lines, [smoothing]);
        });
        scope.spawn(|| {
            let empty = logged("log_empty", "render: {}\n", &[]);
            assert_eq!(empty, Vec::<String>::new());
        });
    });
}
