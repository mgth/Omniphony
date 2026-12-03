//! The real helper against a simulated BlueZ (see `bluez_sim`): which tracker
//! and adapter it ends up streaming from, and which links it drops.
#![cfg(all(target_os = "linux", feature = "nx"))]

mod bluez_sim;

use std::io::{BufRead as _, BufReader};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bluez_sim::{ABORTED, AUTH_REJECTED, Device, Sim};

const BIN: &str = env!("CARGO_BIN_EXE_omniphony-tracker");
const SECOND: Duration = Duration::from_secs(1);

/// A running `run --source nx --output stdio`.
struct Helper {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Arc<Mutex<Vec<(Instant, String)>>>,
    started: Instant,
}

impl Helper {
    fn start(sim: &Sim, args: &[&str]) -> Self {
        let mut child = Command::new(BIN)
            .args(["run", "--source", "nx", "--output", "stdio"])
            .args(args)
            .env("DBUS_SYSTEM_BUS_ADDRESS", &sim.bus)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                sink.lock().unwrap().push((Instant::now(), line));
            }
        });
        Self {
            child,
            stdin,
            lines,
            started: Instant::now(),
        }
    }

    fn poses_since(&self, since: Instant) -> usize {
        let lines = self.lines.lock().unwrap();
        lines
            .iter()
            .filter(|(at, l)| *at >= since && l.starts_with("P "))
            .count()
    }

    /// Wait for the first pose; how long after the start it came.
    fn first_pose(&self, sim: &Sim, within: Duration) -> Duration {
        wait(within, || self.poses_since(self.started) > 0)
            .unwrap_or_else(|| panic!("no pose in {within:?}\n{}\n{}", sim.log(), self.statuses()));
        self.started.elapsed()
    }

    fn statuses(&self) -> String {
        let lines = self.lines.lock().unwrap();
        lines
            .iter()
            .filter(|(_, l)| l.starts_with("S "))
            .map(|(_, l)| format!("{l}\n"))
            .collect()
    }

    /// Poses keep coming, and none went missing, over `during`.
    fn assert_streams_for(&self, during: Duration) {
        let since = Instant::now();
        std::thread::sleep(during);
        let poses = self.poses_since(since);
        let expected = (during.as_millis() / 20) as usize;
        assert!(
            poses > expected / 2,
            "{poses} poses in {during:?}\n{}",
            self.statuses()
        );
        assert!(!self.statuses().contains("stale"), "{}", self.statuses());
    }

    /// Close its stdin, as the engine does, and wait for its exit.
    fn stop(mut self) {
        drop(self.stdin.take());
        wait(5 * SECOND, || self.child.try_wait().unwrap().is_some()).expect("helper exits");
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Poll until `done`; `None` after `within`.
fn wait(within: Duration, mut done: impl FnMut() -> bool) -> Option<()> {
    let deadline = Instant::now() + within;
    while !done() {
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Some(())
}

/// Run a diagnostic to its end: whether it succeeded, and what it printed.
fn diagnostic(sim: &Sim, args: &[&str]) -> (bool, String) {
    let out = Command::new(BIN)
        .args(args)
        .env("DBUS_SYSTEM_BUS_ADDRESS", &sim.bus)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = [out.stdout, out.stderr].concat();
    (
        out.status.success(),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

fn assert_ok(sim: &Sim, args: &[&str]) -> String {
    let (ok, text) = diagnostic(sim, args);
    assert!(ok, "{args:?}\n{text}\n{}", sim.log());
    text
}

// ── Finding the tracker ─────────────────────────────────────────────────────

#[test]
fn streams_and_drops_its_own_link_on_exit() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    helper.assert_streams_for(SECOND);
    helper.stop();
    assert!(!sim.connected("hci0", 1));
}

#[test]
fn a_renamed_tracker_is_found() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.alias = Some("Studio headphones".into()));
    Helper::start(&sim, &[]).first_pose(&sim, 5 * SECOND);
}

#[test]
fn a_tracker_on_the_second_adapter_is_found() {
    let sim = Sim::new(&["hci0", "hci1"]);
    sim.device("hci1", 1, |_| {});
    Helper::start(&sim, &["--scan-secs", "1"]).first_pose(&sim, 15 * SECOND);
    let text = assert_ok(&sim, &["scan", "--secs", "1"]);
    assert!(text.contains("AA:BB:CC:DD:EE:01"), "{text}");
}

#[test]
fn a_live_tracker_comes_before_a_cached_one() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.awake = false);
    sim.device("hci0", 2, |d| {
        d.found_after = Some(Duration::from_millis(150))
    });
    Helper::start(&sim, &[]).first_pose(&sim, 5 * SECOND);
    assert_eq!(sim.calls("Connect hci0/01"), 0, "{}", sim.log());
}

