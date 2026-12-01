//! The head-tracker helper supervisor against a fake `omniphony-tracker`.
//!
//! This test binary is its own fake helper: started as `<self> run --source
//! … --output stdio [--sony-port N]` it plays one, otherwise it runs the
//! tests (hence `harness = false`). No real hardware, no real helper, no
//! script interpreter.
//!
//! Fake helper behaviours, picked by the arguments:
//!
//! - `--source nx`, or `sony` on any port but those below: a banner, a
//!   stderr line, `scanning` then `receiving` (device `Fake NX` / `Fake
//!   Sony`, battery 80), then a pose every 10 ms until its stdin closes (45°
//!   of yaw for the Nx, 90° for Sony).
//! - `--source sony --sony-port 1`: reports an error and exits at once.
//! - `--source sony --sony-port 2`: reports `waiting` and ignores its
//!   stdin's EOF, so only a kill stops it.

use orender_engine::head_tracker::{EngineLink, HelperSpec, Supervisor, SupervisorConfig};
use renderer::binaural::{
    HeadPose, HeadTrackerStatus, HeadTrackingFormat, HeadTrackingSource, HelperState,
};
use renderer::live_params::{OutputMode, RendererControl};
use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("run") {
        fake_helper(&args[2..]);
        return;
    }
    run_tests(&args[1..]);
}

// ── The fake helper ─────────────────────────────────────────────────────────

