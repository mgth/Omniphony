//! The real helper against a simulated BlueZ (see `bluez_sim`): which tracker
//! and adapter it ends up streaming from, and which links it drops.
#![cfg(all(target_os = "linux", feature = "nx"))]

mod bluez_sim;

use std::io::{BufRead as _, BufReader};
use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bluez_sim::{ABORTED, Sim};

const BIN: &str = env!("CARGO_BIN_EXE_omniphony-tracker");
const SECOND: Duration = Duration::from_secs(1);

/// How long the engine's supervisor lets a helper whose stdin it closed run
/// before killing it (`STOP_GRACE` in its `head_tracker/supervisor.rs`).
fn engine_stop_grace() -> Duration {
    const SOURCE: &str =
        include_str!("../../omniphony-renderer/orender_engine/src/head_tracker/supervisor.rs");
    const DECLARATION: &str = "const STOP_GRACE: Duration = Duration::from_millis(";
    let at = SOURCE
        .find(DECLARATION)
        .expect("the engine declares STOP_GRACE")
        + DECLARATION.len();
    let millis = SOURCE[at..]
        .split(')')
        .next()
        .and_then(|n| n.trim().parse().ok())
        .expect("STOP_GRACE in milliseconds");
    Duration::from_millis(millis)
}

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

    /// The lines written since `since`, in order.
    fn lines_since(&self, since: Instant) -> Vec<String> {
        let lines = self.lines.lock().unwrap();
        lines
            .iter()
            .filter(|(at, _)| *at >= since)
            .map(|(_, l)| l.clone())
            .collect()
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

    /// Stop it as the engine's supervisor does: close its stdin, and kill it
    /// if it is still running [`engine_stop_grace`] later.
    fn stop_as_the_engine(mut self) {
        drop(self.stdin.take());
        if wait(engine_stop_grace(), || {
            self.child.try_wait().unwrap().is_some()
        })
        .is_none()
        {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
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
fn a_live_tracker_comes_before_a_cached_one() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.awake = false);
    sim.device("hci0", 2, |d| {
        d.found_after = Some(Duration::from_millis(150))
    });
    Helper::start(&sim, &[]).first_pose(&sim, 5 * SECOND);
    assert_eq!(sim.calls("Connect hci0/01"), 0, "{}", sim.log());
}

/// BlueZ keeps a sleeping tracker's signal strength from an earlier
/// advertisement while another client's discovery runs: it is still not
/// heard, and one that advertises soon after the window opens comes first.
#[test]
fn a_tracker_with_a_signal_strength_kept_from_before_is_not_live() {
    let sim = Sim::new(&["hci0"]);
    sim.discover_for_another("hci0");
    sim.device("hci0", 1, |d| {
        d.awake = false;
        d.rssi_retained = true;
    });
    sim.device("hci0", 2, |d| d.found_after = Some(SECOND / 5));
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    assert_eq!(sim.calls("Connect hci0/01"), 0, "{}", sim.log());
}

/// BlueZ refused to stop a discovery, which goes on for this client: the
/// next window does not stay stuck on "busy", and finds the tracker.
#[test]
fn a_refused_discovery_stop_does_not_stop_the_search() {
    let sim = Sim::new(&["hci0"]);
    sim.trouble_discovery("hci0", 1, 0);
    sim.device("hci0", 1, |d| d.awake = false);
    let helper = Helper::start(&sim, &["--nx-scan-secs", "1", "--nx-name", "tracker 2"]);
    wait(5 * SECOND, || {
        sim.log().contains("StopDiscovery hci0 refused")
    })
    .unwrap_or_else(|| panic!("{}", sim.log()));
    sim.device("hci0", 2, |d| d.name = "Nx Tracker 2".into());
    helper.first_pose(&sim, 10 * SECOND);
}

/// A discovery start whose answer timed out may have started it all the
/// same: the next window starts clean, and finds the tracker.
#[test]
fn a_discovery_start_that_timed_out_does_not_stop_the_search() {
    let sim = Sim::new(&["hci0"]);
    sim.trouble_discovery("hci0", 0, 1);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &["--nx-scan-secs", "1"]);
    helper.first_pose(&sim, 10 * SECOND);
    assert!(sim.calls("StartDiscovery hci0") >= 2, "{}", sim.log());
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

/// However the address is written, it names the tracker; one that names no
/// device is refused at once rather than searched for forever.
#[test]
fn a_tracker_asked_for_by_address_is_found_however_it_is_written() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    for written in ["aabbccddee01", "aa:bb:cc:dd:ee:01"] {
        let helper = Helper::start(&sim, &["--nx-address", written]);
        helper.first_pose(&sim, 5 * SECOND);
        helper.stop();
    }
    let mut helper = Helper::start(&sim, &["--nx-address", "AA:BB:CC:DD:EE"]);
    let exited = wait(5 * SECOND, || helper.child.try_wait().unwrap().is_some());
    let statuses = helper.statuses();
    exited.unwrap_or_else(|| panic!("still running\n{statuses}"));
    assert!(!helper.child.wait().unwrap().success());
    assert!(
        statuses.contains("\"error\"") && statuses.contains("not a tracker address"),
        "{statuses}"
    );
    assert_eq!(sim.calls("Connect hci0/01"), 2, "{}", sim.log());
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

/// Another client brought the link up between the helper's look at it and
/// its request, which BlueZ answers with a success: still not the helper's.
#[test]
fn a_link_another_client_brought_up_just_before_the_request_is_left_up() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.raced_up = true);
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    helper.stop();
    assert!(sim.connected("hci0", 1), "{}", sim.log());
    assert_eq!(sim.calls("Disconnect hci0/01"), 0, "{}", sim.log());
}

/// An exit while BlueZ has not answered the request yet (it answers another
/// client's connection in progress): that connection is not cancelled.
#[test]
fn an_exit_before_the_request_is_answered_leaves_another_clients_connection() {
    let sim = Sim::new(&["hci0"]);
    let address = sim.device("hci0", 1, |d| {
        d.awake = false;
        d.slow_replies = SECOND / 2;
    });
    sim.connect_for_another("hci0", 1);
    let helper = Helper::start(&sim, &["--address", &address]);
    wait(10 * SECOND, || sim.calls("Connect hci0/01") == 1).expect("a request");
    helper.stop();
    assert!(sim.connecting("hci0", 1), "{}", sim.log());
    assert_eq!(sim.calls("Disconnect hci0/01"), 0, "{}", sim.log());
}

/// The link the helper made fell and another client brought it up again
/// while its services were being resolved: that link is not the helper's.
#[test]
fn a_link_lost_and_retaken_before_it_was_seen_up_is_not_the_helpers() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.services_after = Some(Instant::now() + 2 * SECOND)
    });
    let helper = Helper::start(&sim, &[]);
    wait(5 * SECOND, || sim.connected("hci0", 1)).expect("a link");
    sim.edit("hci0", 1, |d| d.blip = true);
    helper.first_pose(&sim, 10 * SECOND);
    helper.stop();
    assert!(sim.connected("hci0", 1), "{}", sim.log());
}

/// The adapter's event stream lags behind reads of another device's
/// properties: the loss of the helper's link and its retaking by another
/// client are still known before the exit releases anything.
#[test]
fn a_loss_behind_a_slow_event_stream_still_keeps_another_clients_link() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    sim.device("hci0", 2, |d| d.name = "Other".into());
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    sim.edit("hci0", 2, |d| d.props_delay = SECOND);
    sim.discover_for_another("hci0");
    std::thread::sleep(SECOND / 2);
    sim.edit("hci0", 1, |d| d.blip = true);
    wait(SECOND, || !sim.edit("hci0", 1, |d| d.blip)).expect("retaken");
    helper.stop();
    assert!(sim.connected("hci0", 1), "{}", sim.log());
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