#[test]
fn a_sleeping_tracker_is_waited_for_and_wakes() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.awake = false);
    let helper = Helper::start(&sim, &[]);
    wait(10 * SECOND, || sim.connecting("hci0", 1)).expect("connection pending");
    sim.edit("hci0", 1, |d| d.awake = true);
    helper.first_pose(&sim, 15 * SECOND);
}

#[test]
fn another_tracker_on_the_same_adapter_takes_over() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.awake = false);
    let helper = Helper::start(&sim, &[]);
    wait(10 * SECOND, || sim.connecting("hci0", 1)).expect("connection pending");
    std::thread::sleep(2 * SECOND);
    sim.device("hci0", 2, |_| {});
    helper.first_pose(&sim, 35 * SECOND);
    assert!(!sim.connecting("hci0", 1), "{}", sim.log());
}

#[test]
fn an_adapter_plugged_in_while_waiting_is_tried() {
    let sim = Sim::new(&["hci0"]);
    let address = sim.device("hci0", 1, |d| d.awake = false);
    let helper = Helper::start(&sim, &["--address", &address]);
    wait(10 * SECOND, || sim.connecting("hci0", 1)).expect("connection pending");
    std::thread::sleep(2 * SECOND);
    sim.add_adapter("hci1");
    sim.device("hci1", 1, |_| {});
    helper.first_pose(&sim, 40 * SECOND);
}

#[test]
fn a_replaced_adapter_is_followed() {
    // By name and by address: a single adapter is there all along.
    let follow = |by_address: bool| {
        let sim = Sim::new(&["hci0"]);
        let address = sim.device("hci0", 1, |d| d.awake = false);
        let args: &[&str] = match by_address {
            true => &["--address", &address],
            false => &[],
        };
        let helper = Helper::start(&sim, args);
        wait(10 * SECOND, || sim.connecting("hci0", 1)).expect("connection pending");
        sim.remove_adapter("hci0");
        sim.add_adapter("hci1");
        sim.device("hci1", 1, |_| {});
        helper.first_pose(&sim, 15 * SECOND);
    };
    std::thread::scope(|s| {
        s.spawn(|| follow(false));
        s.spawn(|| follow(true));
    });
}

#[test]
fn a_refused_subscription_moves_to_the_next_adapter() {
    let sim = Sim::new(&["hci0", "hci1"]);
    sim.device("hci0", 1, |d| d.refuse_notify = u32::MAX);
    sim.device("hci1", 1, |_| {});
    Helper::start(&sim, &[]).first_pose(&sim, 15 * SECOND);
    assert!(!sim.connected("hci0", 1), "{}", sim.log());
}

#[test]
fn a_tracker_asked_for_by_address_is_retried_at_once() {
    let sim = Sim::new(&["hci0"]);
    let address = sim.device("hci0", 1, |d| d.refuse_notify = 1);
    Helper::start(&sim, &["--address", &address]).first_pose(&sim, 7 * SECOND);
}

#[test]
fn an_unrelated_device_that_vanishes_is_skipped() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 0, |d| d.ghost = true);
    sim.device("hci0", 1, |_| {});
    Helper::start(&sim, &[]).first_pose(&sim, 5 * SECOND);
    let text = assert_ok(&sim, &["scan", "--secs", "1"]);
    assert!(text.contains("AA:BB:CC:DD:EE:01"), "{text}");
}

