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

/// A tracker that obeys a stop some time after acknowledging it has stopped.
#[test]
fn a_stop_obeyed_late_is_a_stop() {
    let sim = Sim::new(&["hci0"]);
    for (n, late_ms) in [(1, 300), (2, 650)] {
        let address = sim.device("hci0", n, |d| {
            d.connected = true;
            d.streaming = true;
            d.apply_delay = Duration::from_millis(late_ms);
        });
        let args = ["probe", "--stop", "--secs", "1", "--address", &address];
        let text = assert_ok(&sim, &args);
        assert!(
            text.contains("0 in the 1s after — stream stopped"),
            "{text}"
        );
        let delay: u64 = text
            .split_once(" ms after its acknowledgement")
            .and_then(|(head, _)| head.rsplit_once('(')?.1.parse().ok())
            .unwrap_or_else(|| panic!("no delay in {text}"));
        assert!(
            (late_ms.saturating_sub(250)..late_ms + 300).contains(&delay),
            "{delay} ms for {late_ms} ms\n{text}"
        );
    }
}

/// A loss the link's watch saw ends a measurement at once, even while a
/// check of the link is still waiting for the Bluetooth stack.
#[test]
fn a_loss_ends_a_measurement_while_a_link_check_hangs() {
    let sim = Sim::new(&["hci0"]);
    let address = sim.device("hci0", 1, |d| {
        d.connected = true;
        d.streaming = true;
        d.slow_reads_after = Some((10, 8 * SECOND));
        d.lose_link_after = Some(20);
    });
    let args = [
        "probe",
        "--rate",
        "50",
        "--secs",
        "6",
        "--address",
        &address,
    ];
    let started = Instant::now();
    let (ok, text) = diagnostic(&sim, &args);
    assert!(!ok && !text.contains(" Hz "), "{text}");
    assert!(text.contains("lost"), "{text}");
    assert!(
        started.elapsed() < 4 * SECOND,
        "{:?}\n{text}",
        started.elapsed()
    );
}

/// A slow answer about the link does not move a stop's timing: the frames
/// that came before the write are not counted as after it, and the delay to
/// the stop is the tracker's, not the Bluetooth stack's.
#[test]
fn a_stop_is_timed_beside_a_slow_link_check() {
    let sim = Sim::new(&["hci0"]);
    let address = sim.device("hci0", 1, |d| {
        d.connected = true;
        d.streaming = true;
        // Obeyed after 300 ms: some frames follow the write.
        d.apply_delay = Duration::from_millis(300);
        d.slow_reads_after = Some((10, Duration::from_millis(1400)));
    });
    let args = ["probe", "--stop", "--secs", "1", "--address", &address];
    let text = assert_ok(&sim, &args);
    assert!(text.contains("— stream stopped"), "{text}");
    let delay: u64 = text
        .split_once(" ms after its acknowledgement")
        .and_then(|(head, _)| head.rsplit_once('(')?.1.parse().ok())
        .unwrap_or_else(|| panic!("no delay in {text}"));
    assert!((150..700).contains(&delay), "{delay} ms\n{text}");
    let during: u64 = text
        .split_once(" until it took effect")
        .and_then(|(head, _)| head.rsplit_once(", ")?.1.parse().ok())
        .unwrap_or_else(|| panic!("no count in {text}"));
    assert!(
        (5..=35).contains(&during),
        "{during} frames after the write\n{text}"
    );
}