/// A link lost and brought up again by another client before the helper can
/// see it down: the helper's subscription went with the old link, and the
/// new one is not its own. It subscribes again, as a borrower, and leaves
/// that link up on exit.
#[test]
fn a_link_lost_and_retaken_by_another_client_is_followed_as_a_borrower() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 8 * SECOND);
    assert_eq!(sim.calls("StartNotify hci0/01"), 1);
    let blip = Instant::now();
    sim.edit("hci0", 1, |d| d.blip = true);
    wait(10 * SECOND, || helper.poses_since(blip + SECOND / 2) > 0)
        .unwrap_or_else(|| panic!("no pose again\n{}\n{}", sim.log(), helper.statuses()));
    assert_eq!(sim.calls("StartNotify hci0/01"), 2, "{}", sim.log());
    helper.stop();
    assert_eq!(sim.calls("Disconnect hci0/01"), 0, "{}", sim.log());
    assert!(
        sim.connected("hci0", 1),
        "the other client's link was dropped"
    );
}

/// What fell before the helper's own link was made is not that link: a
/// tracker reached and lost while it woke, then connected for good, is
/// streamed from at once and released on exit like any link made here.
#[test]
fn a_link_that_fell_while_the_tracker_woke_is_not_the_one_made_after() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.awake = false);
    let helper = Helper::start(&sim, &[]);
    wait(10 * SECOND, || sim.connecting("hci0", 1)).expect("connection pending");
    sim.edit("hci0", 1, |d| d.flicker = true);
    std::thread::sleep(SECOND / 2);
    sim.edit("hci0", 1, |d| d.awake = true);
    helper.first_pose(&sim, 15 * SECOND);
    // Long enough for a helper that took its link for lost to subscribe again.
    std::thread::sleep(4 * SECOND);
    assert_eq!(sim.calls("StartNotify hci0/01"), 1, "{}", sim.log());
    helper.stop();
    assert_eq!(sim.calls("Disconnect hci0/01"), 1, "{}", sim.log());
    assert!(!sim.connected("hci0", 1), "its own link was left up");
}

/// While a tracker is looked for, the status names none: not the one that
/// was followed before, nor its battery.
#[test]
fn a_search_shows_no_tracker_of_before() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &["--nx-scan-secs", "1"]);
    helper.first_pose(&sim, 8 * SECOND);
    wait(3 * SECOND, || helper.statuses().contains("\"battery\":83")).expect("battery read");
    let before = helper.statuses().lines().count();
    // Gone for good: asleep and out of range.
    sim.edit("hci0", 1, |d| {
        d.awake = false;
        d.found_after = Some(3600 * SECOND);
        d.lose_link = true;
    });
    wait(15 * SECOND, || {
        helper.statuses().contains("tracker not found")
    })
    .unwrap_or_else(|| panic!("no search\n{}", helper.statuses()));
    let statuses = helper.statuses();
    for status in statuses.lines().skip(before) {
        if status.contains("\"scanning\"") {
            assert!(
                status.contains("\"device\":null") && status.contains("\"battery\":null"),
                "{status}"
            );
        }
    }
    assert!(
        statuses
            .lines()
            .skip(before)
            .any(|s| s.contains("\"scanning\""))
    );
    helper.stop();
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
    // Read beside the test, so that a helper that never sends a pose fails
    // it in time rather than hanging it on a read.
    let (tx, poses) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut lines = BufReader::new(stdout).lines().map_while(Result::ok);
        if lines.any(|l| l.starts_with("P ")) {
            let _ = tx.send(());
        }
        // Dropped here: the helper's stdout is closed.
    });
    poses
        .recv_timeout(5 * SECOND)
        .unwrap_or_else(|_| panic!("no pose\n{}", sim.log()));
    reader.join().unwrap();
    drop(child.stderr.take());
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

// ── Where diagnostics look ──────────────────────────────────────────────────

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

/// A dozing tracker wakes while BlueZ is slow to say whether its link is
/// up: its poses are forwarded meanwhile.
#[test]
fn poses_flow_while_the_link_check_waits_for_an_answer() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    sim.edit("hci0", 1, |d| {
        d.streaming = false;
        d.props_delay = 6 * SECOND;
    });
    // The link is checked after 3 s of silence.
    std::thread::sleep(4 * SECOND + SECOND / 2);
    sim.edit("hci0", 1, |d| d.streaming = true);
    let woke = Instant::now();
    std::thread::sleep(SECOND);
    assert!(
        helper.poses_since(woke) > 25,
        "{} poses\n{}\n{}",
        helper.poses_since(woke),
        sim.log(),
        helper.statuses()
    );
}

/// A read of the link's state that fails on a live link says nothing: the
/// link is held, not dropped.
#[test]
fn a_failed_link_check_does_not_drop_a_live_link() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    sim.edit("hci0", 1, |d| {
        d.streaming = false;
        d.fail_props = 1;
    });
    wait(8 * SECOND, || sim.edit("hci0", 1, |d| d.fail_props == 0)).expect("a link check");
    std::thread::sleep(SECOND);
    sim.edit("hci0", 1, |d| d.streaming = true);
    let woke = Instant::now();
    std::thread::sleep(SECOND);
    assert!(helper.poses_since(woke) > 25, "{}", helper.statuses());
    assert_eq!(sim.calls("Disconnect hci0/01"), 0, "{}", sim.log());
    assert_eq!(sim.calls("Connect hci0/01"), 1, "{}", sim.log());
}

/// BlueZ keeps a client's notification registration across a loss and
/// brings it back with the link: the helper releases its own when it
/// leaves a tracker, lost or disconnected here.
#[test]
fn the_subscription_is_released_when_the_helper_leaves_a_tracker() {
    // Lost.
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.retain_notify = true);
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    sim.edit("hci0", 1, |d| {
        d.awake = false;
        d.lose_link = true;
    });
    sim.device("hci0", 2, |_| {});
    wait(15 * SECOND, || sim.connected("hci0", 2)).expect("the other tracker");
    assert_eq!(sim.notifying("hci0", 1), 0, "{}", sim.log());
    helper.stop();
    // Disconnected here: the start command was refused.
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.retain_notify = true;
        d.refuse_write = 1;
    });
    let helper = Helper::start(&sim, &[]);
    wait(10 * SECOND, || sim.calls("Disconnect hci0/01") > 0).expect("a release");
    assert_eq!(sim.notifying("hci0", 1), 0, "{}", sim.log());
    // And the tracker streams on the next attempt.
    helper.first_pose(&sim, 10 * SECOND);
}

/// A tracker removed from BlueZ while it streams ends the session at once,
/// without waiting for a silent link to be checked.
#[test]
fn a_removed_tracker_ends_the_session_at_once() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    let removed = Instant::now();
    sim.remove_device("hci0", 1);
    wait(2 * SECOND, || {
        helper
            .lines_since(removed)
            .iter()
            .any(|l| l.contains("connection to the tracker lost"))
    })
    .unwrap_or_else(|| panic!("{}\n{}", sim.log(), helper.statuses()));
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

