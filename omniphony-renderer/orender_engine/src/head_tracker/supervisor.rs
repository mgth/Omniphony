//! Runs the `omniphony-tracker` helper for the engines that want it.
//!
//! One supervisor thread owns the child process: it starts the helper the
//! active engine asks for ([`HelperSpec`]), restarts it when the spec
//! changes, retries with a capped backoff when it is missing or exits, and
//! stops it when no engine wants it any more. The helper is started as
//!
//! ```text
//! omniphony-tracker run --source <nx|sony> --output stdio [--sony-port N]
//! ```
//!
//! and its stdin is a pipe the engine keeps open and never writes to: the
//! helper exits on EOF there, so it dies with the engine's process however
//! that ends. Stopping it closes stdin, waits [`SupervisorConfig::stop_grace`],
//! then kills it; the child is always waited for (reaped).
//!
//! Threads, none of them on the audio path and none of them real-time:
//!
//! - the supervisor (`head-tracker`), asleep on a condition variable except
//!   when an engine changes what it wants, a retry falls due or the helper
//!   exits; started only when a helper is first wanted;
//! - a stdout reader per helper (`head-tracker-read`), blocked on the pipe
//!   between lines, which feeds poses to the active engine's live params;
//! - a stderr reader per helper (`head-tracker-log`), which logs what the
//!   helper says, rate-bounded.
//!
//! They run at normal priority, deliberately not in the idle class of
//! `renderer::background_pool`: a pose reader starved by any busy normal
//! thread (a build, a BRIR load spilling over) would make the head lag,
//! which is audible, while what they do between lines costs nothing.
//!
//! Several engines can be attached at once (a player building the next
//! engine before dropping the previous one): the last one attached is the
//! active one, whose spec runs and which gets the poses and the status.
//! With [`SupervisorConfig::linger`], a helper outlives the last engine by
//! that long, so the next one takes it over without a reconnection.

use super::protocol::{self, HelperLine};
use renderer::binaural::{HeadTrackerStatus, HeadTracking, HeadTrackingSource, HelperState};
use renderer::live_params::RendererControl;
use std::io::{BufRead, BufReader, Read};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Publishes the live head pose to the OSC clients (`/state/head_pose`),
/// throttled by the callee. Called after every helper pose.
pub type PosePublisher = Arc<dyn Fn(&RendererControl) + Send + Sync>;

/// Which helper to run: the head-tracking options it depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperSpec {
    /// A helper source (never [`HeadTrackingSource::Osc`]).
    pub source: HeadTrackingSource,
    /// The Sony app's port; 0 for the other sources, so changing it does
    /// not restart a helper that does not use it.
    pub sony_port: u16,
    pub helper_path: Option<String>,
}

impl HelperSpec {
    /// The spec the options call for, `None` for the OSC source.
    pub fn from_tracking(tracking: &HeadTracking) -> Option<Self> {
        tracking.source.uses_helper().then(|| Self {
            source: tracking.source,
            sony_port: Self::port_for(tracking),
            helper_path: tracking.helper_path.clone(),
        })
    }

    /// Whether `tracking` calls for this very spec (no allocation).
    pub fn matches(&self, tracking: &HeadTracking) -> bool {
        self.source == tracking.source
            && self.sony_port == Self::port_for(tracking)
            && self.helper_path == tracking.helper_path
    }

    fn port_for(tracking: &HeadTracking) -> u16 {
        if tracking.source == HeadTrackingSource::Sony {
            tracking.sony_port
        } else {
            0
        }
    }

    /// The helper's command-line arguments.
    pub fn args(&self) -> Vec<String> {
        let mut args: Vec<String> = ["run", "--source", self.source.as_str(), "--output", "stdio"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        if self.source == HeadTrackingSource::Sony {
            args.push("--sony-port".into());
            args.push(self.sony_port.to_string());
        }
        args
    }
}

/// Timing of a [`Supervisor`].
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    /// How long a running helper outlives the last engine detaching.
    pub linger: Duration,
    /// First retry delay after the helper is missing, fails to start or
    /// exits; doubled at each failure up to `backoff_max`.
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    /// How long a stopped helper has to exit on its stdin's EOF before it
    /// is killed.
    pub stop_grace: Duration,
    /// A helper that ran this long before exiting resets the backoff.
    pub healthy_run: Duration,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            linger: Duration::ZERO,
            backoff_min: Duration::from_secs(2),
            backoff_max: Duration::from_secs(15),
            stop_grace: Duration::from_millis(500),
            healthy_run: Duration::from_secs(30),
        }
    }
}