/// What was counted, read or listed over a link lost meanwhile says nothing
/// about the tracker: every diagnostic fails, with no figure and no verdict.
#[test]
fn a_diagnostic_whose_link_is_lost_gives_no_result() {
    let sim = Sim::new(&["hci0"]);
    let cases: [(&[&str], &[&str]); 6] = [
        (&["probe", "--rate", "50", "--secs", "2"], &[" Hz"]),
        (&["probe", "--cmd", "3200000001", "--secs", "2"], &[" Hz"]),
        (&["probe", "--sweep", "50,60,70", "--secs", "1"], &[]),
        (
            &["probe", "--stop", "--secs", "2"],
            &["stopped", "honoured", "no verdict"],
        ),
        (
            &["kick", "--no-rearm", "--secs", "1"],
            &["after:", "stall", "no change", "=>"],
        ),
        (&["kick", "--secs", "1"], &["after:", "stall", "=>"]),
    ];
    for (n, (command, never)) in cases.iter().enumerate() {
        let n = n as u8 + 1;
        // Lost in the first window for most, in the second for `kick` and
        // in the second step for the sweep.
        let after = if command[0] == "kick" || command[1] == "--sweep" {
            60
        } else {
            10
        };
        let address = sim.device("hci0", n, |d| {
            d.connected = true;
            d.streaming = true;
            // Nothing wakes it again: the link stays down.
            d.awake = false;
            d.lose_link_after = Some(after);
        });
        let args = [command, &["--address", address.as_str()][..]].concat();
        let started = Instant::now();
        let (ok, text) = diagnostic(&sim, &args);
        assert!(
            !ok && text.contains("link to the tracker was lost"),
            "{args:?}\n{text}"
        );
        for word in *never {
            assert!(!text.contains(word), "{args:?} printed {word:?}\n{text}");
        }
        // Noticed when it happens, not at the end of the windows.
        assert!(
            started.elapsed() < 4 * SECOND,
            "{args:?} {:?}",
            started.elapsed()
        );
        if command[1] == "--sweep" {
            assert!(
                !text.contains("rate   60") && !text.contains("rate   70"),
                "{text}"
            );
        }
    }

    // The battery and the GATT table: read over a link that goes meanwhile.
    for (n, command) in [(7_u8, "battery"), (8, "gatt")] {
        let address = sim.device("hci0", n, |d| {
            d.connected = true;
            d.awake = false;
            d.battery_delay = SECOND;
        });
        let args = [command, "--address", &address];
        let (ok, text) = std::thread::scope(|scope| {
            let run = scope.spawn(|| diagnostic(&sim, &args));
            wait(8 * SECOND, || {
                sim.calls(&format!("ReadValue hci0/{n:02X}")) > 0
            })
            .expect("the battery is read");
            sim.edit("hci0", n, |d| d.lose_link = true);
            run.join().unwrap()
        });
        assert!(
            !ok && text.contains("link to the tracker was lost"),
            "{args:?}\n{text}"
        );
        assert!(!text.contains("battery:"), "{text}");
    }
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

/// The same loss during a diagnostic: no result, though the link looks up at
/// every look, and the link (another client's now) is left up.
#[test]
fn a_diagnostic_across_a_momentary_loss_gives_no_result() {
    let sim = Sim::new(&["hci0"]);
    for (n, command) in [
        (1_u8, &["probe", "--rate", "50", "--secs", "5"][..]),
        (2, &["probe", "--stop", "--secs", "5"]),
        (3, &["kick", "--no-rearm", "--secs", "5"]),
    ] {
        // Brought up by the diagnostic itself, then lost and retaken.
        let address = sim.device("hci0", n, |d| {
            d.streaming = true;
            d.blip_after = Some(5);
        });
        let args = [command, &["--address", address.as_str()][..]].concat();
        let (ok, text) = diagnostic(&sim, &args);
        assert!(
            !ok && text.contains("link to the tracker was lost"),
            "{args:?}\n{text}"
        );
        assert!(
            !text.contains(" Hz") && !text.contains("=>"),
            "{args:?}\n{text}"
        );
        assert_eq!(
            sim.calls(&format!("Disconnect hci0/{n:02X}")),
            0,
            "{}",
            sim.log()
        );
        assert!(sim.connected("hci0", n));
    }
}

/// The rate is what came in the window asked for, however long the write
/// takes to be acknowledged.
#[test]
fn a_rate_is_measured_over_the_window_asked_for() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.connected = true;
        d.streaming = true;
        d.ack_delay = 5 * SECOND;
    });
    for command in [
        &["probe", "--rate", "50", "--secs", "1"][..],
        &["probe", "--cmd", "3200000001", "--secs", "1"],
        &["probe", "--sweep", "50", "--secs", "1"],
    ] {
        // 50 Hz through the window and a little more, then next to nothing
        // until the acknowledgement: a count that ran until then would read
        // some 15 Hz.
        sim.edit("hci0", 1, |d| {
            d.frames_sent = 0;
            d.slow_after = Some((70, SECOND));
        });
        let text = assert_ok(&sim, command);
        let hz: f64 = text
            .split_once(" Hz")
            .and_then(|(head, _)| head.rsplit_once("-> ")?.1.trim().parse().ok())
            .unwrap_or_else(|| panic!("no rate in {text}"));
        assert!((25.0..=55.0).contains(&hz), "{command:?}: {hz} Hz\n{text}");
        assert!(text.contains("still unacknowledged after 1s"), "{text}");
    }
}