/// A link that drops ends the session at once: the reader is told before the
/// release and the pause before the next attempt (seconds), so that nothing
/// takes the last pose for a live one meanwhile; no pose follows until a new
/// session is `receiving`.
#[test]
fn a_lost_link_ends_the_session_at_once() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    helper.assert_streams_for(SECOND / 2);
    let before = Instant::now();
    sim.edit("hci0", 1, |d| d.lose_link = true);
    let ended = |l: &String| l.starts_with("S ") && !l.contains("\"receiving\"");
    // Well under the 2 s retry pause the old end waited for.
    wait(3 * SECOND / 2, || {
        helper.lines_since(before).iter().any(ended)
    })
    .unwrap_or_else(|| {
        panic!(
            "still receiving 1.5 s after the link dropped\n{}\n{}",
            sim.log(),
            helper.statuses()
        )
    });
    // Until the next session, whatever it is: no pose without `receiving`.
    std::thread::sleep(SECOND);
    let lines = helper.lines_since(before);
    let end = lines.iter().position(ended).unwrap();
    let mut receiving = false;
    for line in &lines[end..] {
        if line.starts_with("S ") {
            receiving = line.contains("\"receiving\"");
        } else if line.starts_with("P ") {
            assert!(receiving, "a pose outside a session\n{}", lines.join("\n"));
        }
    }
}

/// A running `run --source nx --output osc`, rate-capped at `max_hz`, sending
/// to a local socket: when each pose arrived.
struct OscHelper {
    child: Child,
    arrivals: Arc<Mutex<Vec<Instant>>>,
    started: Instant,
    /// Ends the receiver's thread, which is joined on drop.
    done: Arc<std::sync::atomic::AtomicBool>,
    receiver: Option<std::thread::JoinHandle<()>>,
}

impl OscHelper {
    fn start(sim: &Sim, max_hz: &str) -> Self {
        let started = Instant::now();
        let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let target = receiver.local_addr().unwrap().to_string();
        let child = Command::new(BIN)
            .args(["run", "--source", "nx", "--output", "osc"])
            .args(["--osc-target", &target, "--max-hz", max_hz])
            .env("DBUS_SYSTEM_BUS_ADDRESS", &sim.bus)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let arrivals = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&arrivals);
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ended = Arc::clone(&done);
        receiver.set_read_timeout(Some(SECOND / 10)).unwrap();
        let receiver = std::thread::spawn(move || {
            let mut buf = [0_u8; 256];
            while !ended.load(std::sync::atomic::Ordering::Relaxed) {
                if receiver.recv(&mut buf).is_ok() {
                    sink.lock().unwrap().push(Instant::now());
                }
            }
        });
        Self {
            child,
            arrivals,
            started,
            done,
            receiver: Some(receiver),
        }
    }

    /// The poses that arrived after `from` and up to `to`.
    fn between(&self, from: Instant, to: Instant) -> usize {
        let arrivals = self.arrivals.lock().unwrap();
        arrivals.iter().filter(|t| **t > from && **t <= to).count()
    }

    /// Wait for a pose sent after `since`: when it came.
    fn next_after(&self, since: Instant, within: Duration) -> Instant {
        wait(within, || self.between(since, Instant::now()) > 0).expect("a pose");
        let arrivals = self.arrivals.lock().unwrap();
        *arrivals.iter().find(|t| **t > since).unwrap()
    }
}

impl Drop for OscHelper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.done.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(receiver) = self.receiver.take() {
            let _ = receiver.join();
        }
    }
}

/// 100 ms after a pose the rate cap let through, while the tracker keeps
/// streaming at 50 Hz: the cap holds the poses since, until its interval is
/// over.
fn held_back(helper: &OscHelper) -> Instant {
    let first = helper.next_after(helper.started, 8 * SECOND);
    helper.next_after(first, 2 * SECOND);
    std::thread::sleep(SECOND / 10);
    Instant::now()
}

/// The last pose of a burst, which the OSC rate cap held back, is sent when
/// its interval is over, even though no sample follows it.
#[test]
fn a_pose_the_rate_cap_held_back_is_sent_when_the_stream_stops() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let helper = OscHelper::start(&sim, "2");
    let stopped = held_back(&helper);
    sim.edit("hci0", 1, |d| d.streaming = false);
    std::thread::sleep(SECOND);
    assert_eq!(
        helper.between(stopped + SECOND / 20, stopped + SECOND),
        1,
        "{}",
        sim.log()
    );
}

/// Once the link is lost, the pose the rate cap still holds is not sent: it
/// belongs to a session that is over. At 5 Hz the held pose falls due
/// (100 ms after the loss) before the frame wait's own tick (250 ms): the
/// wake for it is the first one after the loss.
#[test]
fn a_pose_held_back_is_not_sent_once_the_link_is_lost() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let helper = OscHelper::start(&sim, "5");
    let lost = held_back(&helper);
    sim.edit("hci0", 1, |d| d.lose_link = true);
    // Before the next session: the retry pause alone is 2 s.
    std::thread::sleep(3 * SECOND / 2);
    assert_eq!(
        helper.between(lost, lost + 3 * SECOND / 2),
        0,
        "{}",
        sim.log()
    );
}

/// A link made here is released on exit even when BlueZ refuses the first
/// `Disconnect`. (One never answered cannot be retried on exit: the whole
/// shutdown is bounded by a grace shorter than the wait for the answer.)
#[test]
fn an_exit_whose_release_is_refused_still_drops_the_link_it_opened() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    sim.edit("hci0", 1, |d| d.refuse_disconnect = 1);
    helper.stop();
    assert!(!sim.connected("hci0", 1), "{}", sim.log());
    assert_eq!(sim.calls("Disconnect hci0/01"), 2, "{}", sim.log());
}

/// A link made here whose release failed (refused, or never answered) is
/// released before another tracker is brought up, not left holding the first
/// one.
#[test]
fn a_link_left_up_is_released_before_another_tracker() {
    for ignored in [false, true] {
        let sim = Sim::new(&["hci0"]);
        sim.device("hci0", 1, |d| {
            d.refuse_notify = u32::MAX;
            match ignored {
                false => d.refuse_disconnect = 1,
                true => d.ignore_disconnect = 1,
            }
        });
        sim.device("hci0", 2, |d| d.found_after = Some(SECOND));
        let helper = Helper::start(&sim, &[]);
        helper.first_pose(&sim, 20 * SECOND);
        let log = sim.log();
        assert!(sim.connected("hci0", 2), "ignored {ignored}\n{log}");
        assert!(!sim.connected("hci0", 1), "ignored {ignored}\n{log}");
        assert_eq!(
            sim.calls("Disconnect hci0/01"),
            2,
            "ignored {ignored}\n{log}"
        );
        helper.stop();
    }
}

/// A connection asked for and given up on at exit is cancelled even when the
/// first cancel is refused: completed later, it would hold the tracker for
/// nobody.
/// Also when a link came up and fell while it was pending (a waking tracker
/// reached and not held): that was not the connection asked for.
#[test]
fn a_pending_connection_whose_cancel_fails_is_cancelled_on_exit() {
    // A flicker before the exit, or with the refusal of the cancel itself.
    for (before, with_refusal) in [(false, false), (true, false), (false, true)] {
        let sim = Sim::new(&["hci0"]);
        sim.device("hci0", 1, |d| {
            d.awake = false;
            d.refuse_disconnect = 1;
            d.flicker_on_refusal = with_refusal;
        });
        let helper = Helper::start(&sim, &[]);
        wait(10 * SECOND, || sim.connecting("hci0", 1)).expect("connection pending");
        if before {
            sim.edit("hci0", 1, |d| d.flicker = true);
            std::thread::sleep(SECOND / 2);
        }
        helper.stop();
        let log = sim.log();
        let case = format!("flicker before {before}, with the refusal {with_refusal}");
        assert!(!sim.connecting("hci0", 1), "{case}\n{log}");
    }
}

/// An exit during a release that stalls (here after a refused subscription)
/// does not wait for it past the shutdown grace: the exit's own release
/// asks again, and the link goes.
#[test]
fn an_exit_during_a_stalled_release_still_drops_the_link() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.refuse_notify = u32::MAX;
        d.ignore_disconnect = 1;
    });
    let helper = Helper::start(&sim, &[]);
    wait(10 * SECOND, || sim.calls("Disconnect hci0/01") == 1).expect("a release");
    helper.stop();
    assert!(!sim.connected("hci0", 1), "{}", sim.log());
    assert_eq!(sim.calls("Disconnect hci0/01"), 2, "{}", sim.log());
}

