//! The head-tracker helper supervisor against a fake `omniphony-tracker`.
//!
//! This test binary is its own fake helper: started as `<self> run --source
//! … --output stdio [--sony-port N]` it plays one, otherwise it runs the
//! tests (hence `harness = false`). No real hardware, no real helper, no
//! script interpreter. The engine finds it as a developer would point it at
//! a helper: `main` links this binary under the helper's name and sets
//! `$ORENDER_TRACKER_HELPER` to that link, once, before any thread starts.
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
//! - `--source sony --sony-port 4`: a pose from a device not named, then
//!   every half second `receiving` from a device `A`, from one not named
//!   and from a device `B`, with no pose, then silence.
//! - `--source sony --sony-port 3`: exits at once, saying nothing.
//!
//! A few tests run a whole `Engine` (the reference bridge on the demo
//! stream, as in `common`) with its OSC server, on the process-wide
//! supervisor: what a host does around the helper — the standby of the CLI
//! renderer, a player's last engine handing the port back — is checked
//! against the real order of events.
//!
//! The binary also counts the heap allocations of chosen calls on the
//! calling thread (a counting global allocator), to show the render
//! thread's `EngineLink::sync` makes none.

mod common;

use orender_engine::head_tracker::resolve::HELPER_ENV;
use orender_engine::head_tracker::{EngineLink, HelperSpec, Supervisor, SupervisorConfig};
use renderer::binaural::{
    HeadPose, HeadTrackerStatus, HeadTrackingFormat, HeadTrackingSource, HelperState,
};
use renderer::live_params::{OutputMode, RendererControl};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

// ── Allocation counting ─────────────────────────────────────────────────────

struct CountingAlloc;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static COUNTED: Cell<u64> = const { Cell::new(0) };
}