/// Nor does a slow answer about the link stretch the window, or let frames
/// from after it into the count: the link is asked about beside the count.
#[test]
fn a_rate_is_not_stretched_by_a_slow_link_check() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.connected = true;
        d.streaming = true;
    });
    for command in [
        &["probe", "--rate", "50", "--secs", "1"][..],
        &["probe", "--cmd", "3200000001", "--secs", "1"],
        &["probe", "--sweep", "50", "--secs", "1"],
    ] {
        // A few frames into the window, every read of the device's state
        // takes 1.4 s: a window that waited for it would last some 1.6 s and
        // count what came meanwhile, or divide 50 frames by it.
        sim.edit("hci0", 1, |d| {
            d.frames_sent = 0;
            d.slow_reads_after = Some((10, Duration::from_millis(1400)));
        });
        let text = assert_ok(&sim, command);
        let line = text
            .lines()
            .find(|l| l.contains(" Hz"))
            .unwrap_or_else(|| panic!("no rate in {text}"));
        let hz: f64 = line
            .split_once(" Hz")
            .and_then(|(head, _)| head.rsplit_once("-> ")?.1.trim().parse().ok())
            .unwrap_or_else(|| panic!("no rate in {text}"));
        let frames: u64 = line
            .split_once('(')
            .and_then(|(_, tail)| tail.split_once(" frames")?.0.trim().parse().ok())
            .unwrap_or_else(|| panic!("no count in {text}"));
        assert!((40.0..=56.0).contains(&hz), "{command:?}: {hz} Hz\n{text}");
        assert!(
            (40..=56).contains(&frames),
            "{command:?}: {frames} frames\n{text}"
        );
    }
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

/// A rate that falls between the two windows of `kick` is reported as such.
#[test]
fn a_falling_rate_is_not_reported_as_no_change() {
    let sim = Sim::new(&["hci0"]);
    let slowing = |d: &mut Device| {
        d.connected = true;
        d.streaming = true;
        d.slow_after = Some((50, Duration::from_millis(110)));
    };
    sim.device("hci0", 1, slowing);
    let text = assert_ok(&sim, &["kick", "--no-rearm", "--secs", "1"]);
    assert!(
        text.contains("rate fell on its own") && !text.contains("no change"),
        "{text}"
    );

    // A steady one still is no change.
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.connected = true;
        d.streaming = true;
    });
    let text = assert_ok(&sim, &["kick", "--no-rearm", "--secs", "1"]);
    assert!(text.contains("no change"), "{text}");
}