/// On exit every link made here is released at once: one whose Disconnect
/// is never answered does not keep the others (here one refused before,
/// asked again) from theirs within the shutdown grace.
#[test]
fn an_exit_releases_every_link_made_here_at_once() {
    // Whichever of the two stalls: one at a time, the first stalling would
    // leave no time for the second.
    for stalling in [2, 1] {
        let sim = Sim::new(&["hci0"]);
        sim.device("hci0", 1, |d| {
            d.refuse_notify = u32::MAX;
            // On the failed subscription, and by every retry until the next
            // tracker streams.
            d.refuse_disconnect = 5;
        });
        sim.device("hci0", 2, |d| d.found_after = Some(SECOND));
        let helper = Helper::start(&sim, &[]);
        helper.first_pose(&sim, 20 * SECOND);
        assert!(sim.connected("hci0", 1), "{}", sim.log());
        sim.edit("hci0", stalling, |d| d.ignore_disconnect = 1);
        helper.stop();
        let other = 3 - stalling;
        let log = sim.log();
        assert!(!sim.connected("hci0", other), "{stalling} stalled\n{log}");
    }
}

/// A connection asked for, given up on and whose cancel was refused stays
/// this process's when it completes later: taken up again meanwhile, it is
/// not asked for twice, and the link that comes up is released on exit.
#[test]
fn a_pending_connection_that_completes_after_a_refused_cancel_is_ours() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.awake = false;
        d.refuse_disconnect = 1;
    });
    let helper = Helper::start(&sim, &[]);
    // Given up on after the pending limit (20 s), and taken up again after
    // the next scan.
    wait(40 * SECOND, || sim.calls("Disconnect hci0/01") >= 1)
        .unwrap_or_else(|| panic!("given up on\n{}", sim.log()));
    std::thread::sleep(3 * SECOND);
    assert!(sim.connecting("hci0", 1), "{}", sim.log());
    assert_eq!(sim.calls("Connect hci0/01"), 1, "{}", sim.log());
    sim.edit("hci0", 1, |d| d.awake = true);
    helper.first_pose(&sim, 10 * SECOND);
    helper.stop();
    assert!(!sim.connected("hci0", 1), "{}", sim.log());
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

// ── Round 1 of #1002's review ───────────────────────────────────────────────

/// Signals another client sends the helper directly (past every match rule)
/// saying the link dropped, the device went and BlueZ left are not believed:
/// the stream goes on, and the link made here is still released on exit.
#[test]
fn signals_forged_by_another_client_are_not_believed() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    let forged = Instant::now();
    sim.forge_signals("hci0", 1);
    helper.assert_streams_for(2 * SECOND);
    assert!(
        !helper
            .lines_since(forged)
            .iter()
            .any(|l| l.contains("connection to the tracker lost")),
        "{}",
        helper.statuses()
    );
    helper.stop();
    assert!(!sim.connected("hci0", 1), "{}", sim.log());
}

/// The test bus admits only the account running the tests, and nobody may
/// read the messages sent to others.
#[test]
fn the_test_bus_admits_no_other_account_and_no_eavesdropper() {
    use dbus::channel::Channel;
    let sim = Sim::new(&["hci0"]);
    assert!(!sim.policy.contains("user="), "{}", sim.policy);
    assert!(!sim.policy.contains("eavesdrop"), "{}", sim.policy);
    let mut spy = Channel::open_private(&sim.bus).unwrap();
    spy.register().unwrap();
    let add = dbus::Message::new_method_call(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "AddMatch",
    )
    .unwrap()
    .append1("type='method_call',eavesdrop='true'");
    let _ = spy.send_with_reply_and_block(add, 2 * SECOND);
    let mut caller = Channel::open_private(&sim.bus).unwrap();
    caller.register().unwrap();
    let call = dbus::Message::new_method_call(
        "org.bluez",
        "/",
        "org.freedesktop.DBus.ObjectManager",
        "GetManagedObjects",
    )
    .unwrap();
    caller.send_with_reply_and_block(call, 2 * SECOND).unwrap();
    let deadline = Instant::now() + SECOND / 2;
    while Instant::now() < deadline {
        spy.read_write(Some(Duration::from_millis(50))).unwrap();
        while let Some(m) = spy.pop_message() {
            assert_ne!(
                m.member().as_deref(),
                Some("GetManagedObjects"),
                "another client's call was read"
            );
        }
    }
}

/// BlueZ answered the helper's own `Connect` with success but never signalled
/// the link up (BlueZ 5.66 to 5.72): it is still the helper's, streamed
/// from, and released on exit.
#[test]
fn a_link_up_without_its_signal_is_still_the_helpers() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.quiet_connect = true);
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    helper.stop();
    assert!(!sim.connected("hci0", 1), "{}", sim.log());
}

/// BlueZ answered the helper's `Connect` with success without signalling the
/// link up, then signalled it down and another client's up before the read
/// confirming it was answered: the link up is that client's, streamed from
/// but left up on exit.
#[test]
fn a_link_lost_before_its_confirmation_does_not_make_the_next_one_ours() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.quiet_connect = true;
        d.handed_over_on_connect = true;
    });
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    helper.stop();
    let log = sim.log();
    assert_eq!(sim.calls("Disconnect hci0/01"), 0, "{log}");
    assert!(sim.connected("hci0", 1), "{log}");
}

/// The helper's own link to an awake tracker falls as soon as it is up,
/// before the session takes it: the connection is asked again within the
/// short retry, not left to the rare re-arm meant for another client's.
#[test]
fn a_link_lost_as_it_comes_up_is_asked_again_soon() {
    let sim = Sim::new(&["hci0"]);
    let address = sim.device("hci0", 1, |d| d.drop_on_connect = 1);
    let helper = Helper::start(&sim, &["--nx-address", &address]);
    let took = helper.first_pose(&sim, 20 * SECOND);
    assert!(
        took < 10 * SECOND,
        "first pose after {took:?}\n{}",
        sim.log()
    );
    assert_eq!(sim.calls("Connect hci0/01"), 2, "{}", sim.log());
}

/// The same with BlueZ 5.66 to 5.72: the link comes up unsignalled for the
/// helper's request, then falls while its success is being confirmed.
#[test]
fn a_quiet_link_lost_as_it_comes_up_is_asked_again_soon() {
    let sim = Sim::new(&["hci0"]);
    let address = sim.device("hci0", 1, |d| {
        d.quiet_connect = true;
        d.drop_on_connect = 1;
    });
    let helper = Helper::start(&sim, &["--nx-address", &address]);
    let took = helper.first_pose(&sim, 20 * SECOND);
    assert!(
        took < 10 * SECOND,
        "first pose after {took:?}\n{}",
        sim.log()
    );
    assert_eq!(sim.calls("Connect hci0/01"), 2, "{}", sim.log());
}

/// BlueZ restarted during a stream: the helper follows the device anew, and
/// the link it makes with the new BlueZ is its own, released on exit.
#[test]
fn after_a_bluez_restart_the_link_made_again_is_the_helpers() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    sim.restart_bluez(SECOND);
    std::thread::sleep(3 * SECOND / 2);
    let back = Instant::now();
    wait(20 * SECOND, || helper.poses_since(back) > 0).unwrap_or_else(|| {
        panic!(
            "no pose after the restart\n{}\n{}",
            sim.log(),
            helper.statuses()
        )
    });
    helper.stop();
    assert!(!sim.connected("hci0", 1), "{}", sim.log());
}