fn note_heap_call() {
    let _ = COUNTING.try_with(|on| {
        if on.get() {
            let _ = COUNTED.try_with(|n| n.set(n.get() + 1));
        }
    });
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note_heap_call();
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note_heap_call();
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note_heap_call();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        note_heap_call();
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

/// Allocations, reallocations and frees `f` makes on this thread.
fn heap_calls(f: impl FnOnce()) -> u64 {
    COUNTED.with(|n| n.set(0));
    COUNTING.with(|on| on.set(true));
    f();
    COUNTING.with(|on| on.set(false));
    COUNTED.with(|n| n.get())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("run") {
        fake_helper(&args[2..]);
        return;
    }
    install_fake_helper();
    // SAFETY: the first thing the test process does, before any thread
    // (no supervisor, engine or test has started yet); nothing reads the
    // environment concurrently.
    unsafe { std::env::set_var(HELPER_ENV, fake_helper_file()) };
    run_tests(&args[1..]);
}

/// Where the engine finds this binary as its helper (`$ORENDER_TRACKER_HELPER`).
fn fake_helper_file() -> std::path::PathBuf {
    std::env::current_exe()
        .expect("test binary path")
        .with_file_name("head-tracker-fake-helper")
        .join(orender_engine::head_tracker::resolve::helper_file_name())
}

/// Put this binary at [`fake_helper_file`] (a hard link, or a copy where
/// links are not possible).
fn install_fake_helper() {
    let path = fake_helper_file();
    std::fs::create_dir_all(path.parent().unwrap()).expect("fake helper dir");
    let _ = std::fs::remove_file(&path);
    let exe = std::env::current_exe().expect("test binary path");
    if std::fs::hard_link(&exe, &path).is_err() {
        std::fs::copy(&exe, &path).expect("fake helper copy");
    }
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
        ("sony", 3) => std::process::exit(4),
        ("sony", 2) => {
            say(r#"S {"state":"waiting","message":"deaf to EOF"}"#);
            loop {
                std::thread::sleep(Duration::from_secs(60));
            }
        }
        _ => {}
    }
    let two_devices = (source.as_str(), port) == ("sony", 4);
    // Exit when the engine closes our stdin.
    std::thread::spawn(|| {
        let mut sink = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut sink);
        std::process::exit(0);
    });
    if two_devices {
        let pose = "P 0 0 0.70710677 0.70710677";
        for (device, pose) in [("null", pose), (r#""A""#, ""), ("null", ""), (r#""B""#, "")] {
            say(&format!(
                r#"S {{"state":"receiving","device":{device},"battery":null,"message":null}}"#
            ));
            say(pose);
            std::thread::sleep(Duration::from_millis(500));
        }
        std::thread::sleep(Duration::from_secs(60));
    }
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
            "a_capture_never_uses_a_sample_of_an_ended_session",
            a_capture_never_uses_a_sample_of_an_ended_session,
        ),
        (
            "a_silent_exit_reports_the_exit_status",
            a_silent_exit_reports_the_exit_status,
        ),
        (
            "sync_neither_allocates_nor_blocks",
            sync_neither_allocates_nor_blocks,
        ),
        (
            "standby_releases_the_tracker_at_once_and_resume_takes_it_back",
            standby_releases_the_tracker_at_once_and_resume_takes_it_back,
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
        (
            "an_edit_during_a_helper_stop_is_never_hidden",
            an_edit_during_a_helper_stop_is_never_hidden,
        ),
        (
            "resume_follows_the_options_edited_during_standby",
            resume_follows_the_options_edited_during_standby,
        ),
        (
            "a_status_is_shown_only_under_its_own_helper_options",
            a_status_is_shown_only_under_its_own_helper_options,
        ),
        (
            "engine_standby_reaps_the_helper_before_releasing_the_osc_port",
            engine_standby_reaps_the_helper_before_releasing_the_osc_port,
        ),
        (
            "a_hand_back_to_an_external_standby_reaps_the_helper_first",
            a_hand_back_to_an_external_standby_reaps_the_helper_first,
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
        control.head_tracker_status().status,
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

/// `$ORENDER_TRACKER_HELPER` names a file that is not there: the status
/// says so, naming the path and the variable; once the file is there, the
/// next retry runs it, with no option touched.
fn a_missing_helper_is_a_status_not_a_crash() {
    let control = tracked_control(HeadTrackingSource::Nx, 4243);
    let missing = fake_helper_file();
    std::fs::remove_file(&missing).expect("fake helper removed");
    let supervisor = Supervisor::new(quick_config());
    let _id = supervisor.attach(Arc::clone(&control), None, spec_of(&control));
    assert!(wait_until(WAIT, || state_of(&control) == HelperState::Missing));
    let status = control.head_tracker_status();
    assert!(
        status.message.as_deref().is_some_and(|m| {
            m.contains(missing.to_string_lossy().as_ref()) && m.contains(HELPER_ENV)
        }),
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

    // Installed while the engine runs: found at the next retry.
    install_fake_helper();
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
    // The helper's own diagnosis survives its exit, with the retry delay.
    assert!(
        wait_until(WAIT, || {
            state_of(&control) == HelperState::Error
                && control
                    .head_tracker_status()
                    .message
                    .as_deref()
                    .is_some_and(|m| m.starts_with("crash; restarting in "))
        }),
        "{:?}",
        control.head_tracker_status()
    );
    supervisor.shutdown();
    let (spawned, reaped_count) = supervisor.helper_counts();
    assert_eq!(spawned, reaped_count, "every restarted helper is reaped");
}

/// Under unchanged options, a helper that stopped or a device that gave way
/// to another leaves no sample to recenter on and no calibration under way.
fn a_capture_never_uses_a_sample_of_an_ended_session() {
    let sampled = |control: &RendererControl| {
        let live = control.live.read();
        live.binaural.tracking.last_raw.is_some()
    };
    let front = |control: &RendererControl| {
        let mut live = control.live.write();
        let step = renderer::binaural::CalibrationStep::Front;
        live.binaural.tracking.calibrate(step)
    };
    let forgotten = |control: &RendererControl| {
        let mut live = control.live.write();
        let tracking = &mut live.binaural.tracking;
        tracking.calibration.step() == 0 && tracking.recenter().is_err()
    };

    // Another device on the same port.
    let control = tracked_control(HeadTrackingSource::Sony, 4);
    let supervisor: &'static Supervisor = Box::leak(Box::new(Supervisor::new(quick_config())));
    let link = EngineLink::new(supervisor, Arc::clone(&control));
    assert!(wait_until(WAIT, || sampled(&control)));
    assert_eq!(front(&control), Ok(false));
    let step = || control.live.read().binaural.tracking.calibration.step();
    let device = || control.head_tracker_status().device.clone();
    assert!(wait_until(WAIT, || device().as_deref() == Some("A")));
    assert_eq!(step(), 1, "the first name learnt is the same device's");
    assert!(wait_until(WAIT, || device().is_none()));
    assert_eq!(step(), 1, "a status naming no device is about the same one");
    assert!(wait_until(WAIT, || {
        control.head_tracker_status().device.as_deref() == Some("B")
    }));
    assert!(forgotten(&control));
    drop(link);

    // The speakers and back: the helper is another process.
    let control = tracked_control(HeadTrackingSource::Sony, 4250);
    let mut link = EngineLink::new(supervisor, Arc::clone(&control));
    assert!(wait_until(WAIT, || sampled(&control)));
    assert_eq!(front(&control), Ok(false));
    control.live.write().binaural.output_mode = OutputMode::SpeakerArray;
    link.sync();
    assert!(wait_until(WAIT, || supervisor.helper_pid().is_none()));
    assert!(forgotten(&control));
    control.live.write().binaural.output_mode = OutputMode::Binaural;
    link.sync();
    assert!(wait_until(WAIT, || sampled(&control)));
    assert_eq!(front(&control), Ok(false));
    drop(link);
    supervisor.shutdown();
}

/// A helper that exits with no explanation: the exit status is reported.
fn a_silent_exit_reports_the_exit_status() {
    let control = tracked_control(HeadTrackingSource::Sony, 3);
    let supervisor = Supervisor::new(quick_config());
    let _id = supervisor.attach(Arc::clone(&control), None, spec_of(&control));
    assert!(
        wait_until(WAIT, || {
            control
                .head_tracker_status()
                .message
                .as_deref()
                .is_some_and(|m| {
                    m.starts_with("the tracker helper exited (") && m.contains("restarting in ")
                })
        }),
        "{:?}",
        control.head_tracker_status()
    );
    supervisor.shutdown();
}

/// The render thread's per-frame `sync` makes no heap call — steady, or on
/// the frame a helper is turned on, re-ported, switched or turned off —
/// and so neither starts a thread nor builds a request; the supervisor
/// thread follows all the same. (That it takes no lock is shown by the
/// engine's unit test `sync_takes_no_supervisor_lock`.)
fn sync_neither_allocates_nor_blocks() {
    let control = tracked_control(HeadTrackingSource::Osc, 4250);
    let supervisor: &'static Supervisor = Box::leak(Box::new(Supervisor::new(quick_config())));
    let mut link = EngineLink::new(supervisor, Arc::clone(&control));
    // First use of the live params on this thread (its lock-free read
    // registers the thread once).
    link.sync();
    assert!(
        heap_calls(|| drop(std::hint::black_box(vec![0u8; 16]))) >= 2,
        "the counting allocator counts"
    );
    let mut frame = |what: &str, change: &dyn Fn(&mut renderer::live_params::LiveParams)| {
        change(&mut control.live.write());
        let calls = heap_calls(|| {
            link.sync();
            link.sync();
        });
        assert_eq!(calls, 0, "{what}: sync made {calls} heap call(s)");
    };
    frame("steady, OSC", &|_| {});
    frame("Sony on", &|live| {
        live.binaural.tracking.source = HeadTrackingSource::Sony
    });
    assert!(wait_until(WAIT, || {
        control.head_tracker_status().device.as_deref() == Some("Fake Sony")
    }));
    let sony = supervisor.helper_pid().expect("running");
    frame("steady, Sony", &|_| {});
    frame("another port", &|live| {
        live.binaural.tracking.sony_port = 4251
    });
    assert!(wait_until(WAIT, || {
        supervisor.helper_pid().is_some_and(|pid| pid != sony)
    }));
    frame("Nx", &|live| {
        live.binaural.tracking.source = HeadTrackingSource::Nx
    });
    assert!(wait_until(WAIT, || {
        control.head_tracker_status().device.as_deref() == Some("Fake NX")
    }));
    frame("speakers", &|live| {
        live.binaural.output_mode = OutputMode::SpeakerArray
    });
    assert!(wait_until(WAIT, || state_of(&control) == HelperState::Off));
    drop(link);
    supervisor.shutdown();
    let (spawned, reaped_count) = supervisor.helper_counts();
    assert_eq!(spawned, reaped_count);
}

/// A renderer standing by for a player yields the tracker: the helper is
/// stopped and reaped before `standby` returns, despite a long handoff
/// linger, and is not restarted while standing by. `resume` takes it back.
fn standby_releases_the_tracker_at_once_and_resume_takes_it_back() {
    let supervisor: &'static Supervisor = Box::leak(Box::new(Supervisor::new(SupervisorConfig {
        linger: Duration::from_secs(30),
        ..quick_config()
    })));
    let control = tracked_control(HeadTrackingSource::Sony, 4250);
    let mut link = EngineLink::new(supervisor, Arc::clone(&control));
    assert!(wait_until(WAIT, || state_of(&control) == HelperState::Receiving));
    let pid = supervisor.helper_pid().expect("running");

    link.standby();
    assert_eq!(supervisor.helper_pid(), None, "still running after standby");
    assert!(wait_until(WAIT, || reaped(pid)), "{pid} not reaped");
    assert_eq!(supervisor.helper_counts(), (1, 1));
    assert!(wait_until(WAIT, || state_of(&control) == HelperState::Off));

    // An option change noticed while standing by does not bring it back.
    control.live.write().binaural.tracking.sony_port = 4251;
    link.sync();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(supervisor.helper_pid(), None, "restarted during standby");

    link.resume();
    assert!(wait_until(WAIT, || {
        state_of(&control) == HelperState::Receiving && supervisor.helper_pid().is_some()
    }));
    drop(link);
    supervisor.shutdown();
    let (spawned, reaped_count) = supervisor.helper_counts();
    assert_eq!((spawned, reaped_count), (2, 2));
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
    // The engine keeps the helper's report, which names that helper; the
    // snapshot hides it while the options select another (the option write
    // itself rebroadcasts the state).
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

/// The port of the running helper (`None`: none runs).
fn running_port(supervisor: &Supervisor) -> Option<u16> {
    supervisor.helper_spec().map(|spec| spec.sony_port)
}

/// The render thread notices a port, the supervisor reads a later one while
/// it stops the previous helper, and the port returns to what the render
/// thread noticed before its next frame: the helper still ends up on the
/// port selected last. A deaf-to-EOF helper holds the supervisor in its
/// stop for the grace period, the window the edits land in.
fn an_edit_during_a_helper_stop_is_never_hidden() {
    let control = tracked_control(HeadTrackingSource::Sony, 2);
    let supervisor: &'static Supervisor = Box::leak(Box::new(Supervisor::new(quick_config())));
    let mut link = EngineLink::new(supervisor, Arc::clone(&control));
    assert!(wait_until(WAIT, || state_of(&control) == HelperState::Waiting));
    let deaf = supervisor.helper_pid().expect("running");

    let set_port = |port: u16| control.live.write().binaural.tracking.sony_port = port;
    // A frame notices 4250: the supervisor starts stopping the deaf helper.
    set_port(4250);
    link.sync();
    std::thread::sleep(Duration::from_millis(50));
    // While it stops: a frame notices 4251, then 4252 is selected and the
    // port goes back to 4251 before any frame.
    set_port(4251);
    link.sync();
    set_port(4252);
    std::thread::sleep(Duration::from_millis(400));
    set_port(4251);
    for _ in 0..10 {
        link.sync();
    }
    assert!(
        wait_until(WAIT, || running_port(supervisor) == Some(4251)
            && state_of(&control) == HelperState::Receiving),
        "running {:?} with 4251 selected",
        running_port(supervisor)
    );
    let pid = supervisor.helper_pid().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(running_port(supervisor), Some(4251), "settled elsewhere");
    assert_eq!(supervisor.helper_pid(), Some(pid), "restarted again");
    assert!(reaped(deaf), "{deaf} not reaped");
    drop(link);
    supervisor.shutdown();
    let (spawned, reaped_count) = supervisor.helper_counts();
    assert_eq!(spawned, reaped_count);
}

/// Options edited during a standby — noticed by frames or not, back to the
/// value the helper ran with or not — are what `resume` starts: it reads
/// them afresh.
fn resume_follows_the_options_edited_during_standby() {
    let supervisor: &'static Supervisor = Box::leak(Box::new(Supervisor::new(SupervisorConfig {
        linger: Duration::from_secs(30),
        ..quick_config()
    })));
    let control = tracked_control(HeadTrackingSource::Sony, 4250);
    let mut link = EngineLink::new(supervisor, Arc::clone(&control));
    assert!(wait_until(WAIT, || running_port(supervisor) == Some(4250)));
    let before = supervisor.helper_pid().unwrap();
    let set_port = |port: u16| control.live.write().binaural.tracking.sony_port = port;

    // Standby; a frame notices 4251, then 4250 again with no frame.
    link.standby();
    set_port(4251);
    link.sync();
    set_port(4250);
    link.resume();
    assert!(wait_until(WAIT, || running_port(supervisor) == Some(4250)));
    assert_ne!(supervisor.helper_pid(), Some(before), "a new helper");

    // Standby; 4252 with no frame at all.
    link.standby();
    set_port(4252);
    link.resume();
    assert!(wait_until(WAIT, || running_port(supervisor) == Some(4252)));

    // And frames go on following edits after the resume.
    set_port(4250);
    link.sync();
    assert!(wait_until(WAIT, || running_port(supervisor) == Some(4250)));
    drop(link);
    supervisor.shutdown();
    let (spawned, reaped_count) = supervisor.helper_counts();
    assert_eq!(spawned, reaped_count);
}

