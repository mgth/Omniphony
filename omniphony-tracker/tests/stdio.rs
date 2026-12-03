//! End-to-end tests of the built binary with the `sony` source (no Bluetooth
//! hardware needed): the stdio protocol, stdin-EOF exit, fatal errors. The
//! hidden `stall` source stands in for a Bluetooth backend call that never
//! returns, to check that shutdown stays bounded.

use std::io::{BufRead, BufReader};
use std::net::{Ipv4Addr, UdpSocket};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_omniphony-tracker");
const TIMEOUT: Duration = Duration::from_secs(5);

struct Helper {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
}

impl Helper {
    fn spawn(port: u16) -> Self {
        Self::spawn_with(&["--source", "sony", "--sony-port", &port.to_string()])
    }

    /// Spawn `run --output stdio` with extra arguments.
    fn spawn_with(args: &[&str]) -> Self {
        let mut child = Command::new(BIN)
            .args(["run", "--output", "stdio"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn helper");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            lines,
        }
    }

    fn next_line(&self) -> String {
        self.lines
            .recv_timeout(TIMEOUT)
            .expect("helper printed nothing in time")
    }

    /// Next `S` line, parsed.
    fn next_status(&self) -> serde_json::Value {
        let line = self.next_line();
        let json = line
            .strip_prefix("S ")
            .unwrap_or_else(|| panic!("expected a status line, got {line:?}"));
        serde_json::from_str(json).expect("status is JSON")
    }

    fn wait_exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                panic!("helper did not exit in time");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait for `waiting` and return the bound UDP port.
    fn wait_listening(&self) -> u16 {
        assert_eq!(self.next_status()["state"], "starting");
        let waiting = self.next_status();
        assert_eq!(waiting["state"], "waiting");
        let message = waiting["message"].as_str().unwrap();
        message
            .rsplit(':')
            .next()
            .and_then(|p| p.parse().ok())
            .unwrap_or_else(|| panic!("no port in {message:?}"))
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn exits_on_stdin_eof() {
    let mut helper = Helper::spawn(0);
    helper.wait_listening();
    drop(helper.stdin.take());
    let status = helper.wait_exit();
    assert!(status.success(), "{status:?}");
}

/// The reader of stdout goes away while stdin stays open and the source is
/// idle (no sample, so no write would notice): the helper exits and frees its
/// port.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn exits_when_stdout_closes_while_idle() {
    let mut child = Command::new(BIN)
        .args([
            "run",
            "--output",
            "stdio",
            "--source",
            "sony",
            "--sony-port",
            "0",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn helper");
    let _stdin = child.stdin.take();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut port = None;
    for _ in 0..2 {
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        if line.contains("\"waiting\"") {
            let json: serde_json::Value = serde_json::from_str(&line[2..]).unwrap();
            let message = json["message"].as_str().unwrap();
            port = message
                .rsplit(':')
                .next()
                .and_then(|p| p.parse::<u16>().ok());
        }
    }
    let port = port.expect("waiting status with its port");
    drop(stdout);

    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("helper did not exit when its stdout reader went away");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "{status:?}");
    UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).expect("the port is free again");
}

#[test]
fn streams_poses_and_status_then_goes_stale() {
    let mut helper = Helper::spawn(0);
    let port = helper.wait_listening();
    let source = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let target = (Ipv4Addr::LOCALHOST, port);
    source.send_to(b"bad JSON", target).unwrap();
    source
        .send_to(
            br#"{"version":2,"device":"WH-1000XM5","quaternion":[2,0,0,2],"extra":true}"#,
            target,
        )
        .unwrap();

    let receiving = helper.next_status();
    assert_eq!(receiving["state"], "receiving");
    assert_eq!(receiving["device"], "WH-1000XM5");
    assert!(receiving["battery"].is_null());
    assert_eq!(helper.next_line(), "P 0 0 0.70710677 0.70710677");

    // Same status again: a second sample emits a pose only.
    source
        .send_to(
            br#"{"version":2,"device":"WH-1000XM5","quaternion":[1,0,0,0]}"#,
            target,
        )
        .unwrap();
    assert_eq!(helper.next_line(), "P 0 0 0 1");

    // No input for 2 s: stale, and no invented pose.
    let stale = helper.next_status();
    assert_eq!(stale["state"], "stale");

    // Recovers on the next sample.
    source
        .send_to(br#"{"version":2,"quaternion":[1,0,0,0]}"#, target)
        .unwrap();
    let back = helper.next_status();
    assert_eq!(back["state"], "receiving");
    assert!(back["device"].is_null());
    assert_eq!(helper.next_line(), "P 0 0 0 1");

    drop(helper.stdin.take());
    assert!(helper.wait_exit().success());
    // The socket is released on exit.
    let _reclaimed = UdpSocket::bind(target).unwrap();
}

/// One sender whose packets name the device only now and then is one device
/// with one status: the name is kept while the stream lasts.
#[test]
fn a_name_given_in_some_packets_only_is_kept_for_the_stream() {
    let helper = Helper::spawn(0);
    let port = helper.wait_listening();
    let source = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let target = (Ipv4Addr::LOCALHOST, port);
    let named = |device: &str| {
        format!(r#"{{"version":2,"device":"{device}","quaternion":[1,0,0,0]}}"#).into_bytes()
    };
    let unnamed = br#"{"version":2,"quaternion":[1,0,0,0]}"#.to_vec();
    let nulled = br#"{"version":2,"device":null,"quaternion":[1,0,0,0]}"#.to_vec();
    let numbered = br#"{"version":2,"device":7,"quaternion":[1,0,0,0]}"#.to_vec();

    // Unnamed first: the name learnt next is a status, not an interruption.
    source.send_to(&unnamed, target).unwrap();
    let first = helper.next_status();
    assert_eq!(first["state"], "receiving");
    assert!(first["device"].is_null());
    assert_eq!(helper.next_line(), "P 0 0 0 1");
    source.send_to(&named("WH-1000XM5"), target).unwrap();
    assert_eq!(helper.next_status()["device"], "WH-1000XM5");
    assert_eq!(helper.next_line(), "P 0 0 0 1");

    // Every way a packet can go without the name: poses only.
    for _ in 0..3 {
        for packet in [&unnamed, &named("WH-1000XM5"), &nulled, &numbered] {
            source.send_to(packet, target).unwrap();
            assert_eq!(helper.next_line(), "P 0 0 0 1");
        }
    }

    // Another known name is another status.
    source.send_to(&named("WF-1000XM5"), target).unwrap();
    let other = helper.next_status();
    assert_eq!(other["state"], "receiving");
    assert_eq!(other["device"], "WF-1000XM5");
    assert_eq!(helper.next_line(), "P 0 0 0 1");

    // The name ends with the stream: what sends next may be another device.
    let stale = helper.next_status();
    assert_eq!(stale["state"], "stale");
    assert!(stale["device"].is_null());
    source.send_to(&unnamed, target).unwrap();
    let back = helper.next_status();
    assert_eq!(back["state"], "receiving");
    assert!(back["device"].is_null());
}

/// A pose that comes once the stream has been silent for the stale delay is
/// never printed as the next of the same stream: `stale` comes first, also
/// when the packet is received before the silence was noticed.
#[test]
fn a_pose_resuming_after_the_stale_delay_follows_a_stale_status() {
    let helper = Helper::spawn(0);
    let port = helper.wait_listening();
    let source = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let target = (Ipv4Addr::LOCALHOST, port);
    let front = br#"{"version":2,"device":"WH-1000XM5","quaternion":[1,0,0,0]}"#;
    let turned = br#"{"version":2,"device":"WH-1000XM5","quaternion":[2,0,0,2]}"#;
    // Several delays around the receive timeout's phase: the packet lands
    // before the helper's next look at the clock in some of them.
    for extra_ms in [2, 10, 30, 60, 95] {
        source.send_to(front, target).unwrap();
        loop {
            let line = helper.next_line();
            if line == "P 0 0 0 1" {
                break;
            }
            assert_eq!(&line[..2], "S ", "{line}");
        }
        std::thread::sleep(Duration::from_millis(2000 + extra_ms));
        source.send_to(turned, target).unwrap();
        let stale = helper.next_status();
        assert_eq!(stale["state"], "stale", "after 2 s + {extra_ms} ms");
        assert_eq!(helper.next_status()["state"], "receiving");
        assert_eq!(helper.next_line(), "P 0 0 0.70710677 0.70710677");
    }
}

#[test]
fn occupied_port_is_a_fatal_error_status() {
    let owner = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = owner.local_addr().unwrap().port();
    let mut helper = Helper::spawn(port);
    assert_eq!(helper.next_status()["state"], "starting");
    let error = helper.next_status();
    assert_eq!(error["state"], "error");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains(&port.to_string()),
        "{error}"
    );
    let status = helper.wait_exit();
    assert!(!status.success(), "{status:?}");
}

#[cfg(unix)]
#[test]
fn exits_cleanly_on_sigterm() {
    let mut helper = Helper::spawn(0);
    helper.wait_listening();
    let killed = Command::new("kill")
        .args(["-TERM", &helper.child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let status = helper.wait_exit();
    assert!(status.success(), "{status:?}");
}

/// Upper bound on exit after a shutdown request while the source is blocked:
/// the 1 s grace plus generous scheduling slack.
const BLOCKED_EXIT_BOUND: Duration = Duration::from_millis(2500);

/// Spawn the stalled source and wait until it is running.
fn spawn_stalled() -> Helper {
    let helper = Helper::spawn_with(&["--source", "stall"]);
    assert_eq!(helper.next_status()["state"], "starting");
    helper
}

#[test]
fn exits_on_stdin_eof_while_the_source_is_blocked() {
    let mut helper = spawn_stalled();
    let closed = Instant::now();
    drop(helper.stdin.take());
    let status = helper.wait_exit();
    let took = closed.elapsed();
    assert!(status.success(), "{status:?}");
    assert!(took < BLOCKED_EXIT_BOUND, "took {took:?}");
}

#[cfg(unix)]
#[test]
fn exits_on_sigterm_while_the_source_is_blocked() {
    let mut helper = spawn_stalled();
    let sent = Instant::now();
    let killed = Command::new("kill")
        .args(["-TERM", &helper.child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let status = helper.wait_exit();
    let took = sent.elapsed();
    assert!(status.success(), "{status:?}");
    assert!(took < BLOCKED_EXIT_BOUND, "took {took:?}");
}