/// A controller the user powered off is never powered on: not at start, not
/// after a stream it ended. It is skipped until the user powers it on.
#[test]
fn a_powered_off_adapter_is_never_powered_on() {
    let sim = Sim::new(&["hci0"]);
    sim.power("hci0", false);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &[]);
    wait(5 * SECOND, || helper.statuses().contains("powered off"))
        .unwrap_or_else(|| panic!("{}", helper.statuses()));
    std::thread::sleep(2 * SECOND);
    assert_eq!(sim.calls("Set hci0 Powered"), 0, "{}", sim.log());
    assert_eq!(sim.calls("StartDiscovery hci0"), 0, "{}", sim.log());
    sim.power("hci0", true);
    helper.first_pose(&sim, 10 * SECOND);
    sim.power("hci0", false);
    std::thread::sleep(4 * SECOND);
    assert_eq!(sim.calls("Set hci0 Powered"), 0, "{}", sim.log());
    assert!(!sim.connected("hci0", 1), "{}", sim.log());
}

/// A stop BlueZ refused after the scan that found the tracker, and again
/// before the stream started, is asked again while the tracker streams: no
/// discovery of the helper's is left running, and the poses keep coming.
#[test]
fn a_refused_discovery_stop_is_asked_again_while_streaming() {
    let sim = Sim::new(&["hci0"]);
    sim.trouble_discovery("hci0", 2, 0);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    assert_eq!(sim.calls("StopDiscovery hci0 refused"), 2, "{}", sim.log());
    wait(5 * SECOND, || sim.discovering("hci0") == 0)
        .unwrap_or_else(|| panic!("discovery left running\n{}", sim.log()));
    helper.assert_streams_for(SECOND);
}

/// BlueZ registered the subscription but its answer was lost: it is released
/// (the helper then streams from another tracker), not left registered for
/// BlueZ to enable again with another client's link.
#[test]
fn a_subscription_whose_answer_was_lost_is_released() {
    let sim = Sim::new(&["hci0", "hci1"]);
    // Another client's link, its first subscription taken unanswered.
    sim.device("hci0", 1, |d| {
        d.connected = true;
        d.notify_ambiguous = 1;
        d.refuse_notify = u32::MAX;
    });
    sim.device("hci1", 2, |_| {});
    let helper = Helper::start(&sim, &[]);
    wait(10 * SECOND, || sim.calls("StartNotify hci0/01") > 0).expect("a subscription");
    helper.first_pose(&sim, 15 * SECOND);
    wait(5 * SECOND, || sim.notifying("hci0", 1) == 0)
        .unwrap_or_else(|| panic!("subscription left registered\n{}", sim.log()));
}

/// Another client's connection being made, answered `Failed` "Operation
/// already in progress" by BlueZ 5.66 to 5.72: waited for, not taken for a
/// refusal (no new scan, no second `Connect`).
#[test]
fn an_older_bluez_busy_answer_is_waited_on() {
    let sim = Sim::new(&["hci0"]);
    let address = sim.device("hci0", 1, |d| {
        d.awake = false;
        d.busy_as_failed = true;
    });
    sim.connect_for_another("hci0", 1);
    let helper = Helper::start(&sim, &["--nx-address", &address]);
    wait(5 * SECOND, || sim.calls("Connect hci0/01") > 0).expect("a connect");
    std::thread::sleep(4 * SECOND);
    assert_eq!(sim.calls("Connect hci0/01"), 1, "{}", sim.log());
    assert_eq!(sim.calls("StartDiscovery hci0"), 1, "{}", sim.log());
    sim.edit("hci0", 1, |d| d.awake = true);
    helper.first_pose(&sim, 10 * SECOND);
}

// ── Round 2 of #1002's review ───────────────────────────────────────────────

/// Poses another client sends the helper directly, as if from the tracker's
/// characteristic, are not output; the tracker's own keep coming.
#[test]
fn poses_forged_by_another_client_are_not_output() {
    use dbus::arg::{PropMap, Variant};
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    let real = helper
        .lines_since(helper.started)
        .into_iter()
        .find(|l| l.starts_with("P "))
        .unwrap();
    let forged = Instant::now();
    for _ in 0..20 {
        let mut changed = PropMap::new();
        // Q1.14 0.5 in every component: a unit quaternion, not the tracker's.
        let value: Vec<u8> = vec![0x00, 0x20, 0x00, 0x20, 0x00, 0x20, 0x00, 0x20];
        changed.insert("Value".into(), Variant(Box::new(value)));
        sim.forge_properties(
            "hci0",
            1,
            "/service0010/char0015",
            "org.bluez.GattCharacteristic1",
            changed,
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let poses: Vec<String> = helper
        .lines_since(forged)
        .into_iter()
        .filter(|l| l.starts_with("P "))
        .collect();
    assert!(poses.len() > 10, "{}", helper.statuses());
    assert!(poses.iter().all(|p| *p == real), "a forged pose was output");
}

/// Advertisements another client sends the helper directly for a sleeping
/// tracker do not make it heard: the tracker really advertising is taken.
#[test]
fn advertisements_forged_by_another_client_are_not_heard() {
    use dbus::arg::{PropMap, Variant};
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.awake = false);
    sim.device("hci0", 2, |d| {
        d.found_after = Some(Duration::from_millis(1500))
    });
    let helper = Helper::start(&sim, &[]);
    let started = Instant::now();
    while started.elapsed() < 3 * SECOND && sim.calls("Connect hci0/02") == 0 {
        let mut changed = PropMap::new();
        changed.insert("RSSI".into(), Variant(Box::new(-40_i16)));
        sim.forge_properties("hci0", 1, "", "org.bluez.Device1", changed);
        std::thread::sleep(Duration::from_millis(100));
    }
    helper.first_pose(&sim, 10 * SECOND);
    assert_eq!(sim.calls("Connect hci0/01"), 0, "{}", sim.log());
}

/// Another client's connection, answered busy the BlueZ 5.66 to 5.72 way,
/// completes without `Connected` being signalled: the wake is noticed at
/// once, without another `Connect` or scan.
#[test]
fn a_borrowed_connection_that_completes_unsignalled_is_noticed() {
    let sim = Sim::new(&["hci0"]);
    let address = sim.device("hci0", 1, |d| {
        d.awake = false;
        d.busy_as_failed = true;
        d.quiet_connect = true;
    });
    sim.connect_for_another("hci0", 1);
    let helper = Helper::start(&sim, &["--nx-address", &address]);
    wait(5 * SECOND, || sim.calls("Connect hci0/01") > 0).expect("a connect");
    std::thread::sleep(SECOND);
    let woke = Instant::now();
    sim.edit("hci0", 1, |d| d.awake = true);
    wait(4 * SECOND, || helper.poses_since(woke) > 0).unwrap_or_else(|| {
        panic!(
            "no pose 4 s after the wake\n{}\n{}",
            sim.log(),
            helper.statuses()
        )
    });
    assert_eq!(sim.calls("Connect hci0/01"), 1, "{}", sim.log());
    assert_eq!(sim.calls("StartDiscovery hci0"), 1, "{}", sim.log());
}

/// An exit while a slow discovery-stop retry holds back the subscription
/// still releases the link made here, within the exit's grace.
#[test]
fn an_exit_during_a_slow_stop_retry_releases_the_link() {
    let sim = Sim::new(&["hci0"]);
    // The scan's stop and the session's retry refused; the next, beside the
    // wait, answered late.
    sim.trouble_discovery("hci0", 2, 0);
    sim.slow_stop("hci0", 3 * SECOND);
    sim.device("hci0", 1, |d| d.awake = false);
    let helper = Helper::start(&sim, &[]);
    wait(10 * SECOND, || sim.calls("StopDiscovery hci0 slow") > 0)
        .unwrap_or_else(|| panic!("no slow retry\n{}", sim.log()));
    sim.edit("hci0", 1, |d| d.awake = true);
    wait(2 * SECOND, || sim.connected("hci0", 1)).expect("connected");
    std::thread::sleep(Duration::from_millis(300));
    helper.stop();
    assert!(!sim.connected("hci0", 1), "{}", sim.log());
}

/// A tracker that sends a few frames at once and then dozes: every one is
/// output. Its first poses must not be lost to a stream not yet taking
/// notifications when the start command goes (a race: this is run in a
/// loop; the late listing below is the deterministic case). The battery is
/// read once the start command is out, not before it on the same link.
#[test]
fn the_first_frames_after_the_start_command_are_all_output() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.frames_limit = Some(8));
    let helper = Helper::start(&sim, &[]);
    wait(10 * SECOND, || sim.edit("hci0", 1, |d| d.frames_sent) == 8).expect("eight frames");
    std::thread::sleep(SECOND / 2);
    assert_eq!(helper.poses_since(helper.started), 8, "{}", sim.log());
    let log = sim.log();
    let write = log.find("WriteValue hci0/01").expect("start command");
    let read = log.find("ReadValue hci0/01").expect("battery read");
    assert!(write < read, "battery read before the start command\n{log}");
}