// ── Whose link it is ────────────────────────────────────────────────────────

#[test]
fn a_second_helper_leaves_the_first_ones_link_up() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let first = Helper::start(&sim, &[]);
    first.first_pose(&sim, 5 * SECOND);
    let second = Helper::start(&sim, &[]);
    second.first_pose(&sim, 5 * SECOND);
    second.stop();
    assert_eq!(sim.calls("Disconnect hci0/01"), 0, "{}", sim.log());
    first.assert_streams_for(2 * SECOND);
}

#[test]
fn a_second_helper_does_not_own_a_connection_the_first_requested() {
    let sim = Sim::new(&["hci0"]);
    let address = sim.device("hci0", 1, |d| d.awake = false);
    let first = Helper::start(&sim, &["--address", &address]);
    wait(10 * SECOND, || sim.connecting("hci0", 1)).expect("connection pending");
    let second = Helper::start(&sim, &["--address", &address]);
    wait(10 * SECOND, || sim.calls("Connect hci0/01") == 2).expect("second request");
    // One that gives up while it is pending does not cancel it either.
    let third = Helper::start(&sim, &["--address", &address]);
    wait(10 * SECOND, || sim.calls("Connect hci0/01") == 3).expect("third request");
    std::thread::sleep(SECOND / 2);
    third.stop();
    assert!(sim.connecting("hci0", 1), "{}", sim.log());
    sim.edit("hci0", 1, |d| d.awake = true);
    first.first_pose(&sim, 10 * SECOND);
    second.first_pose(&sim, 10 * SECOND);
    second.stop();
    assert_eq!(sim.calls("Disconnect hci0/01"), 0, "{}", sim.log());
    first.assert_streams_for(2 * SECOND);
}

#[test]
fn a_pending_connection_is_cancelled_on_exit() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.awake = false);
    let helper = Helper::start(&sim, &[]);
    wait(10 * SECOND, || sim.connecting("hci0", 1)).expect("connection pending");
    helper.stop();
    assert!(!sim.connecting("hci0", 1), "{}", sim.log());
}

#[test]
fn diagnostics_leave_a_streaming_link_up() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    assert!(assert_ok(&sim, &["battery"]).contains("83%"));
    assert_ok(&sim, &["gatt"]);
    assert_eq!(sim.calls("Disconnect hci0/01"), 0, "{}", sim.log());
    helper.assert_streams_for(2 * SECOND);
}

/// The stop verdict is about the notifications after the stop took effect.
#[test]
fn a_stop_is_judged_on_what_follows_it() {
    const STOP: [&str; 4] = ["probe", "--stop", "--secs", "1"];
    let streaming = |d: &mut Device| {
        d.connected = true;
        d.streaming = true;
    };
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        streaming(d);
        d.ack_delay = Duration::from_millis(100);
        d.apply_delay = Duration::from_millis(100);
    });
    let text = assert_ok(&sim, &STOP);
    assert!(
        text.contains("0 in the 1s after — stream stopped"),
        "{text}"
    );
    // Nothing streams any more: no verdict on a second stop.
    let text = assert_ok(&sim, &STOP);
    assert!(text.contains("nothing was streaming"), "{text}");

    sim.edit("hci0", 1, |d| {
        streaming(d);
        d.ignore_stop = true;
    });
    let text = assert_ok(&sim, &STOP);
    assert!(text.contains("enable=0 not honoured"), "{text}");
}

/// A link found up while its services are still being resolved: the battery
/// is read once they are there, not reported absent.
#[test]
fn a_borrowed_link_is_read_once_its_services_are_resolved() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.connected = true;
        d.services_after = Some(Instant::now() + 2 * SECOND);
    });
    let args = ["battery", "--address", "AA:BB:CC:DD:EE:01"];
    assert!(assert_ok(&sim, &args).contains("83%"));
    assert_eq!(sim.calls("Disconnect hci0/01"), 0, "{}", sim.log());
}