/// A paused player whose Sony helper waits for its first packet is switched
/// to the Nx (or to another port): with no frame, the Sony helper
/// still runs and its status is still the last one published, yet the
/// snapshot shows `off`: the status is about another helper. When the
/// options come back to it, what was recorded before is not shown again as
/// it stood (it was recorded under another selection); the next frame has
/// the supervisor record the running helper's status under the new one.
fn a_status_is_shown_only_under_its_own_helper_options() {
    let control = tracked_control(HeadTrackingSource::Sony, 2);
    let supervisor: &'static Supervisor = Box::leak(Box::new(Supervisor::new(quick_config())));
    let mut link = EngineLink::new(supervisor, Arc::clone(&control));
    assert!(wait_until(WAIT, || state_of(&control) == HelperState::Waiting));
    let helper = |json: &serde_json::Value| json["binaural"]["tracking"]["helper"].clone();
    assert_eq!(helper(&snapshot(&control))["state"], "waiting");
    let before = supervisor.helper_pid();

    type Change<'a> = (&'a str, &'a dyn Fn(&mut renderer::live_params::LiveParams));
    let changes: [Change; 2] = [
        ("the Nx source", &|live| {
            live.binaural.tracking.source = HeadTrackingSource::Nx
        }),
        ("another Sony port", &|live| {
            live.binaural.tracking.sony_port = 4251
        }),
    ];
    for (what, change) in changes {
        change(&mut control.live.write());
        // No frame: the request, the helper and its stored status stay.
        assert_eq!(state_of(&control), HelperState::Waiting, "{what}");
        let shown = helper(&snapshot(&control));
        assert_eq!(shown["state"], "off", "{what}: {shown}");
        assert_eq!(shown["message"], serde_json::Value::Null, "{what}: {shown}");
        // Back to the helper's options: the report of before the change
        // is not revived…
        {
            let mut live = control.live.write();
            live.binaural.tracking.source = HeadTrackingSource::Sony;
            live.binaural.tracking.sony_port = 2;
        }
        // …(`a_helper_chosen_again_is_another_selection` in the renderer),
        // and the next frame shows what the helper, still the same one,
        // last said.
        link.sync();
        assert!(
            wait_until(WAIT, || helper(&snapshot(&control))["state"] == "waiting"),
            "{what}"
        );
        assert_eq!(supervisor.helper_pid(), before, "{what}: the same helper");
    }
    drop(link);
    supervisor.shutdown();
}