/// The same, when BlueZ lists the characteristic only after a while (its
/// first lookup finds none): the start command waits for it.
#[test]
fn the_first_frames_are_output_when_the_characteristic_is_listed_late() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.frames_limit = Some(8);
        d.chars_listed_late = SECOND / 3;
    });
    let helper = Helper::start(&sim, &[]);
    wait(10 * SECOND, || sim.edit("hci0", 1, |d| d.frames_sent) == 8).expect("eight frames");
    std::thread::sleep(SECOND / 2);
    assert_eq!(helper.poses_since(helper.started), 8, "{}", sim.log());
    // The first lookup found nothing: the start waited for a second one.
    let log = sim.log();
    let subscribed = log.find("StartNotify hci0/01").expect("subscribed");
    let started = log.find("WriteValue hci0/01").expect("start command");
    assert!(
        log[subscribed..started]
            .matches("GetManagedObjects")
            .count()
            >= 2,
        "the first lookup found it\n{log}"
    );
}

/// A link lost while the start command waits for the characteristic ends
/// the wait at once (its subscription released), not after the whole wait,
/// and the dead link gets no start command.
#[test]
fn a_link_lost_before_the_start_command_is_not_started() {
    let sim = Sim::new(&["hci0"]);
    // Registrations outlive the link: only the helper's own drop ends its.
    sim.device("hci0", 1, |d| {
        d.chars_listed_late = 3600 * SECOND;
        d.retain_notify = true;
    });
    let helper = Helper::start(&sim, &[]);
    wait(10 * SECOND, || sim.calls("StartNotify hci0/01") == 1).expect("subscribed");
    std::thread::sleep(SECOND / 5);
    sim.edit("hci0", 1, |d| d.lose_link = true);
    let lost = Instant::now();
    wait(10 * SECOND, || sim.notifying("hci0", 1) == 0).expect("released");
    let ended = lost.elapsed();
    let log = sim.log();
    assert!(ended < 2 * SECOND, "the wait ended after {ended:?}\n{log}");
    assert!(!log.contains("WriteValue"), "started a lost link\n{log}");
    helper.stop();
}

/// BlueZ's first object listing after the subscription stalls past the
/// start command's wait: the tracker is never started without the
/// characteristic's path. The setup ends and is made again, and the frames
/// sent once started are all output.
#[test]
fn a_stalled_object_listing_sets_up_again_rather_than_start_blind() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.frames_limit = Some(8);
        // Past the start command's wait (5 s after the stream is asked for),
        // well before the second setup's first lookup gives up.
        d.objects_stall = 6500 * SECOND / 1000;
    });
    let helper = Helper::start(&sim, &[]);
    wait(20 * SECOND, || sim.edit("hci0", 1, |d| d.frames_sent) == 8).expect("eight frames");
    std::thread::sleep(SECOND / 2);
    let log = sim.log();
    assert_eq!(helper.poses_since(helper.started), 8, "{log}");
    let stalled = log.find("GetManagedObjects stalled").expect("stalled");
    let second = log.rfind("StartNotify hci0/01").expect("subscribed");
    let started = log.find("WriteValue hci0/01").expect("start command");
    assert!(stalled < second, "subscribed once\n{log}");
    assert!(started > second, "started before the second setup\n{log}");
}

/// A tracker that never streams, whose start command is acknowledged
/// late and whose battery is low: once the gauge is read, the silence is
/// put down to the battery, not left to the next reminder.
#[test]
fn a_silent_tracker_with_a_low_battery_is_told_so_once_read() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.ack_delay = 8 * SECOND;
        d.apply_delay = 60 * SECOND;
        d.battery = 8;
    });
    let helper = Helper::start(&sim, &[]);
    wait(10 * SECOND, || {
        helper
            .statuses()
            .contains("Battery is low: replace the batteries before chasing")
    })
    .unwrap_or_else(|| panic!("no battery hint\n{}\n{}", sim.log(), helper.statuses()));
}

/// Another application holds the tracker's notifications through
/// `AcquireNotify`: the helper's start is refused, and it sends no
/// `StopNotify`, which BlueZ would carry out by closing that application's
/// socket, link up or not.
#[test]
fn notifications_acquired_by_another_client_are_left_alone() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.acquired = true);
    let helper = Helper::start(&sim, &[]);
    wait(15 * SECOND, || sim.calls("StartNotify hci0/01") >= 2).expect("refused twice");
    std::thread::sleep(SECOND);
    let log = sim.log();
    assert_eq!(sim.calls("StopNotify hci0/01"), 0, "{log}");
    assert!(
        sim.edit("hci0", 1, |d| d.acquired),
        "its socket was closed\n{log}"
    );
    helper.stop();
    assert_eq!(sim.calls("StopNotify hci0/01"), 0, "{}", sim.log());
}

/// The helper's registration is released at the end of a session (by its
/// connection: BlueZ keeps registrations across a link loss), and another
/// application then acquires the notifications: no stop reaches (and
/// closes) its socket, not even a retry of one whose answer was lost.
#[test]
fn a_released_registration_sends_no_stop_to_a_later_acquirer() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.retain_notify = true;
        d.lose_stop_reply = 1;
    });
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 10 * SECOND);
    sim.edit("hci0", 1, |d| d.lose_link = true);
    wait(5 * SECOND, || sim.notifying("hci0", 1) == 0).expect("released");
    sim.edit("hci0", 1, |d| d.acquired = true);
    wait(15 * SECOND, || sim.calls("StartNotify hci0/01") >= 2).expect("tried again");
    std::thread::sleep(3 * SECOND);
    let log = sim.log();
    assert_eq!(sim.calls("StopNotify hci0/01"), 0, "{log}");
    assert!(
        sim.edit("hci0", 1, |d| d.acquired),
        "its socket was closed\n{log}"
    );
    helper.stop();
}

/// The same tracker, still silent at the battery's next reading (a minute
/// later): the diagnosis stays, not replaced by the general low-battery
/// warning.
#[test]
fn a_silent_trackers_diagnosis_survives_the_battery_refresh() {
    const HINT: &str = "Battery is low: replace the batteries before chasing";
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.ack_delay = 8 * SECOND;
        d.apply_delay = 600 * SECOND;
        d.battery = 8;
    });
    let helper = Helper::start(&sim, &[]);
    wait(10 * SECOND, || helper.statuses().contains(HINT)).expect("diagnosis");
    wait(75 * SECOND, || sim.calls("ReadValue hci0/01") >= 2).expect("battery read again");
    std::thread::sleep(SECOND);
    let statuses = helper.statuses();
    let since = &statuses[statuses.find(HINT).expect("diagnosis")..];
    assert!(
        !since.contains("battery low — replace the batteries soon"),
        "{since}"
    );
    let last = statuses.lines().last().unwrap_or_default();
    assert!(last.contains(HINT), "{last}");
}