fn fake_helper(args: &[String]) {
    let value = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    assert_eq!(value("--output").as_deref(), Some("stdio"));
    let source = value("--source").expect("--source");
    let port: u16 = value("--sony-port").map_or(0, |p| p.parse().expect("port"));
    let mut out = std::io::stdout().lock();
    let mut say = |line: &str| {
        if writeln!(out, "{line}").and_then(|_| out.flush()).is_err() {
            std::process::exit(0);
        }
    };
    match (source.as_str(), port) {
        ("sony", 1) => {
            say(r#"S {"state":"error","message":"crash"}"#);
            std::process::exit(3);
        }
        ("sony", 2) => {
            say(r#"S {"state":"waiting","message":"deaf to EOF"}"#);
            loop {
                std::thread::sleep(Duration::from_secs(60));
            }
        }
        _ => {}
    }
    // Exit when the engine closes our stdin.
    std::thread::spawn(|| {
        let mut sink = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut sink);
        std::process::exit(0);
    });
    let device = if source == "nx" {
        "Fake NX"
    } else {
        "Fake Sony"
    };
    eprintln!("fake helper: {source} starting");
    say("fake omniphony-tracker 0.0.0");
    say(r#"S {"state":"scanning","device":null,"battery":null,"message":null}"#);
    say(&format!(
        r#"S {{"state":"receiving","device":"{device}","battery":80,"message":null}}"#
    ));
    // 45° about the sensor's z axis for the Nx, 90° for Sony, in `quat`
    // order (x y z w): which helper a pose came from shows in the head.
    let pose = if source == "nx" {
        "P 0 0 0.38268343 0.9238795"
    } else {
        "P 0 0 0.70710677 0.70710677"
    };
    loop {
        say(pose);
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ── A tiny runner ───────────────────────────────────────────────────────────

fn run_tests(args: &[String]) {
    let tests: &[(&str, fn())] = &[
        (
            "poses_and_status_reach_the_engine",
            poses_and_status_reach_the_engine,
        ),
        (
            "the_engine_link_follows_the_live_options",
            the_engine_link_follows_the_live_options,
        ),
        (
            "a_helper_deaf_to_eof_is_killed_and_reaped_at_shutdown",
            a_helper_deaf_to_eof_is_killed_and_reaped_at_shutdown,
        ),
        (
            "a_missing_helper_is_a_status_not_a_crash",
            a_missing_helper_is_a_status_not_a_crash,
        ),
        (
            "an_exiting_helper_is_restarted",
            an_exiting_helper_is_restarted,
        ),
        (
            "the_next_engine_takes_over_a_lingering_helper",
            the_next_engine_takes_over_a_lingering_helper,
        ),
        (
            "a_handoff_to_another_source_never_turns_the_head_with_the_old_one",
            a_handoff_to_another_source_never_turns_the_head_with_the_old_one,
        ),
        (
            "a_switch_to_osc_with_no_render_silences_the_helper_at_once",
            a_switch_to_osc_with_no_render_silences_the_helper_at_once,
        ),
        (
            "a_switch_to_another_helper_with_no_render_silences_the_old_one",
            a_switch_to_another_helper_with_no_render_silences_the_old_one,
        ),
        (
            "a_switch_to_speakers_with_no_render_silences_the_helper_at_once",
            a_switch_to_speakers_with_no_render_silences_the_helper_at_once,
        ),
    ];
    if args.iter().any(|a| a == "--list") {
        for (name, _) in tests {
            println!("{name}: test");
        }
        return;
    }
    let filter = args.iter().find(|a| !a.starts_with('-'));
    let mut failed = Vec::new();
    let mut ran = 0;
    for (name, test) in tests {
        if filter.is_some_and(|f| !name.contains(f.as_str())) {
            continue;
        }
        ran += 1;
        let ok = std::panic::catch_unwind(test).is_ok();
        println!("test {name} ... {}", if ok { "ok" } else { "FAILED" });
        if !ok {
            failed.push(*name);
        }
    }
    println!(
        "\ntest result: {}. {} passed; {} failed",
        if failed.is_empty() { "ok" } else { "FAILED" },
        ran - failed.len(),
        failed.len()
    );
    if !failed.is_empty() {
        std::process::exit(101);
    }
}

// ── Helpers ─────────────────────────────────────────────────────────────────

fn quick_config() -> SupervisorConfig {
    SupervisorConfig {
        linger: Duration::ZERO,
        backoff_min: Duration::from_millis(50),
        backoff_max: Duration::from_millis(200),
        stop_grace: Duration::from_millis(300),
        healthy_run: Duration::from_secs(30),
    }
}

fn this_exe() -> String {
    std::env::current_exe()
        .expect("test binary path")
        .to_string_lossy()
        .into_owned()
}

/// A control tracking `source` through this binary as the helper, with the
/// user's own OSC address and format set (they must survive untouched).
fn tracked_control(source: HeadTrackingSource, sony_port: u16) -> Arc<RendererControl> {
    let control = renderer::test_support::fixture_control();
    {
        let mut live = control.live.write();
        live.binaural.output_mode = OutputMode::Binaural;
        let tracking = &mut live.binaural.tracking;
        tracking.address = Some("/my/rotation".into());
        tracking.format = HeadTrackingFormat::Euler;
        tracking.smoothing = 0.0;
        tracking.source = source;
        tracking.sony_port = sony_port;
        tracking.helper_path = Some(this_exe());
    }
    control
}

fn spec_of(control: &RendererControl) -> Option<HelperSpec> {
    HelperSpec::from_tracking(&control.live.read().binaural.tracking)
}

fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

const WAIT: Duration = Duration::from_secs(10);

/// The process is gone *and reaped*: a zombie keeps its `/proc` entry.
/// Checked where `/proc` tells; elsewhere the supervisor's count stands.
fn reaped(pid: u32) -> bool {
    if cfg!(target_os = "linux") {
        !std::path::Path::new(&format!("/proc/{pid}")).exists()
    } else {
        true
    }
}

fn user_settings_untouched(control: &RendererControl) {
    let live = control.live.read();
    assert_eq!(
        live.binaural.tracking.address.as_deref(),
        Some("/my/rotation")
    );
    assert_eq!(live.binaural.tracking.format, HeadTrackingFormat::Euler);
}

fn snapshot(control: &Arc<RendererControl>) -> serde_json::Value {
    let brir_layout_error = control.brir_layout().err();
    let live = control.live.read();
    let json = runtime_control::snapshot::build_renderer_state_json(
        &live,
        &control.active_topology(),
        1.0,
        control.available_backends(),
        control.plugin_params(),
        &[],
        "[]",
        "{}",
        control.crossover_info(),
        &control.binaural_hrir_status(),
        &control.binaural_brir_status(),
        brir_layout_error,
        &control.head_tracker_status(),
    );
    serde_json::from_str(&json).expect("snapshot is JSON")
}

fn state_of(control: &RendererControl) -> HelperState {
    control.head_tracker_status().state
}

// ── Tests ───────────────────────────────────────────────────────────────────

fn poses_and_status_reach_the_engine() {
    let control = tracked_control(HeadTrackingSource::Nx, 4243);
    let supervisor = Supervisor::new(quick_config());
    let generation = control.live_state_generation();
    let _id = supervisor.attach(Arc::clone(&control), None, spec_of(&control));

    assert!(
        wait_until(WAIT, || {
            control.live.read().binaural.head_pose != HeadPose::identity()
                && state_of(&control) == HelperState::Receiving
        }),
        "no pose or no status: {:?}",
        control.head_tracker_status()
    );
    assert_eq!(
        *control.head_tracker_status(),
        HeadTrackerStatus {
            state: HelperState::Receiving,
            device: Some("Fake NX".into()),
            battery: Some(80.0),
            message: None,
        }
    );
    // The status went out with the state; the poses do not rebroadcast it.
    assert!(control.live_state_generation() > generation);
    let settled = control.live_state_generation();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        control.live_state_generation(),
        settled,
        "poses must not rebroadcast the whole state"
    );

    let json = snapshot(&control);
    let tracking = &json["binaural"]["tracking"];
    assert_eq!(tracking["source"], "nx");
    assert_eq!(tracking["helper"]["state"], "receiving");
    assert_eq!(tracking["helper"]["device"], "Fake NX");
    assert_eq!(tracking["helper"]["battery"], 80.0);
    assert_eq!(tracking["helper"]["message"], serde_json::Value::Null);
    assert_eq!(tracking["address"], "/my/rotation");
    assert_eq!(tracking["format"], "euler");
    user_settings_untouched(&control);

    let pid = supervisor.helper_pid().expect("running");
    supervisor.shutdown();
    let (spawned, reaped_count) = supervisor.helper_counts();
    assert_eq!((spawned, reaped_count), (1, 1));
    assert!(reaped(pid), "helper {pid} not reaped at shutdown");
    assert_eq!(state_of(&control), HelperState::Off);
}

fn the_engine_link_follows_the_live_options() {
    let control = tracked_control(HeadTrackingSource::Osc, 4243);
    let supervisor: &'static Supervisor = Box::leak(Box::new(Supervisor::new(quick_config())));
    let mut link = EngineLink::new(supervisor, Arc::clone(&control));

    // The OSC source spawns nothing.
    link.sync();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(supervisor.helper_counts(), (0, 0));

    // A helper source, binaural output: the helper starts.
    control.live.write().binaural.tracking.source = HeadTrackingSource::Nx;
    link.sync();
    assert!(wait_until(WAIT, || supervisor.helper_pid().is_some()));
    let first = supervisor.helper_pid().unwrap();

    // Speakers: no head to track, the helper stops and is reaped.
    control.live.write().binaural.output_mode = OutputMode::SpeakerArray;
    link.sync();
    assert!(wait_until(WAIT, || supervisor.helper_pid().is_none()));
    assert!(wait_until(WAIT, || reaped(first)), "{first} not reaped");
    assert!(wait_until(WAIT, || state_of(&control) == HelperState::Off));

    // Back to headphones, then another source: a restart, the old one reaped.
    control.live.write().binaural.output_mode = OutputMode::Binaural;
    link.sync();
    assert!(wait_until(WAIT, || supervisor.helper_pid().is_some()));
    let second = supervisor.helper_pid().unwrap();
    {
        let mut live = control.live.write();
        live.binaural.tracking.source = HeadTrackingSource::Sony;
        live.binaural.tracking.sony_port = 4250;
    }
    link.sync();
    assert!(wait_until(WAIT, || {
        supervisor.helper_pid().is_some_and(|pid| pid != second)
            && control.head_tracker_status().device.as_deref() == Some("Fake Sony")
    }));
    assert!(wait_until(WAIT, || reaped(second)), "{second} not reaped");

    // Back to OSC: stopped, and the user's address and format are intact.
    control.live.write().binaural.tracking.source = HeadTrackingSource::Osc;
    link.sync();
    assert!(wait_until(WAIT, || supervisor.helper_pid().is_none()));
    user_settings_untouched(&control);

    // The engine goes away: nothing left running.
    control.live.write().binaural.tracking.source = HeadTrackingSource::Nx;
    link.sync();
    assert!(wait_until(WAIT, || supervisor.helper_pid().is_some()));
    let last = supervisor.helper_pid().unwrap();
    drop(link);
    assert!(wait_until(WAIT, || supervisor.helper_pid().is_none()));
    assert!(wait_until(WAIT, || reaped(last)), "{last} not reaped");
    let (spawned, reaped_count) = supervisor.helper_counts();
    assert_eq!(spawned, reaped_count);
    assert_eq!(spawned, 4);
    supervisor.shutdown();
}

fn a_helper_deaf_to_eof_is_killed_and_reaped_at_shutdown() {
    let control = tracked_control(HeadTrackingSource::Sony, 2);
    let supervisor = Supervisor::new(quick_config());
    let _id = supervisor.attach(Arc::clone(&control), None, spec_of(&control));
    assert!(wait_until(WAIT, || state_of(&control) == HelperState::Waiting));
    let pid = supervisor.helper_pid().expect("running");
    let started = Instant::now();
    supervisor.shutdown();
    assert!(
        started.elapsed() >= Duration::from_millis(250),
        "the grace period comes before the kill"
    );
    assert_eq!(supervisor.helper_counts(), (1, 1));
    assert!(reaped(pid), "helper {pid} not reaped");
}

fn a_missing_helper_is_a_status_not_a_crash() {
    let control = tracked_control(HeadTrackingSource::Nx, 4243);
    let missing = std::env::current_exe()
        .unwrap()
        .with_file_name("no-such-dir")
        .join("omniphony-tracker");
    control.live.write().binaural.tracking.helper_path =
        Some(missing.to_string_lossy().into_owned());
    let supervisor = Supervisor::new(quick_config());
    let id = supervisor.attach(Arc::clone(&control), None, spec_of(&control));
    assert!(wait_until(WAIT, || state_of(&control) == HelperState::Missing));
    let status = control.head_tracker_status();
    assert!(
        status
            .message
            .as_deref()
            .is_some_and(|m| m.contains("no-such-dir")),
        "{status:?}"
    );
    // Retried, still missing, never spawned, never panicked.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(state_of(&control), HelperState::Missing);
    assert_eq!(supervisor.helper_counts(), (0, 0));
    assert_eq!(
        snapshot(&control)["binaural"]["tracking"]["helper"]["state"],
        "missing"
    );

    // Pointing it at a real helper recovers at once.
    control.live.write().binaural.tracking.helper_path = Some(this_exe());
    supervisor.request(id, spec_of(&control));
    assert!(wait_until(WAIT, || state_of(&control) == HelperState::Receiving));
    supervisor.shutdown();
    let (spawned, reaped_count) = supervisor.helper_counts();
    assert_eq!(spawned, reaped_count);
}

fn an_exiting_helper_is_restarted() {
    let control = tracked_control(HeadTrackingSource::Sony, 1);
    let supervisor = Supervisor::new(quick_config());
    let _id = supervisor.attach(Arc::clone(&control), None, spec_of(&control));
    assert!(
        wait_until(WAIT, || supervisor.helper_counts().0 >= 3),
        "not restarted: {:?}",
        supervisor.helper_counts()
    );
    assert!(wait_until(WAIT, || state_of(&control) == HelperState::Error));
    supervisor.shutdown();
    let (spawned, reaped_count) = supervisor.helper_counts();
    assert_eq!(spawned, reaped_count, "every restarted helper is reaped");
}

fn the_next_engine_takes_over_a_lingering_helper() {
    let supervisor = Supervisor::new(SupervisorConfig {
        linger: Duration::from_millis(500),
        ..quick_config()
    });
    let first = tracked_control(HeadTrackingSource::Nx, 4243);
    let id = supervisor.attach(Arc::clone(&first), None, spec_of(&first));
    assert!(wait_until(WAIT, || state_of(&first) == HelperState::Receiving));
    let pid = supervisor.helper_pid().unwrap();

    // A track change: the engine goes, the next one comes with the same
    // options and keeps the same helper.
    supervisor.detach(id);
    let next = tracked_control(HeadTrackingSource::Nx, 4243);
    let id = supervisor.attach(Arc::clone(&next), None, spec_of(&next));
    assert_eq!(
        state_of(&next),
        HelperState::Receiving,
        "the status is handed over"
    );
    assert!(wait_until(WAIT, || {
        next.live.read().binaural.head_pose != HeadPose::identity()
    }));
    assert_eq!(supervisor.helper_pid(), Some(pid), "no restart on handoff");

    // The last engine goes: the helper outlives it by the linger only.
    supervisor.detach(id);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(supervisor.helper_pid(), Some(pid), "lingers");
    assert!(wait_until(WAIT, || supervisor.helper_pid().is_none()));
    assert!(wait_until(WAIT, || reaped(pid)));
    supervisor.shutdown();
    assert_eq!(supervisor.helper_counts(), (1, 1));
}

/// A player hands over from an engine on the Sony app to one on the Nx: the
/// Sony helper still prints until the supervisor gets round to stopping it,
/// and none of that may turn the new engine's head or reach its clients.
/// Every pose the new engine publishes is the Nx one.
fn a_handoff_to_another_source_never_turns_the_head_with_the_old_one() {
    let supervisor = Supervisor::new(SupervisorConfig {
        linger: Duration::from_millis(500),
        ..quick_config()
    });
    let sony = tracked_control(HeadTrackingSource::Sony, 4250);
    let sony_id = supervisor.attach(Arc::clone(&sony), None, spec_of(&sony));
    assert!(wait_until(WAIT, || {
        state_of(&sony) == HelperState::Receiving
            && sony.live.read().binaural.head_pose != HeadPose::identity()
    }));
    let sony_pose = sony.live.read().binaural.head_pose;
    let sony_pid = supervisor.helper_pid().unwrap();

    let published = Arc::new(std::sync::Mutex::new(Vec::new()));
    let publisher: orender_engine::head_tracker::PosePublisher = {
        let published = Arc::clone(&published);
        Arc::new(move |control: &RendererControl| {
            published
                .lock()
                .unwrap()
                .push(control.live.read().binaural.head_pose);
        })
    };
    let nx = tracked_control(HeadTrackingSource::Nx, 4250);
    let nx_id = supervisor.attach(Arc::clone(&nx), Some(publisher), spec_of(&nx));
    supervisor.detach(sony_id);
    assert!(wait_until(WAIT, || {
        nx.head_tracker_status().device.as_deref() == Some("Fake NX")
            && published.lock().unwrap().len() >= 5
    }));
    assert!(
        wait_until(WAIT, || reaped(sony_pid)),
        "{sony_pid} not reaped"
    );
    let nx_pose = nx.live.read().binaural.head_pose;
    assert_ne!(nx_pose, sony_pose, "the fake helpers print distinct poses");
    let published = published.lock().unwrap();
    assert!(
        published.iter().all(|pose| *pose == nx_pose),
        "a Sony pose reached the Nx engine's clients: {published:?}"
    );
    supervisor.detach(nx_id);
    supervisor.shutdown();
    let (spawned, reaped_count) = supervisor.helper_counts();
    assert_eq!((spawned, reaped_count), (2, 2));
}

fn a_switch_to_osc_with_no_render_silences_the_helper_at_once() {
    the_live_options_silence_the_helper_with_no_render(|live| {
        live.binaural.tracking.source = HeadTrackingSource::Osc;
    });
}

fn a_switch_to_another_helper_with_no_render_silences_the_old_one() {
    the_live_options_silence_the_helper_with_no_render(|live| {
        live.binaural.tracking.source = HeadTrackingSource::Nx;
    });
}

fn a_switch_to_speakers_with_no_render_silences_the_helper_at_once() {
    the_live_options_silence_the_helper_with_no_render(|live| {
        live.binaural.output_mode = OutputMode::SpeakerArray;
    });
}

/// A paused player: the live options move off the Sony helper and no frame
/// is rendered, so the engine's request — and the running helper — stay as
/// they were. Not one pose of the many the helper goes on printing may turn
/// the head or reach the clients, and its status goes `off` with a state
/// rebroadcast. The next rendered frame stops it.
fn the_live_options_silence_the_helper_with_no_render(
    change: impl FnOnce(&mut renderer::live_params::LiveParams),
) {
    let control = tracked_control(HeadTrackingSource::Sony, 4250);
    let supervisor: &'static Supervisor = Box::leak(Box::new(Supervisor::new(quick_config())));
    let published = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut link = EngineLink::new(supervisor, Arc::clone(&control));
    link.set_pose_publisher(Some({
        let published = Arc::clone(&published);
        Arc::new(move |_: &RendererControl| {
            published.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
    }));
    link.sync();
    assert!(wait_until(WAIT, || {
        state_of(&control) == HelperState::Receiving
            && published.load(std::sync::atomic::Ordering::SeqCst) > 0
    }));
    let pid = supervisor.helper_pid().expect("running");
    let generation = control.live_state_generation();

    // The option change, the head re-centred in the same write: whatever
    // turns it from here on came after the change.
    {
        let mut live = control.live.write();
        change(&mut live);
        live.binaural.head_pose = HeadPose::identity();
    }
    // Every pose counted after this one was read after the change. Once the
    // count passes it, the poses before it are done with (one reader thread,
    // in order), publisher included.
    let read_at_change = supervisor.helper_poses_read();
    assert!(wait_until(WAIT, || {
        supervisor.helper_poses_read() > read_at_change
    }));
    let published_at_change = published.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        wait_until(WAIT, || supervisor.helper_poses_read()
            >= read_at_change + 20),
        "the helper stopped printing"
    );
    assert_eq!(
        control.live.read().binaural.head_pose,
        HeadPose::identity(),
        "a pose read after the change turned the head"
    );
    assert_eq!(
        published.load(std::sync::atomic::Ordering::SeqCst),
        published_at_change,
        "a pose read after the change was published"
    );
    assert_eq!(state_of(&control), HelperState::Off);
    assert!(
        control.live_state_generation() > generation,
        "no state rebroadcast for a paused client"
    );
    assert_eq!(
        snapshot(&control)["binaural"]["tracking"]["helper"]["state"],
        "off"
    );
    assert_eq!(supervisor.helper_pid(), Some(pid), "no frame, no stop yet");

    // The next rendered frame stops it.
    link.sync();
    assert!(wait_until(WAIT, || supervisor.helper_pid() != Some(pid)));
    assert!(wait_until(WAIT, || reaped(pid)), "{pid} not reaped");
    drop(link);
    supervisor.shutdown();
    let (spawned, reaped_count) = supervisor.helper_counts();
    assert_eq!(spawned, reaped_count);
}