/// Another client connected between the check and the request: its link.
#[test]
fn a_link_another_client_wins_the_race_for_is_left_up() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.raced = true);
    let args = ["battery", "--address", "AA:BB:CC:DD:EE:01"];
    assert!(assert_ok(&sim, &args).contains("83%"));
    assert_eq!(sim.calls("Disconnect hci0/01"), 0, "{}", sim.log());
    assert!(sim.connected("hci0", 1));

    sim.device("hci0", 2, |d| d.raced = true);
    let helper = Helper::start(&sim, &["--nx-address", "AA:BB:CC:DD:EE:02"]);
    helper.first_pose(&sim, 8 * SECOND);
    helper.stop();
    assert_eq!(sim.calls("Disconnect hci0/02"), 0, "{}", sim.log());
}

#[test]
fn diagnostics_drop_the_link_they_opened() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    for args in [
        &["battery"][..],
        &["gatt"],
        &["probe", "--rate", "50", "--secs", "1"],
        &["kick", "--no-rearm", "--secs", "1"],
    ] {
        assert_ok(&sim, args);
        assert!(!sim.connected("hci0", 1), "{args:?}\n{}", sim.log());
    }
}

#[test]
fn an_interrupted_diagnostic_drops_the_link_it_opened() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let mut probe = Command::new(BIN)
        .args(["probe", "--rate", "50", "--secs", "30"])
        .env("DBUS_SYSTEM_BUS_ADDRESS", &sim.bus)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait(10 * SECOND, || sim.calls("StartNotify hci0/01") > 0).expect("probe subscribes");
    // SAFETY: a signal to our own child.
    unsafe { libc::kill(probe.id() as i32, libc::SIGINT) };
    wait(5 * SECOND, || probe.try_wait().unwrap().is_some()).expect("probe exits");
    assert!(!sim.connected("hci0", 1), "{}", sim.log());
}

#[test]
fn a_diagnostic_does_not_cancel_a_helpers_pending_connection() {
    let sim = Sim::new(&["hci0"]);
    let address = sim.device("hci0", 1, |d| d.awake = false);
    let _helper = Helper::start(&sim, &["--address", &address]);
    wait(10 * SECOND, || sim.connecting("hci0", 1)).expect("connection pending");
    let (ok, _) = diagnostic(&sim, &["gatt", "--address", &address]);
    assert!(!ok);
    assert!(sim.connecting("hci0", 1), "{}", sim.log());
}

#[test]
fn an_exit_while_subscribing_drops_the_link_it_opened() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.notify_delay = 10 * SECOND);
    let helper = Helper::start(&sim, &[]);
    wait(10 * SECOND, || sim.calls("StartNotify hci0/01") > 0).expect("subscribes");
    helper.stop();
    assert!(!sim.connected("hci0", 1), "{}", sim.log());
}

#[test]
fn an_exit_while_the_start_is_unacknowledged_drops_the_link_it_opened() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.ack_delay = 10 * SECOND;
        d.battery_delay = 10 * SECOND;
    });
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    helper.stop();
    assert!(!sim.connected("hci0", 1), "{}", sim.log());
}

#[test]
fn a_diagnostic_whose_reader_left_drops_the_link_it_opened() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    for args in [
        &["battery"][..],
        &["gatt"],
        &["probe", "--rate", "50", "--secs", "1"],
        &["kick", "--no-rearm", "--secs", "1"],
    ] {
        let mut child = Command::new(BIN)
            .args(args)
            .env("DBUS_SYSTEM_BUS_ADDRESS", &sim.bus)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop((child.stdout.take(), child.stderr.take()));
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(1), "{args:?}");
        assert!(!sim.connected("hci0", 1), "{args:?}\n{}", sim.log());
    }
}