/// BlueZ slow to answer the reads the exit makes: the engine stopping the
/// helper (stdin closed, killed after its grace) still lets it release the
/// link it made.
#[test]
fn the_engine_stopping_the_helper_lets_it_release_a_slow_link() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    sim.edit("hci0", 1, |d| d.props_delay = 600 * SECOND / 1000);
    helper.stop_as_the_engine();
    std::thread::sleep(SECOND);
    assert!(!sim.connected("hci0", 1), "{}", sim.log());
}

/// The same for a connection still pending: it is cancelled, and the
/// tracker waking after the helper is gone is not connected.
#[test]
fn the_engine_stopping_the_helper_lets_it_cancel_a_slow_pending_connection() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.awake = false);
    let helper = Helper::start(&sim, &[]);
    wait(10 * SECOND, || sim.connecting("hci0", 1)).expect("connection pending");
    sim.edit("hci0", 1, |d| d.props_delay = 600 * SECOND / 1000);
    helper.stop_as_the_engine();
    sim.edit("hci0", 1, |d| d.awake = true);
    std::thread::sleep(2 * SECOND);
    assert!(
        !sim.connecting("hci0", 1) && !sim.connected("hci0", 1),
        "{}",
        sim.log()
    );
}

/// Another client's link, borrowed, stays up when the engine stops the
/// helper with BlueZ slow.
#[test]
fn the_engine_stopping_the_helper_leaves_a_borrowed_link_up() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    sim.connect_for_another("hci0", 1);
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    sim.edit("hci0", 1, |d| d.props_delay = 600 * SECOND / 1000);
    helper.stop_as_the_engine();
    std::thread::sleep(SECOND);
    assert!(sim.connected("hci0", 1), "{}", sim.log());
    assert_eq!(sim.calls("Disconnect hci0/01"), 0, "{}", sim.log());
}

const DOZING: &str = "stream stopped — tracker dozing";
const LOW: &str = "battery low — replace the batteries soon";
const NOT_ANSWERING: &str = "battery gauge not answering";

/// The message of the last status line.
fn last_status(helper: &Helper) -> String {
    let statuses = helper.statuses();
    statuses.lines().last().unwrap_or_default().to_string()
}

/// A tracker that streamed and then dozed, whose first battery reading
/// lands only once the stream is stale: the reading's warning joins the
/// wake instruction rather than replacing it.
fn a_late_reading_keeps_the_doze_hint(battery: u8, warning: &str) {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.battery = battery;
        d.battery_delay = 6 * SECOND;
    });
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    sim.edit("hci0", 1, |d| d.streaming = false);
    wait(5 * SECOND, || helper.statuses().contains(DOZING)).expect("stale");
    wait(10 * SECOND, || helper.statuses().contains(warning))
        .unwrap_or_else(|| panic!("no battery warning\n{}\n{}", sim.log(), helper.statuses()));
    std::thread::sleep(SECOND / 2);
    let statuses = helper.statuses();
    // The reading came after the stream went stale: the doze message was
    // first said without it.
    let stale = statuses
        .lines()
        .find(|l| l.contains(DOZING))
        .unwrap_or_default();
    assert!(
        !stale.contains(warning),
        "read before the stream went stale\n{statuses}"
    );
    let last = last_status(&helper);
    assert!(last.contains(DOZING) && last.contains(warning), "{last}");
}

#[test]
fn a_low_battery_read_late_keeps_the_doze_hint() {
    a_late_reading_keeps_the_doze_hint(12, LOW);
}

#[test]
fn an_invalid_battery_read_late_keeps_the_doze_hint() {
    a_late_reading_keeps_the_doze_hint(255, NOT_ANSWERING);
}

/// The battery's next reading (a minute later) while the tracker dozes
/// keeps the wake instruction; once poses resume, the ordinary warning is
/// back alone.
#[test]
fn a_dozing_trackers_hint_survives_the_battery_refresh() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| d.battery = 12);
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 5 * SECOND);
    wait(5 * SECOND, || helper.statuses().contains(LOW)).expect("battery warning");
    sim.edit("hci0", 1, |d| d.streaming = false);
    wait(5 * SECOND, || helper.statuses().contains(DOZING)).expect("stale");
    wait(75 * SECOND, || sim.calls("ReadValue hci0/01") >= 2).expect("battery read again");
    std::thread::sleep(SECOND);
    let last = last_status(&helper);
    assert!(last.contains(DOZING) && last.contains(LOW), "{last}");
    sim.edit("hci0", 1, |d| d.streaming = true);
    let awake = Instant::now();
    wait(2 * SECOND, || helper.poses_since(awake) > 0).expect("poses resume");
    std::thread::sleep(SECOND / 2);
    let last = last_status(&helper);
    assert!(
        last.contains("receiving") && last.contains(LOW) && !last.contains(DOZING),
        "{last}"
    );
}

/// A pose the OSC rate cap holds when its stream goes stale is not sent:
/// at 0.475 Hz the second of two poses falls due 2.1 s after the first,
/// past the stale delay (2 s), and goes with the stream. An undecodable
/// notification after them moves the loop's wake-ups so that the first one
/// past the stale delay is the held pose's.
#[test]
fn a_held_pose_is_not_sent_after_its_stream_went_stale() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.frames_limit = Some(2);
        d.undecodable_after = Some(SECOND / 8);
    });
    let helper = OscHelper::start(&sim, "0.475");
    let first = helper.next_after(helper.started, 8 * SECOND);
    std::thread::sleep(4 * SECOND);
    assert_eq!(
        helper.between(first + SECOND / 2, first + 4 * SECOND),
        0,
        "{}",
        sim.log()
    );
}

/// What the tracker sends is what is output, component for component, and
/// what the helper asks of it is the whole start command, on its
/// characteristic: a non-default rate (20 Hz) streams at that rate.
#[test]
fn wire_values_go_through_in_both_directions() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    let helper = Helper::start(&sim, &["--nx-rate", "20"]);
    helper.first_pose(&sim, 10 * SECOND);
    let log = sim.log();
    // 20 as a little-endian u32, then enable.
    assert!(log.contains("written hci0/01 char0011 1400000001"), "{log}");
    let line = helper
        .lines_since(helper.started)
        .into_iter()
        .find(|l| l.starts_with("P "))
        .expect("a pose");
    let got: Vec<f32> = line[2..].split(' ').map(|v| v.parse().unwrap()).collect();
    assert_eq!(got.len(), 4, "{line}");
    for (got, want) in got.iter().zip(bluez_sim::POSE) {
        assert!(
            (got - want).abs() < 1e-3,
            "{line}: want {:?}",
            bluez_sim::POSE
        );
    }
    let from = Instant::now();
    std::thread::sleep(2 * SECOND);
    let poses = helper.poses_since(from);
    assert!((30..=50).contains(&poses), "{poses} poses in 2 s at 20 Hz");
}