/// A free UDP port on every interface (the OSC listener's bind).
fn free_udp_port() -> u16 {
    std::net::UdpSocket::bind(("0.0.0.0", 0))
        .and_then(|s| s.local_addr())
        .expect("a free port")
        .port()
}

/// A whole engine (reference bridge, demo stream) whose live options call
/// for the fake Sony helper on `sony_port`, with its OSC server on
/// `osc_port`, rendering until the process-wide supervisor runs that
/// helper. Returns the engine, its control and the helper's pid.
fn tracking_engine(
    sony_port: u16,
    osc_port: u16,
) -> (orender_engine::Engine, Arc<RendererControl>, u32) {
    let (mut engine, data) = common::real_engine();
    engine
        .enable_osc(orender_engine::OscOptions {
            host: "127.0.0.1".into(),
            port_out: free_udp_port(),
            port_in: osc_port,
            metering: false,
        })
        .expect("OSC server");
    let control = engine.renderer_control();
    {
        let mut live = control.live.write();
        live.binaural.output_mode = OutputMode::Binaural;
        let tracking = &mut live.binaural.tracking;
        tracking.source = HeadTrackingSource::Sony;
        tracking.sony_port = sony_port;
    }
    let supervisor = orender_engine::head_tracker::global();
    let mut offset = 0;
    let deadline = Instant::now() + WAIT;
    while running_port(supervisor) != Some(sony_port)
        || state_of(&control) != HelperState::Receiving
    {
        assert!(Instant::now() < deadline, "the engine's helper never ran");
        let end = (offset + common::PACKET).min(data.len());
        let chunks = engine.process_raw(&data[offset..end]).expect("render");
        engine.recycle(chunks);
        offset = if end == data.len() { 0 } else { end };
        std::thread::sleep(Duration::from_millis(5));
    }
    let pid = supervisor.helper_pid().expect("running");
    (engine, control, pid)
}