#[test]
fn a_helper_whose_readers_left_drops_the_link_it_opened() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let mut child = Command::new(BIN)
        .args(["run", "--source", "nx", "--output", "stdio"])
        .env("DBUS_SYSTEM_BUS_ADDRESS", &sim.bus)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines().map_while(Result::ok);
    assert!(lines.any(|l| l.starts_with("P ")));
    drop((lines, child.stderr.take()));
    wait(5 * SECOND, || child.try_wait().unwrap().is_some()).expect("helper exits");
    assert!(!sim.connected("hci0", 1), "{}", sim.log());
}

/// A pipe already full, whose reader reads nothing: its two ends.
fn full_pipe() -> (OwnedFd, OwnedFd) {
    let mut ends = [0; 2];
    // SAFETY: `ends` holds the two descriptors `pipe2` writes, owned here.
    let (read, write) = unsafe {
        assert_eq!(libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC), 0);
        (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1]))
    };
    let block = [b' '; 512];
    // SAFETY: plain calls on a descriptor owned here.
    unsafe {
        libc::fcntl(write.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK);
        for size in [block.len(), 1] {
            while libc::write(write.as_raw_fd(), block.as_ptr().cast(), size) > 0 {}
        }
        libc::fcntl(write.as_raw_fd(), libc::F_SETFL, 0);
    }
    (read, write)
}

#[test]
fn a_paused_reader_does_not_keep_the_link_up() {
    for stderr_too in [false, true] {
        let sim = Sim::new(&["hci0"]);
        sim.device("hci0", 1, |_| {});
        let (_out, stdout) = full_pipe();
        let (_err, stderr) = full_pipe();
        let mut child = Command::new(BIN)
            .args(["run", "--source", "nx", "--output", "stdio"])
            .env("DBUS_SYSTEM_BUS_ADDRESS", &sim.bus)
            .stdin(Stdio::piped())
            .stdout(stdout)
            .stderr(if stderr_too {
                stderr.into()
            } else {
                Stdio::null()
            })
            .spawn()
            .unwrap();
        wait(5 * SECOND, || sim.edit("hci0", 1, |d| d.streaming)).expect("streams");
        std::thread::sleep(SECOND);
        drop(child.stdin.take());
        wait(5 * SECOND, || child.try_wait().unwrap().is_some()).expect("helper exits");
        assert!(!sim.connected("hci0", 1), "{}", sim.log());
    }
}

#[test]
fn an_interrupted_diagnostic_whose_reader_paused_drops_the_link_it_opened() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let (_out, stdout) = full_pipe();
    let (_err, stderr) = full_pipe();
    let mut child = Command::new(BIN)
        .arg("gatt")
        .env("DBUS_SYSTEM_BUS_ADDRESS", &sim.bus)
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .unwrap();
    wait(5 * SECOND, || sim.connected("hci0", 1)).expect("connects");
    std::thread::sleep(SECOND);
    // SAFETY: a signal to our own child.
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    wait(5 * SECOND, || child.try_wait().unwrap().is_some()).expect("exits");
    assert!(!sim.connected("hci0", 1), "{}", sim.log());
}

#[test]
fn a_silent_kick_control_does_not_blame_the_tracker() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let text = assert_ok(&sim, &["kick", "--no-rearm", "--secs", "1"]);
    assert!(text.contains("neither requested"), "{text}");
    assert!(!text.contains("stall"), "{text}");
}

// ── Where diagnostics look ──────────────────────────────────────────────────

#[test]
fn diagnostics_try_every_adapter() {
    let sim = Sim::new(&["hci0", "hci1"]);
    let address = sim.device("hci1", 1, |_| {});
    let args = ["battery", "--address", &address, "--scan-secs", "1"];
    assert!(assert_ok(&sim, &args).contains("83%"));
    // Refused the subscription on the first.
    sim.device("hci0", 1, |d| d.refuse_notify = u32::MAX);
    for args in [
        &[
            "probe",
            "--rate",
            "50",
            "--secs",
            "1",
            "--address",
            &address,
        ][..],
        &["kick", "--no-rearm", "--secs", "1", "--address", &address],
    ] {
        assert_ok(&sim, args);
        assert!(!sim.connected("hci0", 1) && !sim.connected("hci1", 1));
    }
}