/// A link made here whose release is refused at the session's end and
/// again before the next tracker is brought up keeps being asked for while
/// that next tracker streams: it does not stay up beside it.
#[test]
fn a_link_left_up_is_released_while_the_next_tracker_streams() {
    let sim = Sim::new(&["hci0"]);
    // Refused more often than the session boundaries ask: the last ones are
    // asked while the second tracker streams.
    sim.device("hci0", 1, |d| {
        d.refuse_notify = u32::MAX;
        d.refuse_disconnect = 5;
    });
    sim.device("hci0", 2, |d| d.found_after = Some(SECOND));
    let helper = Helper::start(&sim, &[]);
    helper.first_pose(&sim, 20 * SECOND);
    let streaming = Instant::now();
    assert!(
        sim.connected("hci0", 1),
        "released before streaming\n{}",
        sim.log()
    );
    wait(30 * SECOND, || !sim.connected("hci0", 1))
        .unwrap_or_else(|| panic!("first link left up\n{}", sim.log()));
    let log = sim.log();
    assert_eq!(sim.calls("Disconnect hci0/01"), 6, "{log}");
    assert!(sim.connected("hci0", 2), "{log}");
    std::thread::sleep(SECOND / 2);
    assert!(
        helper.poses_since(streaming) > 10,
        "the stream stopped\n{log}"
    );
    helper.stop();
}

/// Slow devices on the first adapter do not hold its scan past its window:
/// eight unrelated ones each 500 ms to read, a one-second window, and the
/// tracker on the next adapter streams soon after that window.
#[test]
fn slow_devices_do_not_hold_a_scan_past_its_window() {
    let sim = Sim::new(&["hci0", "hci1"]);
    for n in 1..=8 {
        sim.device("hci0", n, |d| {
            d.name = format!("Speaker {n}");
            d.props_delay = SECOND / 2;
        });
    }
    sim.device("hci1", 9, |_| {});
    let helper = Helper::start(&sim, &["--nx-scan-secs", "1"]);
    let took = helper.first_pose(&sim, 15 * SECOND);
    assert!(
        took < 5 * SECOND,
        "first pose after {took:?}\n{}",
        sim.log()
    );
}

/// BlueZ answers a discovery start "in progress" on the first adapter though
/// no discovery of this process's runs there: that window fails at once,
/// and the tracker on the next adapter streams without waiting it out.
#[test]
fn a_discovery_in_progress_not_ours_moves_to_the_next_adapter() {
    let sim = Sim::new(&["hci0", "hci1"]);
    sim.discovery_in_progress("hci0", u32::MAX);
    sim.device("hci1", 1, |_| {});
    let helper = Helper::start(&sim, &["--nx-scan-secs", "10"]);
    let took = helper.first_pose(&sim, 20 * SECOND);
    assert!(
        took < 5 * SECOND,
        "first pose after {took:?}\n{}",
        sim.log()
    );
}

/// A link made here whose release is refused, retried while another
/// tracker streams (queued when that one was chosen), is not released
/// behind the session that takes the first tracker up again (still
/// connected): its queued retry is dropped first.
#[test]
fn a_link_taken_up_again_is_not_released_by_its_queued_retry() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.refuse_notify = 1;
        d.refuse_disconnect = u32::MAX;
    });
    let helper = Helper::start(&sim, &[]);
    wait(10 * SECOND, || sim.calls("Disconnect hci0/01") >= 1)
        .unwrap_or_else(|| panic!("{}", sim.log()));
    // The next tracker is chosen (a retry is queued for the first), and its
    // session fails: the first, still up, is taken up again.
    sim.device("hci0", 2, |d| d.refuse_notify = u32::MAX);
    helper.first_pose(&sim, 20 * SECOND);
    assert!(sim.calls("Connect hci0/02") >= 1, "{}", sim.log());
    // Longer than the retries' longest backoff (30 s).
    std::thread::sleep(32 * SECOND);
    let log = sim.log();
    let lines: Vec<&str> = log.lines().collect();
    let reused = lines
        .iter()
        .rposition(|l| *l == "StartNotify hci0/01")
        .expect("taken up again");
    let after = lines[reused..]
        .iter()
        .filter(|l| **l == "Disconnect hci0/01")
        .count();
    assert_eq!(after, 0, "{log}");
    assert!(sim.connected("hci0", 1), "{log}");
    assert_eq!(sim.calls("Connect hci0/01"), 1, "{log}");
}

/// A one-second window while another client discovers: an awake tracker
/// listed from before, its kept signal strength never signalled, is chosen
/// when the window ends, even though the last look at the devices is cut
/// short by the deadline.
#[test]
fn a_known_awake_tracker_is_chosen_when_a_short_window_ends() {
    let sim = Sim::new(&["hci0"]);
    sim.discover_for_another("hci0");
    sim.device("hci0", 1, |d| {
        d.rssi_retained = true;
        d.props_delay = Duration::from_millis(5);
    });
    let helper = Helper::start(&sim, &["--nx-scan-secs", "1"]);
    helper.first_pose(&sim, 8 * SECOND);
}

/// A sleeping tracker only known from BlueZ's cache, slow to read, still
/// gets its connection asked for when a short window ends.
#[test]
fn a_cached_sleeping_tracker_gets_its_connection_when_a_short_window_ends() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.awake = false;
        d.props_delay = Duration::from_millis(10);
    });
    let _helper = Helper::start(&sim, &["--nx-scan-secs", "1"]);
    wait(8 * SECOND, || sim.calls("Connect hci0/01") > 0)
        .unwrap_or_else(|| panic!("no connection asked for\n{}", sim.log()));
}

/// A sleeping tracker renamed after a window's first look, read again under
/// its new name by a look the deadline then cuts short (on a slow device
/// reached after it): it is no longer a match, and no connection is asked
/// for it. Every window renames it again; BlueZ's listing order varies, so
/// several windows have a look reach it first.
#[test]
fn a_tracker_renamed_during_a_short_window_is_not_connected() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.awake = false;
        d.renamed_after = Some((SECOND / 4, "Other".into()));
    });
    sim.device("hci0", 2, |d| {
        d.name = "Speaker".into();
        d.slow_behind = Some((1, 5 * SECOND));
    });
    let _helper = Helper::start(&sim, &["--nx-scan-secs", "2"]);
    wait(40 * SECOND, || {
        sim.calls("StartDiscovery hci0") >= 9 || sim.calls("Connect hci0/01") > 0
    })
    .unwrap_or_else(|| panic!("windows not ending\n{}", sim.log()));
    let log = sim.log();
    assert_eq!(sim.calls("Connect hci0/01"), 0, "{log}");
}

/// A connection asked for and given up on, whose cancel is refused at the
/// session's end and before the next tracker, is cancelled while that next
/// tracker streams; the tracker waking later does not leave its link up.
#[test]
fn a_pending_connection_whose_cancels_were_refused_does_not_stay_up() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.awake = false;
        // Every cancel asked until the tracker has woken: the retry then
        // finds the link up, as this process's.
        d.refuse_disconnect = 6;
    });
    let helper = Helper::start(&sim, &[]);
    // Given up on after the pending limit (20 s); the next tracker appears.
    wait(40 * SECOND, || sim.calls("Disconnect hci0/01") >= 1)
        .unwrap_or_else(|| panic!("given up on\n{}", sim.log()));
    sim.device("hci0", 2, |_| {});
    helper.first_pose(&sim, 15 * SECOND);
    assert!(
        sim.connecting("hci0", 1),
        "cancelled before streaming\n{}",
        sim.log()
    );
    let streaming = Instant::now();
    sim.edit("hci0", 1, |d| d.awake = true);
    wait(5 * SECOND, || sim.connected("hci0", 1))
        .unwrap_or_else(|| panic!("never came up\n{}", sim.log()));
    wait(25 * SECOND, || {
        !sim.connected("hci0", 1) && !sim.connecting("hci0", 1)
    })
    .unwrap_or_else(|| panic!("first link left up\n{}", sim.log()));
    std::thread::sleep(3 * SECOND);
    let log = sim.log();
    assert!(!sim.connected("hci0", 1), "{log}");
    assert!(sim.connected("hci0", 2), "{log}");
    assert!(helper.poses_since(streaming + 2 * SECOND) > 10, "{log}");
    helper.stop();
}