/// A sweep that names no rate is refused before any Bluetooth work.
#[test]
fn an_empty_sweep_is_refused_before_connecting() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    for spec in [",", "", " "] {
        let (ok, text) = diagnostic(&sim, &["probe", "--sweep", spec]);
        assert!(!ok, "{spec:?}\n{text}");
        assert_eq!(sim.log(), "", "{spec:?} reached the adapter");
    }
}

/// A write that fails because the link fell says nothing about the command:
/// the loss is what is reported.
#[test]
fn a_write_failed_by_a_lost_link_reports_the_loss() {
    let sim = Sim::new(&["hci0"]);
    for (n, args) in [
        (1, &["probe", "--rate", "50", "--secs", "1"][..]),
        (2, &["probe", "--stop", "--secs", "1"]),
    ] {
        let address = sim.device("hci0", n, |d| {
            d.connected = true;
            d.streaming = true;
            d.drop_on_write = true;
        });
        let args = [args, &["--address", &address]].concat();
        let (ok, text) = diagnostic(&sim, &args);
        assert!(
            !ok && !text.contains(" Hz ") && !text.contains("stop (enable=0)"),
            "{text}"
        );
        assert!(text.contains("lost"), "{args:?}\n{text}");
    }
}

/// A malformed address is a usage error of the diagnostic, before any
/// Bluetooth work; every way of writing a good one names the tracker.
#[test]
fn a_diagnostic_takes_its_address_however_it_is_written() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |_| {});
    for wrong in ["AA:BB:CC:DD:EE", "tracker", ""] {
        let out = Command::new(BIN)
            .args(["battery", "--address", wrong])
            .env("DBUS_SYSTEM_BUS_ADDRESS", &sim.bus)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{wrong:?}\n{text}");
        assert!(text.contains("not a tracker address"), "{text}");
        assert!(!text.contains("--nx-address"), "{text}");
        assert_eq!(sim.log(), "", "{wrong:?} reached the adapter");
    }
    for written in ["aabbccddee01", "aa:bb:cc:dd:ee:01"] {
        let text = assert_ok(&sim, &["battery", "--address", written]);
        assert!(text.contains("83%"), "{written}\n{text}");
    }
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

/// BlueZ lists the services as it finds them: the battery found after the
/// orientation service is still read, since only the end of the resolution
/// says a service is absent. Also on a link this run brings up, and for the
/// stream (which needs the orientation service alone, but waits the same).
#[test]
fn a_service_found_late_is_not_reported_absent() {
    let late = |d: &mut Device| d.battery_service_after = Some(Instant::now() + 2 * SECOND);
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.connected = true;
        late(d);
    });
    let args = ["battery", "--address", "AA:BB:CC:DD:EE:01"];
    assert!(assert_ok(&sim, &args).contains("83%"));
    assert_eq!(sim.calls("Disconnect hci0/01"), 0, "{}", sim.log());

    sim.device("hci0", 2, late);
    let args = ["battery", "--address", "AA:BB:CC:DD:EE:02"];
    assert!(assert_ok(&sim, &args).contains("83%"));
    assert_eq!(sim.calls("Disconnect hci0/02"), 1, "{}", sim.log());

    sim.device("hci0", 3, late);
    let helper = Helper::start(&sim, &["--nx-address", "AA:BB:CC:DD:EE:03"]);
    helper.first_pose(&sim, 8 * SECOND);
    wait(3 * SECOND, || helper.statuses().contains("\"battery\":83"))
        .unwrap_or_else(|| panic!("no battery level\n{}", helper.statuses()));
    helper.stop();
}