/// BlueZ gave the attempt up: the next one does not wait for a pending
/// connection there is none of.
#[test]
fn an_aborted_connection_is_retried_at_once() {
    for by_address in [false, true] {
        let sim = Sim::new(&["hci0"]);
        sim.device("hci0", 1, |d| d.refuse_connect = Some(ABORTED));
        let address = ["--nx-address", "AA:BB:CC:DD:EE:01"];
        let args: &[&str] = if by_address { &address } else { &[] };
        let helper = Helper::start(&sim, args);
        wait(10 * SECOND, || sim.calls("Connect hci0/01") > 0).expect("an attempt");
        sim.edit("hci0", 1, |d| d.refuse_connect = None);
        helper.first_pose(&sim, 8 * SECOND);
        helper.stop();
    }
}

/// A tracker BlueZ only remembers is not listed; a connected one is, heard
/// or not.
#[test]
fn a_scan_leaves_out_what_is_only_cached() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    sim.device("hci0", 2, |d| d.awake = false);
    sim.device("hci0", 3, |d| {
        d.awake = false;
        d.connected = true;
    });
    let text = assert_ok(&sim, &["scan", "--secs", "1"]);
    assert!(text.contains("AA:BB:CC:DD:EE:01"), "{text}");
    assert!(!text.contains("AA:BB:CC:DD:EE:02"), "{text}");
    assert!(text.contains("AA:BB:CC:DD:EE:03"), "{text}");
}

#[test]
fn a_scan_lists_what_only_its_discovery_saw() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    sim.device("hci0", 2, |d| d.found_after = Some(SECOND / 5));
    let text = assert_ok(&sim, &["scan", "--secs", "1"]);
    for n in 1..=2 {
        let line = format!("AA:BB:CC:DD:EE:0{n}");
        let line = text.lines().find(|l| l.starts_with(&line));
        assert!(line.is_some_and(|l| l.contains("-50")), "{text}");
    }
}

#[test]
fn diagnostics_try_every_matching_tracker_of_an_adapter() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.refuse_connect = Some(AUTH_REJECTED));
    sim.device("hci0", 2, |_| {});
    assert_ok(&sim, &["gatt", "--scan-secs", "2"]);
}

// ── Streaming ───────────────────────────────────────────────────────────────

#[test]
fn a_slow_acknowledgement_or_battery_does_not_delay_poses() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.ack_delay = 3 * SECOND;
        d.battery_delay = 3 * SECOND;
    });
    let helper = Helper::start(&sim, &[]);
    wait(5 * SECOND, || sim.edit("hci0", 1, |d| d.streaming)).expect("started");
    wait(SECOND, || helper.poses_since(helper.started) > 0).expect("a pose at once");
}

#[test]
fn a_low_battery_is_reported() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.battery = 9);
    let helper = Helper::start(&sim, &[]);
    wait(10 * SECOND, || helper.statuses().contains("battery low"))
        .unwrap_or_else(|| panic!("{}", helper.statuses()));
}

#[test]
fn a_lost_link_comes_back() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    sim.edit("hci0", 1, |d| d.lose_link = true);
    wait(5 * SECOND, || !sim.connected("hci0", 1)).expect("link lost");
    let lost = Instant::now();
    wait(20 * SECOND, || helper.poses_since(lost + SECOND / 2) > 0)
        .unwrap_or_else(|| panic!("{}\n{}", sim.log(), helper.statuses()));
}

#[test]
fn a_dozing_tracker_keeps_its_link_and_resumes() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    sim.edit("hci0", 1, |d| d.streaming = false);
    wait(5 * SECOND, || helper.statuses().contains("stale")).expect("stale");
    std::thread::sleep(5 * SECOND);
    assert!(sim.connected("hci0", 1), "{}", sim.log());
    sim.edit("hci0", 1, |d| d.streaming = true);
    let awake = Instant::now();
    wait(SECOND, || helper.poses_since(awake) > 0).expect("poses resume");
    assert_eq!(sim.calls("Connect hci0/01"), 1, "{}", sim.log());
}