struct Sink {
    id: u64,
    control: Arc<RendererControl>,
    spec: Option<HelperSpec>,
    publisher: Option<PosePublisher>,
}

#[derive(Default)]
struct State {
    /// Attached engines; the last one is active.
    sinks: Vec<Sink>,
    next_id: u64,
    shutdown: bool,
    thread_started: bool,
    /// Bumped at every start and stop: a reader of an older helper drops
    /// what it reads.
    generation: u64,
    /// The current helper's stdout reached EOF (it exited, or closed it).
    child_gone: bool,
    /// Last published status, handed to an engine that becomes active.
    status: HeadTrackerStatus,
    /// Diagnostics (and tests): helpers started and reaped, the running pid.
    spawned: u64,
    reaped: u64,
    pid: Option<u32>,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Publish `status` to the active engine (and remember it). Called with the
/// state locked; the engine side is an `ArcSwap` store, which takes no lock.
fn publish_locked(state: &mut State, status: HeadTrackerStatus) {
    if status.state != state.status.state {
        match &status.message {
            Some(message) => log::info!("head tracker: {} ({message})", status.state.as_str()),
            None => log::info!("head tracker: {}", status.state.as_str()),
        }
    }
    if let Some(sink) = state.sinks.last() {
        sink.control.set_head_tracker_status(status.clone());
    }
    state.status = status;
}

/// See the module docs.
pub struct Supervisor {
    shared: Arc<Shared>,
    config: SupervisorConfig,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Supervisor {
    /// A supervisor with no engine attached and no thread yet.
    pub fn new(config: SupervisorConfig) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State::default()),
                wake: Condvar::new(),
            }),
            config,
            thread: Mutex::new(None),
        }
    }

    /// Attach an engine wanting `spec`; it becomes the active one. Returns
    /// its id. The spec comes with the attach so that a helper lingering
    /// from the previous engine is never stopped in between.
    pub fn attach(
        &self,
        control: Arc<RendererControl>,
        publisher: Option<PosePublisher>,
        spec: Option<HelperSpec>,
    ) -> u64 {
        let (id, start_thread) = {
            let mut state = self.shared.lock();
            state.next_id += 1;
            let id = state.next_id;
            // The previous active engine gets no more poses: say so there.
            if let Some(previous) = state.sinks.last() {
                previous
                    .control
                    .set_head_tracker_status(HeadTrackerStatus::default());
            }
            control.set_head_tracker_status(state.status.clone());
            let wanted = spec.is_some();
            state.sinks.push(Sink {
                id,
                control,
                spec,
                publisher,
            });
            self.shared.wake.notify_all();
            (id, Self::claim_thread(&mut state, wanted))
        };
        if start_thread {
            self.start_thread();
        }
        id
    }

    /// The helper engine `id` wants (`None`: none).
    pub fn request(&self, id: u64, spec: Option<HelperSpec>) {
        let start_thread = {
            let mut state = self.shared.lock();
            let wanted = spec.is_some();
            if let Some(sink) = state.sinks.iter_mut().find(|s| s.id == id) {
                sink.spec = spec;
            }
            self.shared.wake.notify_all();
            Self::claim_thread(&mut state, wanted)
        };
        if start_thread {
            self.start_thread();
        }
    }

    /// Whether the caller is to start the supervisor thread: a helper is
    /// wanted for the first time. Called with the state locked.
    fn claim_thread(state: &mut State, wanted: bool) -> bool {
        let start = wanted && !state.thread_started && !state.shutdown;
        if start {
            state.thread_started = true;
        }
        start
    }

    /// Where engine `id` publishes helper poses for its OSC clients.
    pub fn set_publisher(&self, id: u64, publisher: Option<PosePublisher>) {
        let mut state = self.shared.lock();
        if let Some(sink) = state.sinks.iter_mut().find(|s| s.id == id) {
            sink.publisher = publisher;
        }
    }

    /// Detach engine `id`. The engine before it becomes active again.
    pub fn detach(&self, id: u64) {
        let mut state = self.shared.lock();
        let was_active = state.sinks.last().is_some_and(|s| s.id == id);
        state.sinks.retain(|s| s.id != id);
        if was_active && let Some(active) = state.sinks.last() {
            active.control.set_head_tracker_status(state.status.clone());
        }
        self.shared.wake.notify_all();
    }

    /// Stop the helper (stdin closed, then killed after the grace period,
    /// always reaped) and the supervisor thread. Idempotent; also on drop.
    pub fn shutdown(&self) {
        {
            let mut state = self.shared.lock();
            state.shutdown = true;
            self.shared.wake.notify_all();
        }
        let handle = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    /// The running helper's process id.
    pub fn helper_pid(&self) -> Option<u32> {
        self.shared.lock().pid
    }

    /// `(started, reaped)` helper processes so far.
    pub fn helper_counts(&self) -> (u64, u64) {
        let state = self.shared.lock();
        (state.spawned, state.reaped)
    }

    /// The last status published.
    pub fn status(&self) -> HeadTrackerStatus {
        self.shared.lock().status.clone()
    }

    fn start_thread(&self) {
        let shared = Arc::clone(&self.shared);
        let config = self.config.clone();
        match std::thread::Builder::new()
            .name("head-tracker".into())
            .spawn(move || run(shared, config))
        {
            Ok(handle) => {
                *self.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
            }
            Err(e) => {
                let mut state = self.shared.lock();
                state.thread_started = false;
                publish_locked(
                    &mut state,
                    HeadTrackerStatus::engine(
                        HelperState::Error,
                        Some(format!("could not start the head-tracker thread: {e}")),
                    ),
                );
            }
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A helper process the supervisor started.
struct Running {
    child: Child,
    /// Held open, never written: the helper exits on its EOF.
    stdin: Option<ChildStdin>,
    spec: HelperSpec,
    started: Instant,
}

/// The supervisor thread's loop (see the module docs).
fn run(shared: Arc<Shared>, config: SupervisorConfig) {
    let mut running: Option<Running> = None;
    let mut retry_at: Option<Instant> = None;
    let mut backoff = config.backoff_min;
    // The spec that last failed to start or exited: a different one is
    // tried at once, the same one after the backoff.
    let mut failed: Option<HelperSpec> = None;
    let mut idle_since: Option<Instant> = None;
    loop {
        let now = Instant::now();
        let mut state = shared.lock();
        if state.shutdown {
            state.generation += 1;
            drop(state);
            if let Some(helper) = running.take() {
                stop(&shared, helper, &config);
            }
            let mut state = shared.lock();
            publish_locked(&mut state, HeadTrackerStatus::default());
            return;
        }

        // The helper exited (or closed its stdout) by itself.
        if state.child_gone && running.is_some() {
            state.child_gone = false;
            state.generation += 1;
            drop(state);
            let helper = running.take().expect("checked above");
            let ran = helper.started.elapsed();
            let spec = helper.spec.clone();
            let exit = stop(&shared, helper, &config);
            if ran >= config.healthy_run {
                backoff = config.backoff_min;
            }
            let mut state = shared.lock();
            publish_locked(
                &mut state,
                HeadTrackerStatus::engine(
                    HelperState::Error,
                    Some(format!(
                        "the tracker helper exited ({exit}); restarting in {} s",
                        backoff.as_secs_f32().ceil()
                    )),
                ),
            );
            failed = Some(spec);
            retry_at = Some(Instant::now() + backoff);
            backoff = (backoff * 2).min(config.backoff_max);
            continue;
        }

        // What should run: the active engine's spec, or the running one
        // while it lingers after the last engine left.
        let target = match state.sinks.last() {
            Some(sink) => {
                idle_since = None;
                sink.spec.clone()
            }
            None => {
                let since = *idle_since.get_or_insert(now);
                if now.duration_since(since) < config.linger {
                    running.as_ref().map(|r| r.spec.clone())
                } else {
                    None
                }
            }
        };

        if let Some(helper) = running.take_if(|r| Some(&r.spec) != target.as_ref()) {
            // Another spec, or none: stop this one first.
            state.generation += 1;
            drop(state);
            stop(&shared, helper, &config);
            continue;
        }

        match &target {
            None => {
                // Nothing wanted: forget the retries, say the helper is off.
                retry_at = None;
                failed = None;
                backoff = config.backoff_min;
                if state.status != HeadTrackerStatus::default() {
                    publish_locked(&mut state, HeadTrackerStatus::default());
                }
            }
            Some(spec) if running.is_none() => {
                if failed.as_ref() != Some(spec) {
                    retry_at = None;
                    backoff = config.backoff_min;
                }
                if retry_at.is_none_or(|at| now >= at) {
                    state.generation += 1;
                    state.child_gone = false;
                    let generation = state.generation;
                    drop(state);
                    match start(&shared, spec, generation) {
                        Ok(helper) => {
                            running = Some(helper);
                            retry_at = None;
                            failed = None;
                        }
                        Err(status) => {
                            let mut state = shared.lock();
                            publish_locked(&mut state, status);
                            failed = Some(spec.clone());
                            retry_at = Some(Instant::now() + backoff);
                            backoff = (backoff * 2).min(config.backoff_max);
                        }
                    }
                    continue;
                }
            }
            Some(_) => {}
        }

        // Asleep until an engine changes its mind, the helper exits, a
        // retry falls due or the linger runs out.
        let retry_due = retry_at.filter(|_| target.is_some() && running.is_none());
        let linger_end = idle_since
            .filter(|_| running.is_some())
            .map(|since| since + config.linger);
        let deadline = match (retry_due, linger_end) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        match deadline {
            Some(deadline) => {
                let wait = deadline.saturating_duration_since(Instant::now());
                drop(shared.wake.wait_timeout(state, wait));
            }
            None => {
                drop(shared.wake.wait(state));
            }
        }
    }
}

/// Start the helper `spec` names; the error is the status to publish.
fn start(
    shared: &Arc<Shared>,
    spec: &HelperSpec,
    generation: u64,
) -> Result<Running, HeadTrackerStatus> {
    let path = super::resolve::resolve(spec.helper_path.as_deref())
        .map_err(|message| HeadTrackerStatus::engine(HelperState::Missing, Some(message)))?;
    let mut command = Command::new(&path);
    command
        .args(spec.args())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let fail = |what: String| HeadTrackerStatus::engine(HelperState::Error, Some(what));
    let mut child = command
        .spawn()
        .map_err(|e| fail(format!("could not start {}: {e}", path.display())))?;
    let stdin = child.stdin.take();
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(fail("the helper's pipes could not be opened".into()));
    };
    {
        // `starting` once it runs, so a missing helper retried in a loop
        // stays `missing` instead of blinking (and logging) at each try.
        let mut state = shared.lock();
        state.spawned += 1;
        state.pid = Some(child.id());
        publish_locked(
            &mut state,
            HeadTrackerStatus::engine(HelperState::Starting, None),
        );
    }
    let reader = {
        let shared = Arc::clone(shared);
        std::thread::Builder::new()
            .name("head-tracker-read".into())
            .spawn(move || read_stdout(shared, generation, stdout))
    };
    let logger = std::thread::Builder::new()
        .name("head-tracker-log".into())
        .spawn(move || log_stderr(stderr));
    let helper = Running {
        child,
        stdin,
        spec: spec.clone(),
        started: Instant::now(),
    };
    if let Err(e) = reader.as_ref().and(logger.as_ref()) {
        let message = format!("could not start the helper's reader: {e}");
        stop(shared, helper, &SupervisorConfig::default());
        return Err(fail(message));
    }
    log::info!(
        "head tracker: started {} {}",
        path.display(),
        spec.args().join(" ")
    );
    Ok(helper)
}

/// Stop a helper: close its stdin, give it `stop_grace` to exit, kill it
/// otherwise, and reap it. Returns how it ended, for the log and status.
fn stop(shared: &Arc<Shared>, mut helper: Running, config: &SupervisorConfig) -> String {
    drop(helper.stdin.take());
    let deadline = Instant::now() + config.stop_grace;
    let status = loop {
        match helper.child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = helper.child.kill();
                break helper.child.wait().ok();
            }
        }
    };
    {
        let mut state = shared.lock();
        state.reaped += 1;
        state.pid = None;
    }
    let exit = match status {
        Some(status) => status.to_string(),
        None => "status unknown".to_string(),
    };
    log::debug!("head tracker: helper stopped ({exit})");
    exit
}