/// The CLI renderer stands by for a player, which polls for the OSC port
/// and then starts its own helper: by the time the port can be bound, the
/// renderer's helper is gone and reaped, so the player's finds the Sony
/// port free.
fn engine_standby_reaps_the_helper_before_releasing_the_osc_port() {
    let osc_port = free_udp_port();
    let (mut engine, _control, pid) = tracking_engine(4250, osc_port);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let player = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                if std::net::UdpSocket::bind(("0.0.0.0", osc_port)).is_ok() {
                    // The first moment the port is free.
                    return Some(
                        reaped(pid)
                            && orender_engine::head_tracker::global()
                                .helper_pid()
                                .is_none(),
                    );
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            None
        })
    };
    engine.osc_enter_standby();
    std::thread::sleep(Duration::from_millis(200));
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let first_bind = player.join().unwrap();
    assert_eq!(
        first_bind,
        Some(true),
        "the OSC port was free while the helper still ran (or never freed)"
    );
    drop(engine);
}

/// A player's last engine goes while a standby renderer of another process
/// waits for its port back: the resume it is sent arrives once the helper
/// is gone and reaped, not a handoff linger later. The standby renderer is
/// played here by a socket answering the yield request.
fn a_hand_back_to_an_external_standby_reaps_the_helper_first() {
    use rosc::{OscMessage, OscPacket, OscType};
    let osc_port = free_udp_port();
    let holder = std::net::UdpSocket::bind(("0.0.0.0", osc_port)).expect("hold the OSC port");
    let resume = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    resume
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let resume_port = resume.local_addr().unwrap().port();
    // The standby side: answer the yield with the resume port, then let go.
    let standby = std::thread::spawn(move || {
        holder
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let mut buf = [0u8; 1024];
        loop {
            let (len, from) = holder.recv_from(&mut buf).expect("a yield request");
            let Ok((_, OscPacket::Message(msg))) = rosc::decoder::decode_udp(&buf[..len]) else {
                continue;
            };
            if msg.addr == omniphony_osc_contract::CONTROL_YIELD_PORT {
                let reply = OscPacket::Message(OscMessage {
                    addr: omniphony_osc_contract::YIELD_RESUME_PORT.to_string(),
                    args: vec![OscType::Int(i32::from(resume_port))],
                });
                holder
                    .send_to(&rosc::encoder::encode(&reply).unwrap(), from)
                    .unwrap();
                return;
            }
        }
    });
    let (engine, _control, pid) = tracking_engine(4250, osc_port);
    standby.join().unwrap();

    let started = Instant::now();
    let waiter = std::thread::spawn(move || {
        let mut buf = [0u8; 1024];
        loop {
            let (len, _) = resume.recv_from(&mut buf).expect("a resume");
            if let Ok((_, OscPacket::Message(msg))) = rosc::decoder::decode_udp(&buf[..len])
                && msg.addr == omniphony_osc_contract::CONTROL_RESUME
            {
                return reaped(pid)
                    && orender_engine::head_tracker::global()
                        .helper_pid()
                        .is_none();
            }
        }
    });
    drop(engine);
    assert!(
        waiter.join().unwrap(),
        "the resume went out while the helper still ran"
    );
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "the drop waited out the linger: {:?}",
        started.elapsed()
    );
}
