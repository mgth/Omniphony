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
/// The log level the tests read the helper's log at, whatever `RUST_LOG`
/// the test run inherits: some tests wait for an info line, or assert one.
const LOG_FILTER: &str = "info";

/// The helper, with a known log filter and, on Unix, the signals it
/// exits on at their default and unblocked, whatever the test runner was
/// started with (`nohup`, a background job, a supervisor's mask): what a
/// test sends them for does not depend on that.
fn helper_command() -> Command {
    let mut command = Command::new(BIN);
    command.env("RUST_LOG", LOG_FILTER);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: async-signal-safe calls only, between fork and exec;
        // both the dispositions and the mask are kept across the exec.
        unsafe {
            command.pre_exec(|| {
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                for signal in HANDLED_SIGNALS {
                    libc::signal(signal, libc::SIG_DFL);
                    libc::sigaddset(&mut set, signal);
                }
                libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
                Ok(())
            });
        }
    }
    command
}

/// The signals the helper exits on (Unix).
#[cfg(unix)]
const HANDLED_SIGNALS: [libc::c_int; 3] = [libc::SIGHUP, libc::SIGINT, libc::SIGTERM];

/// Run `read`, a blocking read of what a starting helper prints (or a
/// write it must take), on a thread of its own, and wait for it [`TIMEOUT`] at most: a helper that
/// stays alive without printing is then ended (which ends the read) and the
/// test fails, instead of waiting forever.
fn bounded<T: Send + 'static>(
    child: &mut Child,
    what: &str,
    read: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (tx, done) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(read());
    });
    match done.recv_timeout(TIMEOUT) {
        Ok(value) => value,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{what}: not done in time (or it failed)");
        }
    }
}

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
        let mut child = helper_command()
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
    let mut child = helper_command()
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
    let (port, stdout) = bounded(&mut child, "the waiting status", move || {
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
        (port, stdout)
    });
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
        let deadline = Instant::now() + TIMEOUT;
        loop {
            assert!(Instant::now() < deadline, "no front pose in time");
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

/// Where this build has no Bluetooth source (another platform, or no `nx`
/// feature), asking for it is a fatal error status with its reason, not a
/// panic and not a helper that waits for nothing.
#[cfg(not(all(any(target_os = "linux", windows, target_os = "macos"), feature = "nx")))]
#[test]
fn the_bluetooth_source_where_there_is_none_is_a_fatal_error_status() {
    let mut helper = Helper::spawn_with(&["--source", "nx"]);
    assert_eq!(helper.next_status()["state"], "starting");
    let error = helper.next_status();
    assert_eq!(error["state"], "error");
    let message = error["message"].as_str().unwrap();
    let expected = if cfg!(any(target_os = "linux", windows, target_os = "macos")) {
        "built without the `nx` feature"
    } else {
        "Bluetooth source not available on this platform in this build"
    };
    assert!(message.contains(expected), "{error}");
    let status = helper.wait_exit();
    assert!(!status.success(), "{status:?}");
}

/// The Bluetooth source of Windows and macOS: where there is no radio (a CI
/// runner, Wine) it ends with a fatal error status, not a panic nor a helper
/// that waits for nothing; where it can scan, it does, and the end of stdin
/// ends it within the shutdown bound. (Windows runners have no radio: only
/// the first half runs there. A macOS runner may report one it cannot use,
/// and scan for nothing.)
#[cfg(all(any(windows, target_os = "macos"), feature = "nx"))]
#[test]
fn the_bluetooth_source_fails_cleanly_or_scans_until_stdin_ends() {
    let mut helper = Helper::spawn_with(&["--source", "nx"]);
    assert_eq!(helper.next_status()["state"], "starting");
    let next = helper.next_status();
    match next["state"].as_str() {
        Some("error") => {
            // The Bluetooth source's own error (no radio, no adapter), not
            // a build without it.
            let message = next["message"].as_str().unwrap_or_default();
            assert!(!message.is_empty(), "{next}");
            assert!(
                !message.contains("without the `nx` feature")
                    && !message.contains("not available on this platform"),
                "{next}"
            );
            let status = helper.wait_exit();
            assert!(!status.success(), "{status:?}");
        }
        Some("scanning") => {
            let closed = Instant::now();
            drop(helper.stdin.take());
            let status = helper.wait_exit();
            let took = closed.elapsed();
            assert!(status.success(), "{status:?}");
            assert!(took < BLOCKED_EXIT_BOUND, "took {took:?}");
        }
        _ => panic!("neither an error nor a scan: {next}"),
    }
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

/// What a supervisor's pipes can do to the helper that the plain ones above
/// do not: they may be nonblocking (the flag is the open file's, shared with
/// the child), and standard output may be something that refuses writes.
#[cfg(target_os = "linux")]
mod pipes {
    use super::*;
    use std::fs::File;
    use std::io::{Read as _, Write as _};
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};

    /// A pipe, `(read end, write end)`.
    fn pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [0; 2];
        // SAFETY: `pipe2` fills the two descriptors, owned from here.
        unsafe {
            assert_eq!(libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC), 0);
            (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
        }
    }

    fn set_nonblocking(fd: &OwnedFd) {
        // SAFETY: flags of a descriptor this test owns.
        unsafe {
            let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
            assert_eq!(
                libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK),
                0
            );
        }
    }

    fn sample(yaw_half_turns: f64) -> String {
        let half = yaw_half_turns * std::f64::consts::FRAC_PI_2;
        format!(
            r#"{{"version":2,"quaternion":[{},0,0,{}]}}"#,
            half.cos(),
            half.sin()
        )
    }

    /// Read lines from `stdout` until the `waiting` status ([`bounded`]),
    /// and return the port it names, and `stdout` to read on.
    fn listening_port(child: &mut Child, stdout: BufReader<File>) -> (u16, BufReader<File>) {
        bounded(child, "the waiting status", move || {
            let mut stdout = stdout;
            loop {
                let mut line = String::new();
                assert_ne!(stdout.read_line(&mut line).unwrap(), 0, "stdout ended");
                if line.contains("\"waiting\"") {
                    let json: serde_json::Value = serde_json::from_str(&line[2..]).unwrap();
                    let message = json["message"].as_str().unwrap().to_owned();
                    let port = message.rsplit(':').next().unwrap().parse().unwrap();
                    return (port, stdout);
                }
            }
        })
    }

    fn still_running(child: &mut Child, during: Duration) {
        let end = Instant::now() + during;
        while Instant::now() < end {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("the helper exited ({status:?})");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn exit_of(child: &mut Child) -> ExitStatus {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                panic!("the helper did not exit in time");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// An empty nonblocking stdin whose writer is alive is not an end: the
    /// helper keeps running, and still exits when the writer goes.
    #[test]
    fn an_idle_nonblocking_stdin_is_watched_until_it_closes() {
        let (stdin, keep) = pipe();
        set_nonblocking(&stdin);
        let mut child = helper_command()
            .args(["run", "--output", "stdio", "--source", "sony"])
            .args(["--sony-port", "0"])
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn helper");
        let stdout = BufReader::new(File::from(OwnedFd::from(child.stdout.take().unwrap())));
        let (_, _stdout) = listening_port(&mut child, stdout);
        still_running(&mut child, Duration::from_millis(600));
        // Bytes sent are ignored, not taken for an end either.
        File::from(keep.try_clone().unwrap())
            .write_all(b"ignored\n")
            .unwrap();
        still_running(&mut child, Duration::from_millis(300));
        drop(keep);
        let status = exit_of(&mut child);
        assert!(status.success(), "{status:?}");
    }

    /// A reader that pauses on a nonblocking stdout fills the pipe: the
    /// helper waits, keeps the newest lines, and goes on whole lines later
    /// (a write the pipe took part of is finished, not started over).
    #[test]
    fn a_paused_reader_of_a_nonblocking_stdout_is_waited_for() {
        let (read, write) = pipe();
        set_nonblocking(&write);
        // SAFETY: shrinks the pipe this test owns (to one page), so that a
        // few hundred lines fill it.
        unsafe { libc::fcntl(write.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) };
        let mut child = helper_command()
            .args(["run", "--output", "stdio", "--source", "sony"])
            .args(["--sony-port", "0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::from(write))
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn helper");
        let _stdin = child.stdin.take();
        let (port, stdout) = listening_port(&mut child, BufReader::new(File::from(read)));
        let feed = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let target = (Ipv4Addr::LOCALHOST, port);

        // The reader pauses: far more lines than the pipe holds.
        for n in 0..3000 {
            feed.send_to(sample(f64::from(n % 7) / 10.0).as_bytes(), target)
                .unwrap();
            if n % 100 == 0 {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        still_running(&mut child, Duration::from_millis(400));

        // It reads again: whole lines only, and the stream goes on, up to a
        // pose sent after the pause.
        let marker = "P 0 0 1 0";
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let deadline = Instant::now() + TIMEOUT;
        let mut seen = 0;
        loop {
            // Checked for every line: a stream of lines that never brings
            // the marker must fail too.
            assert!(Instant::now() < deadline, "no marker after the pause");
            feed.send_to(br#"{"version":2,"quaternion":[0,0,0,1]}"#, target)
                .unwrap();
            let Ok(line) = lines.recv_timeout(Duration::from_millis(50)) else {
                continue;
            };
            seen += 1;
            match line.split_at(2) {
                ("P ", rest) => {
                    let values: Vec<f32> = rest
                        .split(' ')
                        .map(|v| v.parse().unwrap_or_else(|_| panic!("torn line {line:?}")))
                        .collect();
                    assert_eq!(values.len(), 4, "torn line {line:?}");
                }
                ("S ", json) => {
                    serde_json::from_str::<serde_json::Value>(json)
                        .unwrap_or_else(|_| panic!("torn line {line:?}"));
                }
                _ => panic!("torn line {line:?}"),
            }
            if line == marker {
                break;
            }
        }
        assert!(seen > 10, "only {seen} lines survived the pause");
        still_running(&mut child, Duration::from_millis(100));
    }

    /// A stdout that refuses every write is no reader that left: the
    /// helper fails, it does not report an orderly end.
    #[test]
    fn a_stdout_that_cannot_be_written_is_a_failure() {
        let full = File::options().write(true).open("/dev/full").unwrap();
        let mut child = helper_command()
            .args(["run", "--output", "stdio", "--source", "sony"])
            .args(["--sony-port", "0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::from(full))
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn helper");
        let _stdin = child.stdin.take();
        let status = exit_of(&mut child);
        assert!(!status.success(), "{status:?}");
        let mut log = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut log)
            .unwrap();
        assert!(log.contains("cannot write to stdout"), "{log}");

        // Also when a shutdown was already asked for (stdin at its end
        // from the start): the failure of the last writes still decides.
        for _ in 0..20 {
            let full = File::options().write(true).open("/dev/full").unwrap();
            let mut child = helper_command()
                .args(["run", "--output", "stdio", "--source", "sony"])
                .args(["--sony-port", "0"])
                .stdin(Stdio::null())
                .stdout(Stdio::from(full))
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn helper");
            let status = exit_of(&mut child);
            assert!(!status.success(), "{status:?}");
        }
    }

    /// Ends the process when the test does, however it ends.
    struct Killed(Child);

    impl Drop for Killed {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// `--output osc` with the helper's log on a pipe: the port it listens
    /// on, read from the log.
    fn osc_helper(stdin: Stdio, target: &str, max_hz: &str) -> (Killed, u16) {
        osc_helper_from(helper_command(), stdin, target, max_hz)
    }

    /// [`osc_helper`], from a prepared `command`.
    fn osc_helper_from(
        mut command: Command,
        stdin: Stdio,
        target: &str,
        max_hz: &str,
    ) -> (Killed, u16) {
        let child = command
            .args(["run", "--output", "osc", "--source", "sony"])
            .args(["--sony-port", "0", "--osc-address", "/pose"])
            .args(["--osc-target", target, "--max-hz", max_hz])
            .stdin(stdin)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn helper");
        let mut child = Killed(child);
        let log = BufReader::new(child.0.stderr.take().unwrap());
        // Read on a thread of its own, which keeps draining the log after,
        // so the helper never waits on it; the wait for the port is bounded.
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in log.lines() {
                let Ok(line) = line else { break };
                let _ = tx.send(line);
            }
        });
        let deadline = Instant::now() + TIMEOUT;
        let port = loop {
            let wait = deadline.saturating_duration_since(Instant::now());
            let line = lines
                .recv_timeout(wait)
                .expect("the helper never said where it listens");
            if let Some(port) = listening_in(&line) {
                break port;
            }
        };
        (child, port)
    }

    /// The port in the helper's "listening ... on 127.0.0.1:PORT" log line.
    fn listening_in(line: &str) -> Option<u16> {
        let rest = line.split("JSON on 127.0.0.1:").nth(1)?;
        rest.trim_end_matches(|c: char| !c.is_ascii_digit())
            .split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()
    }

    /// The next OSC quaternion `(x, y, z, w)` the receiver gets.
    fn next_pose(receiver: &UdpSocket) -> Option<[f32; 4]> {
        let mut buf = [0_u8; 256];
        let (len, _) = receiver.recv_from(&mut buf).ok()?;
        // `/pose\0\0\0,ffff\0\0\0` then four big-endian floats.
        let floats = &buf[len - 16..len];
        let mut pose = [0.0; 4];
        for (value, bytes) in pose.iter_mut().zip(floats.chunks(4)) {
            *value = f32::from_be_bytes(bytes.try_into().unwrap());
        }
        Some(pose)
    }

    fn receiver() -> (UdpSocket, String) {
        let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let target = receiver.local_addr().unwrap().to_string();
        (receiver, target)
    }

    /// Send `json` until a pose comes back, and return the last one of the
    /// burst.
    fn pose_for(feed: &UdpSocket, port: u16, receiver: &UdpSocket, json: &str) -> [f32; 4] {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            feed.send_to(json.as_bytes(), (Ipv4Addr::LOCALHOST, port))
                .unwrap();
            if let Some(mut pose) = next_pose(receiver) {
                // The rest of the burst, within the same deadline: a helper
                // that never stops sending fails the test.
                while let Some(later) = next_pose(receiver) {
                    assert!(Instant::now() < deadline, "the poses never stopped");
                    pose = later;
                }
                return pose;
            }
            assert!(Instant::now() < deadline, "no OSC pose in time");
        }
    }

    /// The slowest rate cap the helper accepts (an interval the clock
    /// cannot add to a time) sends the first pose and then keeps running,
    /// holding the next ones back.
    #[test]
    fn the_slowest_accepted_rate_cap_keeps_running() {
        let (receiver, target) = receiver();
        let (mut child, port) = osc_helper(Stdio::piped(), &target, "1e-19");
        let _stdin = child.0.stdin.take();
        let feed = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        pose_for(&feed, port, &receiver, &sample(0.0));
        for _ in 0..5 {
            feed.send_to(sample(1.0).as_bytes(), (Ipv4Addr::LOCALHOST, port))
                .unwrap();
            std::thread::sleep(Duration::from_millis(50));
        }
        still_running(&mut child.0, Duration::from_millis(700));
        assert_eq!(next_pose(&receiver), None, "sent inside the interval");
    }

    /// Only the newline counts on the recenter input: megabytes without
    /// one, and bytes that are no text, neither grow the helper's memory
    /// line nor end the reader, and Enter still recenters after them.
    #[test]
    fn enter_recenters_after_any_bytes_on_stdin() {
        let (receiver, target) = receiver();
        let (mut child, port) = osc_helper(Stdio::piped(), &target, "1000");
        let mut stdin = child.0.stdin.take().unwrap();
        let feed = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let turned = sample(1.0); // 90 degrees of yaw
        let before = pose_for(&feed, port, &receiver, &turned);
        assert!(before[2].abs() > 0.7, "{before:?}");

        // No newline: nothing recenters, whatever the bytes and their length.
        // Written within the deadline: a helper that stops reading fails.
        let mut stdin = bounded(&mut child.0, "the 2 MiB write to stdin", move || {
            stdin.write_all(&vec![b'x'; 2 << 20]).unwrap();
            stdin.write_all(b"\xff\xfe\xc3").unwrap();
            stdin.flush().unwrap();
            stdin
        });
        std::thread::sleep(Duration::from_millis(200));
        let same = pose_for(&feed, port, &receiver, &turned);
        assert!(same[2].abs() > 0.7, "recentered without Enter: {same:?}");

        let _stdin = bounded(&mut child.0, "Enter on stdin", move || {
            stdin.write_all(b"\n").unwrap();
            stdin.flush().unwrap();
            stdin
        });
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let pose = pose_for(&feed, port, &receiver, &turned);
            if pose[2].abs() < 1e-3 && pose[3].abs() > 0.999 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "Enter did not recenter: {pose:?}"
            );
        }
    }

    /// The receive loop wakes for a pose the rate cap holds back: the last
    /// sample of a burst reaches the receiver when its interval is over,
    /// with no other sample to bring it.
    #[test]
    fn the_last_pose_of_a_burst_is_sent_without_another_sample() {
        let (receiver, target) = receiver();
        let (mut child, port) = osc_helper(Stdio::piped(), &target, "2");
        let _stdin = child.0.stdin.take();
        let feed = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let to = (Ipv4Addr::LOCALHOST, port);
        feed.send_to(sample(0.0).as_bytes(), to).unwrap();
        let deadline = Instant::now() + TIMEOUT;
        let first = loop {
            if let Some(pose) = next_pose(&receiver) {
                break pose;
            }
            assert!(Instant::now() < deadline, "no first pose");
        };
        assert!(first[2].abs() < 1e-3, "{first:?}");
        // Inside the half-second interval, then silence.
        feed.send_to(sample(1.0).as_bytes(), to).unwrap();
        let deadline = Instant::now() + TIMEOUT;
        let held = loop {
            if let Some(pose) = next_pose(&receiver) {
                break pose;
            }
            assert!(Instant::now() < deadline, "the held pose never came");
        };
        assert!(held[2].abs() > 0.7, "{held:?}");
        // Once.
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!(next_pose(&receiver), None);
    }

    /// Started with `&` from a job-controlling shell, the helper is in the
    /// background of the terminal its stdin is: it must keep tracking, not
    /// be stopped by its own read of that terminal.
    #[test]
    fn a_background_job_of_a_shell_keeps_tracking() {
        use std::os::unix::process::CommandExt as _;
        let (mut master, slave) = {
            let (mut master, mut slave) = (0, 0);
            // SAFETY: `openpty` fills the two descriptors, owned from here.
            unsafe {
                let opened = libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                );
                assert_eq!(opened, 0);
                (
                    File::from(OwnedFd::from_raw_fd(master)),
                    OwnedFd::from_raw_fd(slave),
                )
            }
        };
        let (receiver, target) = receiver();
        // The paths are arguments, not part of the script: any byte in them
        // (a quote) stays data.
        let script = "set -m; \"$1\" run --output osc --source sony --sony-port 0 \
             --osc-address /pose --osc-target \"$2\" --max-hz 1000 & \
             echo \"helper pid $!\"; wait";
        let terminal = || Stdio::from(slave.try_clone().unwrap());
        let mut shell = Command::new("sh");
        shell
            .env("RUST_LOG", LOG_FILTER)
            .args(["-c", script, "sh", BIN, &target])
            .stdin(terminal())
            .stdout(terminal())
            .stderr(terminal());
        // SAFETY: async-signal-safe calls only, between fork and exec: a
        // session of its own, whose controlling terminal is the pty.
        unsafe {
            shell.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let shell = shell.spawn().expect("spawn sh");
        drop(slave);

        // What the terminal shows: the helper's pid, then its log.
        let (tx, shown) = channel();
        std::thread::spawn(move || {
            let mut buf = [0_u8; 1024];
            let mut text = String::new();
            while let Ok(read) = master.read(&mut buf) {
                if read == 0 {
                    break;
                }
                text.push_str(&String::from_utf8_lossy(&buf[..read]));
                while let Some(end) = text.find('\n') {
                    let line: String = text.drain(..=end).collect();
                    if tx.send(line).is_err() {
                        return;
                    }
                }
            }
        });
        // The shell and the helper are ended with the test, however it ends
        // (before the helper's pid is known included): every process of the
        // session the shell leads.
        let mut shell = Killed(shell);
        // Declared after the shell, so dropped first: the scan runs while
        // the shell is not reaped yet, and its pid cannot be reused.
        let _session = KillSession(shell.0.id() as i32);
        // Shell and helper write to the terminal independently: the pid and
        // the listening line come in either order.
        let (mut pid, mut port) = (None, None);
        let deadline = Instant::now() + TIMEOUT;
        while pid.is_none() || port.is_none() {
            let wait = deadline.saturating_duration_since(Instant::now());
            let line = shown
                .recv_timeout(wait)
                .expect("the helper's pid and where it listens, in time");
            if let Some(found) = line.trim().strip_prefix("helper pid ") {
                pid = found.parse::<i32>().ok();
            }
            port = port.or(listening_in(&line));
        }
        let (pid, port) = (pid.unwrap(), port.unwrap());

        let feed = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let pose = pose_for(&feed, port, &receiver, &sample(1.0));
        assert!(pose[2].abs() > 0.7, "{pose:?}");
        // Still tracking a while later, and not stopped.
        std::thread::sleep(Duration::from_millis(700));
        pose_for(&feed, port, &receiver, &sample(0.0));
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let state = stat.rsplit(')').next().unwrap().trim_start();
        assert!(!state.starts_with('T'), "the helper is stopped: {stat}");
        let _ = shell.0.kill();
    }

    /// A signal the helper was started with ignored (`nohup` ignores
    /// SIGHUP, a shell's background job SIGINT) stays ignored: the helper
    /// keeps tracking through it. Not ignored, each still ends it, in
    /// order.
    #[test]
    fn signals_started_ignored_stay_ignored() {
        use std::os::unix::process::CommandExt as _;
        for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
            let (ignoring, target) = receiver();
            let mut command = helper_command();
            // SAFETY: only `signal` between fork and exec (async-signal-
            // safe); the "ignore" disposition is kept across the exec.
            unsafe {
                command.pre_exec(move || {
                    libc::signal(signal, libc::SIG_IGN);
                    Ok(())
                });
            }
            let (mut child, port) = osc_helper_from(command, Stdio::piped(), &target, "1000");
            let pid = child.0.id() as i32;
            // SAFETY: signals the helper this test started.
            unsafe { libc::kill(pid, signal) };
            still_running(&mut child.0, Duration::from_millis(400));
            let feed = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            pose_for(&feed, port, &ignoring, &sample(0.0));

            // Started with the default disposition (whatever the test runner
            // has: `helper_command`), the same signal ends it, also when it
            // was started blocked (a supervisor's mask).
            for blocked in [false, true] {
                let (default, target) = receiver();
                let mut command = helper_command();
                if blocked {
                    // SAFETY: as above.
                    unsafe {
                        command.pre_exec(move || {
                            let mut set: libc::sigset_t = std::mem::zeroed();
                            libc::sigemptyset(&mut set);
                            libc::sigaddset(&mut set, signal);
                            libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
                            Ok(())
                        });
                    }
                }
                let (mut child, port) = osc_helper_from(command, Stdio::piped(), &target, "1000");
                pose_for(&feed, port, &default, &sample(0.0));
                // SAFETY: signals the helper this test started.
                unsafe { libc::kill(child.0.id() as i32, signal) };
                let status = exit_of(&mut child.0);
                assert!(
                    status.success(),
                    "signal {signal}, blocked {blocked}: {status:?}"
                );
            }
        }
    }

    /// Kills, when dropped, every process of the session `0` leads.
    struct KillSession(i32);

    impl Drop for KillSession {
        fn drop(&mut self) {
            let Ok(entries) = std::fs::read_dir("/proc") else {
                return;
            };
            for entry in entries.flatten() {
                let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|n| n.parse::<i32>().ok())
                else {
                    continue;
                };
                let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                    continue;
                };
                // After the `(comm)`: state, ppid, pgrp, session.
                let session = stat
                    .rsplit(')')
                    .next()
                    .and_then(|rest| rest.split_whitespace().nth(3))
                    .and_then(|field| field.parse::<i32>().ok());
                if session == Some(self.0) {
                    // SAFETY: ends a process of the session this test made.
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
            }
        }
    }
}
