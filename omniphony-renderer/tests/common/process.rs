//! Running `orender` within a time limit, for the tests that render with it.

use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// Far above what the 2.5 s demo takes even in a debug build.
const EXIT_DEADLINE: Duration = Duration::from_secs(60);

/// Run `command` to its end, or fail if it has none. Returns what it wrote to
/// its two outputs, which are kept in `log`.
pub fn run(command: &mut Command, log: &Path) -> (ExitStatus, String) {
    let out = std::fs::File::create(log).expect("a log file");
    let mut child = command
        .stdin(Stdio::null())
        .stdout(out.try_clone().expect("a second handle"))
        .stderr(out)
        .spawn()
        .expect("spawn orender");
    let written = || {
        let bytes = std::fs::read(log).unwrap_or_default();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().expect("wait on orender") {
            return (status, written());
        }
        if started.elapsed() > EXIT_DEADLINE {
            let _ = child.kill();
            let _ = child.wait();
            panic!("still running {EXIT_DEADLINE:?} after start\n{}", written());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