/// Longest stdout/stderr line kept; a longer one is skipped whole.
const MAX_LINE_BYTES: usize = 4096;

/// Read one `\n`-terminated line into `line`, at most `max` bytes: a longer
/// one is consumed and left empty. `Ok(false)` at EOF.
fn read_line_bounded(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<bool> {
    line.clear();
    let mut overlong = false;
    let mut read_any = false;
    loop {
        let buf = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok(read_any);
        }
        read_any = true;
        let (chunk, done) = match buf.iter().position(|&b| b == b'\n') {
            Some(end) => (&buf[..=end], true),
            None => (buf, false),
        };
        if !overlong {
            if line.len() + chunk.len() > max {
                overlong = true;
                line.clear();
            } else {
                line.extend_from_slice(chunk);
            }
        }
        let used = chunk.len();
        reader.consume(used);
        if done {
            return Ok(true);
        }
    }
}

/// The stdout reader: poses to the active engine, statuses published.
fn read_stdout(shared: Arc<Shared>, generation: u64, stdout: impl Read) {
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::with_capacity(128);
    while let Ok(true) = read_line_bounded(&mut reader, &mut line, MAX_LINE_BYTES) {
        let Ok(text) = std::str::from_utf8(&line) else {
            continue;
        };
        match protocol::parse_line(text) {
            HelperLine::Pose(raw) => {
                let target = {
                    let state = shared.lock();
                    if state.generation != generation {
                        return;
                    }
                    state
                        .sinks
                        .last()
                        .map(|sink| (Arc::clone(&sink.control), sink.publisher.clone()))
                };
                // No engine (lingering between two): nothing to turn.
                if let Some((control, publisher)) = target {
                    super::ingest_pose(&control, raw);
                    if let Some(publish) = publisher {
                        publish(&control);
                    }
                }
            }
            HelperLine::Status(status) => {
                let mut state = shared.lock();
                if state.generation != generation {
                    return;
                }
                publish_locked(&mut state, status);
            }
            HelperLine::Other => {}
        }
    }
    let mut state = shared.lock();
    if state.generation == generation {
        state.child_gone = true;
        shared.wake.notify_all();
    }
}