/// Services that never resolve are a reported timeout, not a device read
/// half-listed; a link lost meanwhile ends the wait at once. Neither drops a
/// link found up.
#[test]
fn an_unfinished_resolution_is_an_error_not_a_partial_list() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.connected = true;
        d.unresolved = true;
    });
    let args = ["battery", "--address", "AA:BB:CC:DD:EE:01"];
    let started = Instant::now();
    let (ok, text) = diagnostic(&sim, &args);
    assert!(!ok && text.contains("not resolved within 10 s"), "{text}");
    assert!(!text.contains("battery: absent"), "{text}");
    assert!(started.elapsed() < 13 * SECOND, "{:?}", started.elapsed());
    assert_eq!(sim.calls("Disconnect hci0/01"), 0, "{}", sim.log());

    let lost = std::thread::scope(|scope| {
        let run = scope.spawn(|| (Instant::now(), diagnostic(&sim, &args)));
        std::thread::sleep(SECOND);
        sim.edit("hci0", 1, |d| d.lose_link = true);
        let (started, (ok, text)) = run.join().unwrap();
        assert!(!ok, "{text}");
        started.elapsed()
    });
    assert!(lost < 4 * SECOND, "the wait outlived the link: {lost:?}");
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

/// A reader that leaves in the middle of a long window is noticed then, not
/// at the next line printed: the link is released within moments.
#[test]
fn a_diagnostic_whose_reader_leaves_meanwhile_drops_its_link_at_once() {
    let sim = Sim::new(&["hci0"]);
    for (n, args) in [
        (1_u8, &["probe", "--rate", "50", "--secs", "30"][..]),
        (2, &["probe", "--stop", "--secs", "30"]),
        (3, &["kick", "--no-rearm", "--secs", "30"]),
        (4, &["scan", "--secs", "30"]),
    ] {
        let address = sim.device("hci0", n, |_| {});
        let scan = args[0] == "scan";
        let device = ["--address", address.as_str()];
        let begun = if scan {
            "StartDiscovery hci0".to_owned()
        } else {
            format!("StartNotify hci0/{n:02X}")
        };
        let before = sim.calls(&begun);
        let mut child = Command::new(BIN)
            .args(args)
            .args(if scan { &[][..] } else { &device[..] })
            .env("DBUS_SYSTEM_BUS_ADDRESS", &sim.bus)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        wait(10 * SECOND, || sim.calls(&begun) > before).expect("the window begins");
        std::thread::sleep(SECOND / 2);
        drop(child.stdout.take());
        wait(4 * SECOND, || child.try_wait().unwrap().is_some())
            .unwrap_or_else(|| panic!("{args:?} outlived its reader\n{}", sim.log()));
        assert!(!sim.connected("hci0", n), "{args:?}\n{}", sim.log());
        let _ = child.kill();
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
    // `link` is said of the connected one only, the one heard has its signal.
    let line = |n: u8| {
        let address = format!("AA:BB:CC:DD:EE:0{n}");
        text.lines()
            .find(|l| l.starts_with(&address))
            .unwrap_or_else(|| panic!("{address} not listed\n{text}"))
            .split_whitespace()
            .nth(1)
            .unwrap()
            .to_owned()
    };
    assert_eq!(line(1), "-50", "{text}");
    assert_eq!(line(3), "link", "{text}");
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
        std::thread::spawn(move || {
            let mut buf = [0_u8; 256];
            while receiver.recv(&mut buf).is_ok() {
                sink.lock().unwrap().push(Instant::now());
            }
        });
        Self {
            child,
            arrivals,
            started,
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
            // On the failed subscription, and before the next tracker.
            d.refuse_disconnect = 2;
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
/// this process's when it completes later: asked for again meanwhile, BlueZ
/// answers "in progress", and the link that comes up is released on exit.
#[test]
fn a_pending_connection_that_completes_after_a_refused_cancel_is_ours() {
    let sim = Sim::new(&["hci0"]);
    sim.device("hci0", 1, |d| {
        d.awake = false;
        d.refuse_disconnect = 1;
    });
    let helper = Helper::start(&sim, &[]);
    // Given up on after the pending limit (20 s), and asked for again.
    wait(40 * SECOND, || sim.calls("Connect hci0/01") >= 2)
        .unwrap_or_else(|| panic!("asked again\n{}", sim.log()));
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