/// Lines of the helper's stderr logged per window; the rest are counted.
const STDERR_LINES_PER_WINDOW: u32 = 20;
const STDERR_WINDOW: Duration = Duration::from_secs(10);

/// The stderr reader: the helper's diagnostics into the engine log, at most
/// [`STDERR_LINES_PER_WINDOW`] lines per [`STDERR_WINDOW`].
fn log_stderr(stderr: impl Read) {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::with_capacity(128);
    let mut window_start = Instant::now();
    let mut logged = 0u32;
    let mut dropped = 0u32;
    while let Ok(true) = read_line_bounded(&mut reader, &mut line, MAX_LINE_BYTES) {
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end();
        if text.is_empty() {
            continue;
        }
        if window_start.elapsed() >= STDERR_WINDOW {
            if dropped > 0 {
                log::info!("omniphony-tracker: {dropped} more stderr line(s) not logged");
            }
            window_start = Instant::now();
            logged = 0;
            dropped = 0;
        }
        if logged < STDERR_LINES_PER_WINDOW {
            logged += 1;
            log::info!("omniphony-tracker: {text}");
        } else {
            dropped += 1;
        }
    }
    if dropped > 0 {
        log::info!("omniphony-tracker: {dropped} more stderr line(s) not logged");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_names_the_source_and_the_sony_port_only_for_sony() {
        let mut tracking = HeadTracking {
            source: HeadTrackingSource::Nx,
            sony_port: 5000,
            ..HeadTracking::default()
        };
        let nx = HelperSpec::from_tracking(&tracking).unwrap();
        assert_eq!(nx.args(), ["run", "--source", "nx", "--output", "stdio"]);
        // The port is not the Nx helper's business: no restart for it.
        tracking.sony_port = 6000;
        assert!(nx.matches(&tracking));
        tracking.source = HeadTrackingSource::Sony;
        let sony = HelperSpec::from_tracking(&tracking).unwrap();
        assert_eq!(
            sony.args(),
            [
                "run",
                "--source",
                "sony",
                "--output",
                "stdio",
                "--sony-port",
                "6000"
            ]
        );
        assert!(!nx.matches(&tracking));
        tracking.helper_path = Some("/x".into());
        assert!(!sony.matches(&tracking));
        tracking.source = HeadTrackingSource::Osc;
        assert_eq!(HelperSpec::from_tracking(&tracking), None);
    }

    #[test]
    fn lines_are_bounded_and_eof_is_reported() {
        let long = "x".repeat(50);
        let input = format!("P 0 0 0 1\n{long}\nlast");
        let mut reader = BufReader::with_capacity(8, input.as_bytes());
        let mut line = Vec::new();
        assert!(read_line_bounded(&mut reader, &mut line, 20).unwrap());
        assert_eq!(line, b"P 0 0 0 1\n");
        assert!(read_line_bounded(&mut reader, &mut line, 20).unwrap());
        assert!(line.is_empty(), "an overlong line is skipped whole");
        assert!(read_line_bounded(&mut reader, &mut line, 20).unwrap());
        assert_eq!(line, b"last");
        assert!(!read_line_bounded(&mut reader, &mut line, 20).unwrap());
    }
}
