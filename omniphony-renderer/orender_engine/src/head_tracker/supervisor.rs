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
//! - the supervisor (`head-tracker`), parked except when an engine changes
//!   what it wants, a retry falls due or the helper exits. It is started
//!   the first time a helper is wanted, on the control side: by an engine
//!   attached with options that call for one
//!   ([`Supervisor::attach_engine`]), or by the write of the live params
//!   that makes them call for one ([`Supervisor::options_changed`]), never
//!   from the audio path. With the OSC source from start to end, it never
//!   starts. Woken by every write that changes the helper the options call
//!   for, it re-reads them itself;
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
//! that long, so the next one takes it over without a reconnection. An
//! engine that yields the tracker to another process
//! ([`Supervisor::release`], a renderer entering standby for a player) gets
//! no linger: its helper is stopped at once, so the other process's helper
//! can open the device or port.

use super::STREAM_GAP;
use super::protocol::{self, HelperLine};
use renderer::binaural::{HeadTrackerStatus, HeadTrackingSource, HelperState};
use renderer::live_params::RendererControl;
use std::io::{BufRead, BufReader, Read};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// Publishes the live head pose to the OSC clients (`/state/head_pose`),
/// throttled by the callee. Called after every helper pose.
pub type PosePublisher = Arc<dyn Fn(&RendererControl) + Send + Sync>;

/// Which helper to run (defined beside the status it is published with).
pub use renderer::binaural::HelperSpec;

/// The helper's command-line arguments for `spec`.
pub fn helper_args(spec: HelperSpec) -> Vec<String> {
    let mut args: Vec<String> = ["run", "--source", spec.source.as_str(), "--output", "stdio"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    if spec.source == HeadTrackingSource::Sony {
        args.push("--sony-port".into());
        args.push(spec.sony_port.to_string());
    }
    args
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
    /// Start no helper at all, each attempt reported as an error instead:
    /// standalone `orender` running as a Windows service (see
    /// [`super::refuse_helper_launches`]).
    pub refuse_launches: bool,
}

/// The default [`SupervisorConfig::stop_grace`]: above the helper's own
/// bound on its shutdown (`SHUTDOWN_GRACE` in `omniphony-tracker/src/main.rs`,
/// 1 s), so a helper releasing a Bluetooth link it made, which BlueZ may be
/// slow to confirm, is not killed halfway and the link left up. The helper's
/// tests read this value and check that bound against it.
pub const STOP_GRACE: Duration = Duration::from_millis(1200);

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            linger: Duration::ZERO,
            backoff_min: Duration::from_secs(2),
            backoff_max: Duration::from_secs(15),
            stop_grace: STOP_GRACE,
            healthy_run: Duration::from_secs(30),
            refuse_launches: false,
        }
    }
}

struct Sink {
    id: u64,
    control: Arc<RendererControl>,
    spec: Option<HelperSpec>,
    /// The selection of the engine's options (`HeadTracking::
    /// helper_selection`) `spec` was derived under, read with it: what the
    /// statuses of the helper run for it are reported under, so that the
    /// engine refuses one from before its options left that helper and came
    /// back (`RendererControl::set_head_tracker_status_about`). For an
    /// engine that follows its options, the supervisor thread compares it
    /// with the live one at every pass and re-derives `spec` when they
    /// differ, so an edit made while it was busy is never lost, even one
    /// that returned to an earlier value.
    selection: u64,
    publisher: Option<PosePublisher>,
    /// The engine's wishes are its own live params' (an engine attached
    /// with [`Supervisor::attach_engine`]), not requests made through
    /// [`Supervisor::request`].
    follows: bool,
    /// The engine yielded the tracker ([`Supervisor::release`]): it wants
    /// no helper, whatever its options say, until
    /// [`Supervisor::reacquire`].
    released: bool,
}

impl Sink {
    fn new(
        id: u64,
        control: Arc<RendererControl>,
        (spec, selection): (Option<HelperSpec>, u64),
        publisher: Option<PosePublisher>,
        follows: bool,
    ) -> Self {
        Self {
            id,
            control,
            spec,
            selection,
            publisher,
            follows,
            released: false,
        }
    }

    /// Whether this engine is to have a helper run, by what its live
    /// params say now (read lock-free, safe under the supervisor's lock).
    fn options_want_helper(&self) -> bool {
        self.follows && !self.released && wanted(&self.control).0.is_some()
    }
}

#[derive(Default)]
pub(super) struct State {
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
    /// The session the reader numbers the poses it commits with: moved by
    /// [`start_session`], and when the active engine hands over to another
    /// one ([`Supervisor::attach`]), so that the engine left behind refuses
    /// every pose it might still be handed of the delivery before.
    session: u64,
    /// Last published status, handed to an engine that becomes active.
    status: HeadTrackerStatus,
    /// The helper `status` is about, `None` for one the supervisor sets
    /// itself whatever is asked for (off, its thread failing): an engine
    /// that becomes active asking for another helper is not handed it.
    status_spec: Option<HelperSpec>,
    /// Diagnostics (and tests): helpers started and reaped, the running
    /// helper's pid and spec.
    spawned: u64,
    reaped: u64,
    pid: Option<u32>,
    running_spec: Option<HelperSpec>,
    /// Pose lines read from the current helpers, ingested or not.
    poses_read: u64,
    /// A helper process is being started or runs: set by the supervisor
    /// thread before it starts one, cleared once it failed to start or was
    /// reaped. What [`Supervisor::release`] waits on.
    helper_up: bool,
    /// The last error the current helper reported (an `error` status line
    /// with a message), kept for the status published when it exits: its
    /// own diagnosis beats a bare exit code.
    helper_error: Option<String>,
}

pub(super) struct Shared {
    state: Mutex<State>,
    /// The supervisor thread, once it runs (it registers itself first).
    worker: OnceLock<std::thread::Thread>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wake the supervisor thread: no lock, no allocation. A wake before
    /// the thread registered is not lost: its first pass reads everything.
    fn wake(&self) {
        if let Some(worker) = self.worker.get() {
            worker.unpark();
        }
    }
}

/// A new session number, higher than every one before in this process (an
/// engine may be attached to several supervisors in turn). A session is one
/// helper process following one device: samples of two are never combined.
fn next_session() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed) + 1
}

/// Start a new session: every attached engine forgets the samples of those
/// before, and refuses their poses; the reader numbers the poses it reads
/// next with it ([`State::session`]). `None`, and nothing done, if the helper
/// started as `generation` is no longer the current one: a session taken by
/// its late reader would end the next helper's. Called with the state
/// unlocked (the live params' lock is never taken under it).
fn start_session(shared: &Shared, generation: u64) -> Option<u64> {
    let (session, controls) = {
        let mut state = shared.lock();
        if state.generation != generation {
            return None;
        }
        let controls: Vec<_> = state.sinks.iter().map(|s| Arc::clone(&s.control)).collect();
        state.session = next_session();
        (state.session, controls)
    };
    for control in controls {
        super::end_helper_sessions(&control, session);
    }
    Some(session)
}

/// Publish `status`, one about no helper in particular, to the active engine
/// (and remember it). Called with the state locked; the engine side is an
/// `ArcSwap` store, which takes no lock.
fn publish_locked(state: &mut State, status: HeadTrackerStatus) {
    state.status_spec = None;
    store_status(state, status);
}

/// The helper `control`'s options call for and the selection it is under,
/// from one lock-free load of the live params (safe under the supervisor's
/// lock).
fn wanted(control: &RendererControl) -> (Option<HelperSpec>, u64) {
    let live = control.live.read();
    (
        live.binaural.wanted_helper(),
        live.binaural.tracking.helper_selection,
    )
}

/// The selection `control`'s options are at.
fn selection_of(control: &RendererControl) -> u64 {
    wanted(control).1
}

/// Record `status`, about the helper `about` names or about none, on
/// `control`, under `selection`.
fn record(
    control: &RendererControl,
    status: &HeadTrackerStatus,
    about: Option<HelperSpec>,
    selection: u64,
) {
    match about {
        Some(about) => {
            control.set_head_tracker_status_about(status.clone(), about, selection);
        }
        None => control.set_head_tracker_status(status.clone()),
    }
}

/// Remember `status` and publish it on the active engine with the helper it
/// is about. The state snapshot shows it only while the engine's live
/// options select that helper, so a status from a helper the options have
/// moved off (still running until the supervisor stops it) is hidden.
fn store_status(state: &mut State, status: HeadTrackerStatus) {
    if status.state != state.status.state {
        match &status.message {
            Some(message) => log::info!("head tracker: {} ({message})", status.state.as_str()),
            None => log::info!("head tracker: {}", status.state.as_str()),
        }
    }
    if let Some(sink) = state.sinks.last() {
        record(&sink.control, &status, state.status_spec, sink.selection);
    }
    state.status = status;
}

/// Whether what the helper started for `spec` may reach the active engine:
/// it is the helper that engine asks for, or no engine is attached (a
/// helper lingering between two, whose status the next engine inherits).
/// Decided under the lock [`Supervisor::attach`], [`Supervisor::request`]
/// and [`Supervisor::detach`] change the request with, so a helper the
/// active engine no longer wants is cut off the moment the request changes,
/// not when the supervisor thread gets round to stopping it. No allocation:
/// the specs are compared in place.
fn wanted_by_active(state: &State, spec: HelperSpec) -> bool {
    state
        .sinks
        .last()
        .is_none_or(|sink| sink.spec == Some(spec))
}

/// [`publish_locked`] for a status about the helper started for `spec`:
/// dropped when the active engine asks for another helper, or for none.
fn publish_for_locked(state: &mut State, spec: HelperSpec, status: HeadTrackerStatus) {
    if !wanted_by_active(state, spec) {
        return;
    }
    state.status_spec = Some(spec);
    store_status(state, status);
}

/// Show on `control`, an engine that becomes active asking for `spec`, the
/// last status — with the helper it is about — unless it is about another
/// helper.
fn show_inherited(
    control: &RendererControl,
    state: &State,
    spec: Option<HelperSpec>,
    selection: u64,
) {
    match state.status_spec {
        Some(about) if Some(about) != spec => {
            control.set_head_tracker_status(HeadTrackerStatus::default())
        }
        about => record(control, &state.status, about, selection),
    }
}

/// Record that engine `id` wants `spec` (`None`: no helper), derived under
/// the options' `selection`. If it is the active engine, it shows what it
/// inherits for `spec` at once: for another helper, the running one's status
/// is no longer its own; for the same one asked for again after another
/// choice (the helper kept running in between), the status is recorded
/// again, under the selection now in force (`HeadTrackerReport::selection`),
/// or it would stay hidden until the helper next reports.
fn set_request_locked(state: &mut State, id: u64, (spec, selection): (Option<HelperSpec>, u64)) {
    let Some(sink) = state.sinks.iter_mut().find(|s| s.id == id) else {
        return;
    };
    sink.selection = selection;
    sink.spec = spec;
    if let Some(sink) = state.sinks.last().filter(|s| s.id == id) {
        show_inherited(&sink.control, state, spec, selection);
    }
}

/// Follow the engines whose helper selection moved since their spec was
/// derived ([`Sink::selection`]): the spec is re-derived from their live
/// params here, on the supervisor thread, never on the audio path. Called
/// at every pass, so the request ends up following the options the
/// supervisor last read, whatever woke it. The selection and the options
/// come from one lock-free load of the live params, safe under the
/// supervisor's lock.
fn refresh_requests(state: &mut State) {
    for i in 0..state.sinks.len() {
        let sink = &state.sinks[i];
        if !sink.follows {
            continue;
        }
        let (spec, selection) = wanted(&sink.control);
        if selection == sink.selection {
            continue;
        }
        let spec = if sink.released { None } else { spec };
        // Also for the same spec: the options left it and came back, and
        // the status is to be recorded under the selection now in force.
        let id = sink.id;
        set_request_locked(state, id, (spec, selection));
    }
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
                worker: OnceLock::new(),
            }),
            config,
            thread: Mutex::new(None),
        }
    }

    /// Attach an engine wanting `spec`; it becomes the active one. Returns
    /// its id. The spec comes with the attach so that a helper lingering
    /// from the previous engine is never stopped in between. The engine's
    /// later wishes come through [`request`](Self::request).
    pub fn attach(
        &self,
        control: Arc<RendererControl>,
        publisher: Option<PosePublisher>,
        spec: Option<HelperSpec>,
    ) -> u64 {
        let selection = selection_of(&control);
        self.attach_sink(control, publisher, Some((spec, selection)), false)
    }

    /// Attach an engine whose wishes its own live params tell (the helper
    /// they call for, now and whenever their helper selection moves); it
    /// becomes the active one. Returns its id. Called from the control side
    /// (engine construction): it locks, allocates and starts the supervisor
    /// thread if the options call for a helper. A later write of the
    /// options reaches the supervisor through
    /// [`options_changed`](Self::options_changed).
    pub fn attach_engine(
        &self,
        control: Arc<RendererControl>,
        publisher: Option<PosePublisher>,
    ) -> u64 {
        self.attach_sink(control, publisher, None, true)
    }

    fn attach_sink(
        &self,
        control: Arc<RendererControl>,
        publisher: Option<PosePublisher>,
        requested: Option<(Option<HelperSpec>, u64)>,
        follows: bool,
    ) -> u64 {
        let (id, start_thread, left_behind) = {
            let mut state = self.shared.lock();
            // An engine that follows its options reads them under the lock:
            // a write published after this read has its watch
            // ([`Self::options_changed`]) wait for the lock, and then finds
            // this engine attached.
            let (spec, selection) = requested.unwrap_or_else(|| wanted(&control));
            state.next_id += 1;
            let id = state.next_id;
            // The previous active engine gets no more poses: say so there,
            // and end the delivery it had (below, once unlocked).
            let left_behind = match state.sinks.last() {
                Some(previous) => {
                    previous
                        .control
                        .set_head_tracker_status(HeadTrackerStatus::default());
                    let control = Arc::clone(&previous.control);
                    state.session = next_session();
                    Some((control, state.session))
                }
                None => None,
            };
            show_inherited(&control, &state, spec, selection);
            // The thread only once a helper is wanted: with the OSC source,
            // none runs ([`Self::options_changed`] starts it later).
            let wanted = spec.is_some();
            state.sinks.push(Sink::new(
                id,
                control,
                (spec, selection),
                publisher,
                follows,
            ));
            self.shared.wake();
            (id, Self::claim_thread(&mut state, wanted), left_behind)
        };
        // Invariant: an engine captures (recenter, calibration) only from a
        // pose delivered to it while it is the active one. The engine left
        // behind forgets the sample and the partial calibration it had, and
        // refuses the poses of the delivery before, also one a reader
        // picked it for before the handover and commits after it: when it
        // is active again (the newer engine detached) the poses it takes
        // are of the session started here, read after the handover.
        // Ended after the unlock: if the newer engine is detached and a pose
        // of `session` reaches this one first, that pose is forgotten too,
        // and the engine waits for the next one.
        if let Some((control, session)) = left_behind {
            super::end_helper_sessions(&control, session);
        }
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
            let selection = match state.sinks.iter().find(|s| s.id == id) {
                Some(sink) => selection_of(&sink.control),
                None => return,
            };
            set_request_locked(&mut state, id, (spec, selection));
            self.shared.wake();
            Self::claim_thread(&mut state, wanted)
        };
        if start_thread {
            self.start_thread();
        }
    }

    /// Engine `id` yields the tracker to another process (a renderer
    /// entering standby for a player): it wants no helper until
    /// [`reacquire`](Self::reacquire), whatever its options say, and the
    /// helper is stopped at once — no linger — unless a later engine of
    /// this process wants it. Waits, bounded, until that helper is gone, so
    /// the device or port is free when this returns. Control side only.
    pub fn release(&self, id: u64) {
        {
            let mut state = self.shared.lock();
            let Some(sink) = state.sinks.iter_mut().find(|s| s.id == id) else {
                return;
            };
            sink.released = true;
            let selection = sink.selection;
            set_request_locked(&mut state, id, (None, selection));
            self.shared.wake();
        }
        // A grace period, the kill and the reap, with room to spare.
        let deadline = Instant::now() + self.config.stop_grace + Duration::from_secs(2);
        loop {
            {
                let state = self.shared.lock();
                let other_wants_it = state.sinks.last().is_some_and(|s| s.spec.is_some());
                if !state.helper_up || other_wants_it {
                    return;
                }
            }
            if Instant::now() >= deadline {
                log::warn!("head tracker: the helper did not stop in time on release");
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Engine `id` takes the tracker back after [`release`](Self::release):
    /// it wants the helper its live params call for now, whatever changed
    /// during the standby. Control side.
    pub fn reacquire(&self, id: u64) {
        let start_thread = {
            let mut state = self.shared.lock();
            let Some(sink) = state.sinks.iter_mut().find(|s| s.id == id) else {
                return;
            };
            if !sink.released {
                return;
            }
            sink.released = false;
            let (spec, selection) = wanted(&sink.control);
            let wanted = spec.is_some();
            set_request_locked(&mut state, id, (spec, selection));
            self.shared.wake();
            Self::claim_thread(&mut state, wanted)
        };
        if start_thread {
            self.start_thread();
        }
    }

    /// An engine's live params were written and the helper they call for
    /// changed (`HeadTracking::helper_selection` moved): wake the supervisor
    /// thread to follow them, or start it if this is the first time an
    /// attached engine's options call for a helper. Called on the writer's
    /// thread once the write is published and its lock released
    /// ([`super::EngineLink::new`] sets this up), so the thread reads the
    /// new options; never from the audio path, whose rare writes never
    /// change the helper options.
    pub fn options_changed(&self) {
        let start_thread = {
            let mut state = self.shared.lock();
            self.shared.wake();
            let wanted = !state.thread_started && state.sinks.iter().any(Sink::options_want_helper);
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
            show_inherited(&active.control, &state, active.spec, active.selection);
        }
        self.shared.wake();
    }

    /// Stop the helper (stdin closed, then killed after the grace period,
    /// always reaped) and the supervisor thread. Idempotent; also on drop.
    pub fn shutdown(&self) {
        {
            let mut state = self.shared.lock();
            state.shutdown = true;
            self.shared.wake();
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

    /// The spec the running helper was started for (diagnostics and tests).
    pub fn helper_spec(&self) -> Option<HelperSpec> {
        self.shared.lock().running_spec
    }

    /// Whether the supervisor thread was started (tests: the OSC source
    /// never starts it).
    pub fn thread_started(&self) -> bool {
        self.shared.lock().thread_started
    }

    /// `(started, reaped)` helper processes so far.
    pub fn helper_counts(&self) -> (u64, u64) {
        let state = self.shared.lock();
        (state.spawned, state.reaped)
    }

    /// Pose lines the helpers printed and the supervisor read, whether or
    /// not they were ingested (diagnostics and tests). Counted before the
    /// pose is handled: one read thread handles them in order, so when the
    /// count passes N, the pose counted N is done with.
    pub fn helper_poses_read(&self) -> u64 {
        self.shared.lock().poses_read
    }

    /// The last status published.
    pub fn status(&self) -> HeadTrackerStatus {
        self.shared.lock().status.clone()
    }

    /// The supervisor's state, held: tests use it to show a path takes no
    /// lock (it would block while this is held).
    #[cfg(test)]
    pub(super) fn lock_for_test(&self) -> MutexGuard<'_, State> {
        self.shared.lock()
    }

    fn start_thread(&self) {
        // The thread outlives the engines: the library it runs in stays
        // loaded from now on (a host may unload it after its last engine).
        // Only here, so an engine that never wants a helper pins nothing.
        if !super::resolve::pin_module() {
            log::debug!("head tracker: the engine's module could not be pinned in memory");
        }
        let shared = Arc::clone(&self.shared);
        let config = self.config.clone();
        match std::thread::Builder::new()
            .name("head-tracker".into())
            .spawn(move || {
                // Registered before the first pass, which reads everything:
                // no wake is lost in between.
                let _ = shared.worker.set(std::thread::current());
                run(shared, config)
            }) {
            Ok(handle) => {
                *self.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
            }
            Err(e) => {
                // Retried at the next wish for a helper. The status is about
                // the helper the active engine asks for, so that it is not
                // shown under another choice.
                let mut state = self.shared.lock();
                state.thread_started = false;
                let status = HeadTrackerStatus::engine(
                    HelperState::Error,
                    Some(format!("could not start the head-tracker thread: {e}")),
                );
                match state.sinks.last().and_then(|sink| sink.spec) {
                    Some(spec) => publish_for_locked(&mut state, spec, status),
                    None => publish_locked(&mut state, status),
                }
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

        refresh_requests(&mut state);

        // The helper exited (or closed its stdout) by itself.
        if state.child_gone && running.is_some() {
            state.child_gone = false;
            state.generation += 1;
            // Its reader is done (it reported the EOF): what the helper last
            // said was wrong is all in.
            let reported = state.helper_error.take();
            drop(state);
            let helper = running.take().expect("checked above");
            let ran = helper.started.elapsed();
            let spec = helper.spec;
            let exit = stop(&shared, helper, &config);
            if ran >= config.healthy_run {
                backoff = config.backoff_min;
            }
            let retry = format!("restarting in {} s", backoff.as_secs_f32().ceil());
            let message = match reported {
                Some(reported) => format!("{reported}; {retry}"),
                None => format!("the tracker helper exited ({exit}); {retry}"),
            };
            let mut state = shared.lock();
            publish_for_locked(
                &mut state,
                spec,
                HeadTrackerStatus::engine(HelperState::Error, Some(message)),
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
                sink.spec
            }
            None => {
                let since = *idle_since.get_or_insert(now);
                if now.duration_since(since) < config.linger {
                    running.as_ref().map(|r| r.spec)
                } else {
                    None
                }
            }
        };

        if let Some(helper) = running.take_if(|r| Some(r.spec) != target) {
            // Another spec, or none: stop this one first.
            state.generation += 1;
            drop(state);
            stop(&shared, helper, &config);
            continue;
        }

        match target {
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
                if failed != Some(spec) {
                    retry_at = None;
                    backoff = config.backoff_min;
                }
                if retry_at.is_none_or(|at| now >= at) {
                    state.generation += 1;
                    state.child_gone = false;
                    state.helper_up = true;
                    state.helper_error = None;
                    let generation = state.generation;
                    drop(state);
                    match start(&shared, spec, generation, &config) {
                        Ok(helper) => {
                            running = Some(helper);
                            retry_at = None;
                            failed = None;
                        }
                        Err(status) => {
                            let mut state = shared.lock();
                            state.helper_up = false;
                            publish_for_locked(&mut state, spec, status);
                            failed = Some(spec);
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
        // Parked with the lock released: a wake ([`Shared::wake`]) between
        // the release and the park leaves the park token set, so the park
        // returns at once and the next pass sees the change. Spurious
        // returns only cost a pass.
        drop(state);
        match deadline {
            Some(deadline) => {
                std::thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
            }
            None => std::thread::park(),
        }
    }
}

/// Start the helper `spec` names; the error is the status to publish.
fn start(
    shared: &Arc<Shared>,
    spec: HelperSpec,
    generation: u64,
    config: &SupervisorConfig,
) -> Result<Running, HeadTrackerStatus> {
    if config.refuse_launches || super::helper_launches_refused() {
        return Err(HeadTrackerStatus::engine(
            HelperState::Error,
            Some(super::SERVICE_REFUSAL.to_string()),
        ));
    }
    let path = super::resolve::resolve()
        .map_err(|message| HeadTrackerStatus::engine(HelperState::Missing, Some(message)))?;
    // An absolute path (see `resolve`): exactly the file found is started.
    let mut command = Command::new(&path);
    command
        .args(helper_args(spec))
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
        state.running_spec = Some(spec);
        publish_for_locked(
            &mut state,
            spec,
            HeadTrackerStatus::engine(HelperState::Starting, None),
        );
    }
    // This thread alone moves the generation.
    let session = start_session(shared, generation).unwrap_or_else(next_session);
    let reader = {
        let shared = Arc::clone(shared);
        std::thread::Builder::new()
            .name("head-tracker-read".into())
            .spawn(move || read_stdout(shared, generation, session, spec, stdout))
    };
    let logger = std::thread::Builder::new()
        .name("head-tracker-log".into())
        .spawn(move || log_stderr(stderr));
    let helper = Running {
        child,
        stdin,
        spec,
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
        helper_args(spec).join(" ")
    );
    Ok(helper)
}

/// End its session, then stop a helper: close its stdin, give it `stop_grace` to exit, kill it
/// otherwise, and reap it. Returns how it ended, for the log and status.
fn stop(shared: &Arc<Shared>, mut helper: Running, config: &SupervisorConfig) -> String {
    let generation = shared.lock().generation;
    start_session(shared, generation);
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
        state.running_spec = None;
        state.helper_up = false;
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

/// The stdout reader of the helper started for `spec`: poses to the active
/// engine, statuses published — both only while the active engine asks for
/// that very helper ([`wanted_by_active`]) *and* its live params still call
/// for it ([`super::helper_wanted`]).
///
/// The request is what the supervisor runs, but it only follows the
/// options once the supervisor thread has re-read them, a moment after the
/// write that changed them: switched to the OSC source, to another helper
/// source or port, or to the speaker output, this helper keeps running and
/// printing until then. The live params decide what it may still do: a pose
/// is checked and committed in one write section of the live params
/// ([`super::ingest_helper_pose`]), which an option change waits for, so no
/// pose lands, and none is published, after the change; a status line is
/// remembered but not shown (the snapshot hides a status about another
/// helper). Switching back while the helper still runs shows its status
/// again at its next pose.
///
/// On a handoff to an engine that wants another source the request changes
/// under the lock before the supervisor thread stops this helper; what it
/// still prints in between is dropped here, not delivered to the wrong
/// engine. The supervisor's lock is never held across the live params' lock
/// or the publisher (the OSC clients').
///
/// `session` numbers the poses until a new one starts: with each device the
/// helper follows, or link to it, or at a handover between engines
/// ([`State::session`]).
fn read_stdout(
    shared: Arc<Shared>,
    generation: u64,
    session: u64,
    spec: HelperSpec,
    stdout: impl Read,
) {
    {
        let mut state = shared.lock();
        if state.generation != generation {
            return;
        }
        // Never back: an engine attached between `start_session` and this
        // thread's start moved it on, and the engine it left behind refuses
        // the poses of the session before.
        state.session = state.session.max(session);
    }
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::with_capacity(128);
    // The device named in this session, and when its last pose came (none
    // yet: `None`).
    let mut device: Option<String> = None;
    let mut posed: Option<Instant> = None;
    while let Ok(true) = read_line_bounded(&mut reader, &mut line, MAX_LINE_BYTES) {
        let Ok(text) = std::str::from_utf8(&line) else {
            continue;
        };
        let parsed = protocol::parse_line(text);
        // A stream that resumes after the helper's own stale delay is
        // another session, whether or not the helper said so, and whatever
        // line resumes it. Decided before the line is: a status naming the
        // device of the resumed stream gives that session its first name,
        // and is not compared with the name of the stream before.
        let now = Instant::now();
        if !matches!(parsed, HelperLine::Other)
            && posed.is_some_and(|last| now.saturating_duration_since(last) >= STREAM_GAP)
        {
            if start_session(&shared, generation).is_none() {
                return;
            }
            device = None;
            posed = None;
        }
        match parsed {
            HelperLine::Pose(raw) => {
                posed = Some(now);
                let target = {
                    let mut state = shared.lock();
                    if state.generation != generation {
                        return;
                    }
                    state.poses_read += 1;
                    let session = state.session;
                    state
                        .sinks
                        .last()
                        .filter(|sink| sink.spec == Some(spec))
                        .map(|sink| {
                            // The engine shows another status than this
                            // helper's last one only after another engine's
                            // attach cleared it: no clone in steady state.
                            let cleared = state.status_spec == Some(spec)
                                && sink.control.head_tracker_status.load().status != state.status;
                            (
                                Arc::clone(&sink.control),
                                sink.publisher.clone(),
                                cleared,
                                session,
                            )
                        })
                };
                // No engine (lingering between two), or one that wants
                // another helper or none: nothing to turn.
                let Some((control, publisher, cleared, session)) = target else {
                    continue;
                };
                if super::ingest_helper_pose(&control, spec, session, raw) {
                    if let Some(publish) = publisher {
                        publish(&control);
                    }
                    if cleared {
                        restore_status(&shared, generation, spec, &control);
                    }
                }
                // A refused pose (the live options moved off this helper)
                // leaves the engine's report alone: it names this helper,
                // so the snapshot hides it until the options select this
                // helper again, and then shows its latest status.
            }
            HelperLine::Status(status) => {
                // Another device, or the stream of this one was interrupted
                // (two trackers may share a name): another session, which
                // remembers no name of the one before. A status that names
                // no device (Sony's name is optional) is not about another
                // one, nor is the first name a session learns.
                let receiving = status.state == HelperState::Receiving;
                let other = receiving
                    && device.is_some()
                    && status.device.is_some()
                    && status.device != device;
                if (!receiving || other)
                    && posed.take().is_some()
                    && start_session(&shared, generation).is_none()
                {
                    return;
                }
                if !receiving {
                    device = None;
                } else if status.device.is_some() {
                    device.clone_from(&status.device);
                }
                let mut state = shared.lock();
                if state.generation != generation {
                    return;
                }
                // Kept whoever is listening: if the helper now exits, this
                // is the why the restart status carries. A later status
                // other than an error means it recovered from that one.
                state.helper_error = if status.state == HelperState::Error {
                    status.message.clone()
                } else {
                    None
                };
                publish_for_locked(&mut state, spec, status);
            }
            HelperLine::Other => {}
        }
    }
    let mut state = shared.lock();
    if state.generation == generation {
        state.child_gone = true;
        shared.wake();
    }
}

/// Show the remembered status of the helper started for `spec` again on
/// `control`, whose live params call for that helper again after a refused
/// pose cleared it: still the active engine asking for it, and the status
/// still that helper's.
fn restore_status(
    shared: &Shared,
    generation: u64,
    spec: HelperSpec,
    control: &Arc<RendererControl>,
) {
    let state = shared.lock();
    if state.generation != generation || state.status_spec != Some(spec) {
        return;
    }
    if let Some(sink) = state
        .sinks
        .last()
        .filter(|sink| Arc::ptr_eq(&sink.control, control) && sink.spec == Some(spec))
    {
        record(
            &sink.control,
            &state.status,
            state.status_spec,
            sink.selection,
        );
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
    use renderer::binaural::HeadTracking;

    #[test]
    fn the_command_line_names_the_source_and_the_sony_port_only_for_sony() {
        let mut tracking = HeadTracking {
            source: HeadTrackingSource::Nx,
            sony_port: 5000,
            ..HeadTracking::default()
        };
        let nx = HelperSpec::from_tracking(&tracking).unwrap();
        assert_eq!(
            helper_args(nx),
            ["run", "--source", "nx", "--output", "stdio"]
        );
        // The port is not the Nx helper's business: no restart for it.
        tracking.sony_port = 6000;
        assert!(nx.matches(&tracking));
        tracking.source = HeadTrackingSource::Sony;
        let sony = HelperSpec::from_tracking(&tracking).unwrap();
        assert_eq!(
            helper_args(sony),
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
        tracking.source = HeadTrackingSource::Osc;
        assert_eq!(HelperSpec::from_tracking(&tracking), None);
    }

    /// A pose then a status, as a helper prints them.
    const SONY_LINES: &[u8] = b"P 0 0 0.38268343 0.9238795\n\
        S {\"state\":\"receiving\",\"device\":\"Fake Sony\",\"battery\":80,\"message\":null}\n";

    fn spec(source: HeadTrackingSource) -> HelperSpec {
        HelperSpec {
            source,
            sony_port: if source == HeadTrackingSource::Sony {
                4250
            } else {
                0
            },
        }
    }

    /// A supervisor whose thread never runs: the generation never moves, so
    /// a reader of the helper started for one spec keeps reading for as long
    /// as the test feeds it — the window between a request changing and the
    /// thread stopping that helper, held open.
    fn frozen_supervisor() -> Supervisor {
        let supervisor = Supervisor::new(SupervisorConfig::default());
        supervisor.shared.lock().thread_started = true;
        supervisor
    }

    /// The live options that call for the helper `spec` names.
    fn select(control: &RendererControl, spec: &HelperSpec) {
        let mut live = control.live.write();
        live.binaural.output_mode = renderer::live_params::OutputMode::Binaural;
        live.binaural.tracking.source = spec.source;
        if spec.source == HeadTrackingSource::Sony {
            live.binaural.tracking.sony_port = spec.sony_port;
        }
    }

    /// An engine whose live options call for the helper `wants` names: its
    /// control and how many poses its publisher was handed.
    fn engine(
        wants: &HelperSpec,
    ) -> (
        Arc<RendererControl>,
        Arc<std::sync::atomic::AtomicUsize>,
        PosePublisher,
    ) {
        let control = renderer::test_support::fixture_control();
        control.live.write().binaural.tracking.smoothing = 0.0;
        select(&control, wants);
        let published = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&published);
        let publisher: PosePublisher = Arc::new(move |_: &RendererControl| {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
        (control, published, publisher)
    }

    /// What the helper started for `spec` prints, read to its end.
    fn helper_prints(supervisor: &Supervisor, spec: &HelperSpec) {
        helper_prints_lines(supervisor, spec, SONY_LINES);
    }

    fn helper_prints_lines(supervisor: &Supervisor, spec: &HelperSpec, lines: &[u8]) {
        let generation = supervisor.shared.lock().generation;
        read_stdout(
            Arc::clone(&supervisor.shared),
            generation,
            next_session(),
            *spec,
            lines,
        );
        supervisor.shared.lock().child_gone = false;
    }

    fn turned(control: &RendererControl) -> bool {
        control.live.read().binaural.head_pose != renderer::binaural::HeadPose::identity()
    }

    #[test]
    fn a_helper_feeds_only_an_engine_that_asks_for_it() {
        use std::sync::atomic::Ordering::Relaxed;
        let supervisor = frozen_supervisor();
        let sony = spec(HeadTrackingSource::Sony);

        // The Sony engine gets its helper's pose and status.
        let (a, a_published, a_publisher) = engine(&sony);
        let _a = supervisor.attach(Arc::clone(&a), Some(a_publisher), Some(sony));
        helper_prints(&supervisor, &sony);
        assert!(turned(&a));
        assert_eq!(a_published.load(Relaxed), 1);
        assert_eq!(a.head_tracker_status().state, HelperState::Receiving);

        // An Nx engine takes over: the Sony helper is still running and
        // printing (its stop is still to come), and none of it reaches the
        // new engine — head pose, publisher or status — nor the old one.
        let nx = spec(HeadTrackingSource::Nx);
        let (b, b_published, b_publisher) = engine(&nx);
        let b_id = supervisor.attach(
            Arc::clone(&b),
            Some(b_publisher),
            Some(spec(HeadTrackingSource::Nx)),
        );
        assert_eq!(
            b.head_tracker_status().state,
            HelperState::Off,
            "the Sony helper's status is not handed to the Nx engine"
        );
        let a_pose = a.live.read().binaural.head_pose;
        helper_prints(&supervisor, &sony);
        assert!(!turned(&b), "a Sony pose reached the Nx engine");
        assert_eq!(b_published.load(Relaxed), 0, "and its clients");
        assert_eq!(b.head_tracker_status().state, HelperState::Off);
        assert_eq!(a.live.read().binaural.head_pose, a_pose);
        assert_eq!(a_published.load(Relaxed), 1);
        supervisor.detach(b_id);

        // The same spec, handed over (the linger): it flows to the next one.
        let (c, c_published, c_publisher) = engine(&sony);
        let c_id = supervisor.attach(Arc::clone(&c), Some(c_publisher), Some(sony));
        assert_eq!(c.head_tracker_status().state, HelperState::Receiving);
        helper_prints(&supervisor, &sony);
        assert!(turned(&c));
        assert_eq!(c_published.load(Relaxed), 1);

        // That engine switches to the OSC source: nothing more from the
        // helper, though it still runs, and its status is gone at once.
        supervisor.request(c_id, None);
        assert_eq!(c.head_tracker_status().state, HelperState::Off);
        c.live.write().binaural.head_pose = renderer::binaural::HeadPose::identity();
        helper_prints(&supervisor, &sony);
        assert!(!turned(&c), "a helper pose reached an engine on OSC");
        assert_eq!(c_published.load(Relaxed), 1);
        assert_eq!(c.head_tracker_status().state, HelperState::Off);
    }

    /// With no engine attached (a helper lingering between two), statuses
    /// are kept for the next engine, which inherits them on attach.
    #[test]
    fn a_lingering_helper_status_is_handed_to_the_next_engine() {
        let supervisor = frozen_supervisor();
        let sony = spec(HeadTrackingSource::Sony);
        helper_prints(&supervisor, &sony);
        let (next, _, publisher) = engine(&sony);
        let id = supervisor.attach(Arc::clone(&next), Some(publisher), Some(sony));
        assert_eq!(next.head_tracker_status().state, HelperState::Receiving);
        supervisor.detach(id);
        // Not to one that asks for another helper.
        let (other, _, publisher) = engine(&spec(HeadTrackingSource::Nx));
        supervisor.attach(
            Arc::clone(&other),
            Some(publisher),
            Some(spec(HeadTrackingSource::Nx)),
        );
        assert_eq!(other.head_tracker_status().state, HelperState::Off);
    }

    /// The live options move off the helper before the supervisor thread
    /// follows them: the request still names the helper, which still runs
    /// and prints, and the live options alone silence it. Moving
    /// back while it runs lets it through again, status included.
    #[test]
    fn the_live_options_decide_before_the_request_follows_them() {
        use renderer::live_params::OutputMode;
        use std::sync::atomic::Ordering::Relaxed;
        let supervisor = frozen_supervisor();
        let sony = spec(HeadTrackingSource::Sony);
        let (control, published, publisher) = engine(&sony);
        supervisor.attach(Arc::clone(&control), Some(publisher), Some(sony));
        helper_prints(&supervisor, &sony);
        assert!(turned(&control));
        assert_eq!(control.head_tracker_status().state, HelperState::Receiving);
        let reset = |change: &dyn Fn(&mut renderer::live_params::LiveParams)| {
            let mut live = control.live.write();
            change(&mut live);
            live.binaural.head_pose = renderer::binaural::HeadPose::identity();
        };
        type Change<'a> = (&'a str, &'a dyn Fn(&mut renderer::live_params::LiveParams));
        let changes: [Change; 4] = [
            ("the OSC source", &|live| {
                live.binaural.tracking.source = HeadTrackingSource::Osc
            }),
            ("the Nx source", &|live| {
                live.binaural.tracking.source = HeadTrackingSource::Nx
            }),
            ("another Sony port", &|live| {
                live.binaural.tracking.sony_port = 4251
            }),
            ("the speakers", &|live| {
                live.binaural.output_mode = OutputMode::SpeakerArray
            }),
        ];
        for (what, change) in changes {
            reset(change);
            helper_prints(&supervisor, &sony);
            assert!(!turned(&control), "{what}: a helper pose turned the head");
            assert_eq!(published.load(Relaxed), 1, "{what}: a pose was published");
            // The report stays, naming its helper: hidden while the
            // options select another.
            assert!(
                control
                    .head_tracker_status()
                    .shown_for(
                        &control.live.read().binaural.tracking,
                        control.live.read().binaural.output_mode == OutputMode::Binaural
                    )
                    .is_none(),
                "{what}: the helper's status is still shown"
            );

            // Back to the helper's options, still with no request: its next
            // pose turns the head and brings its status back.
            select(&control, &sony);
            helper_prints_lines(&supervisor, &sony, b"P 0 0 0.38268343 0.9238795\n");
            assert!(turned(&control), "{what}: not back");
            assert_eq!(published.swap(1, Relaxed), 2);
            assert_eq!(
                control.head_tracker_status().status,
                HeadTrackerStatus {
                    state: HelperState::Receiving,
                    device: Some("Fake Sony".into()),
                    battery: Some(80.0),
                    message: None,
                },
                "{what}: the status is not restored"
            );
        }
    }

    /// An engine attached while a write of its options selects a helper
    /// wants that helper: it reads its options under the supervisor's
    /// lock, so the write's watch, waiting for that lock, finds the engine
    /// attached, or the attach finds the write published. Never neither
    /// (a helper wanted with no thread to follow it).
    #[test]
    fn an_engine_attached_during_a_write_of_its_options_follows_it() {
        let supervisor: &'static Supervisor =
            Box::leak(Box::new(Supervisor::new(SupervisorConfig::default())));
        // No thread in this test: what is checked is what the engine asks.
        supervisor.shared.lock().shutdown = true;
        let control = renderer::test_support::fixture_control();
        control.live.write().binaural.output_mode = renderer::live_params::OutputMode::Binaural;
        let held = supervisor.shared.lock();
        let attach = {
            let control = Arc::clone(&control);
            std::thread::spawn(move || super::super::EngineLink::new(supervisor, control))
        };
        // The attach waits for the lock; then the write is published and
        // its watch waits for the lock too.
        std::thread::sleep(Duration::from_millis(50));
        let write = {
            let control = Arc::clone(&control);
            std::thread::spawn(move || {
                control.live.write().binaural.tracking.source = HeadTrackingSource::Nx;
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        drop(held);
        let link = attach.join().unwrap();
        write.join().unwrap();
        assert_eq!(
            supervisor
                .shared
                .lock()
                .sinks
                .last()
                .and_then(|sink| sink.spec),
            Some(spec(HeadTrackingSource::Nx))
        );
        drop(link);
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

    /// What a running helper prints, a piece at a time.
    struct Fed(std::sync::mpsc::Receiver<Vec<u8>>, Vec<u8>);

    impl Read for Fed {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.1.is_empty() {
                match self.0.recv() {
                    Ok(piece) => self.1 = piece,
                    Err(_) => return Ok(0),
                }
            }
            let n = buf.len().min(self.1.len());
            buf[..n].copy_from_slice(&self.1[..n]);
            self.1.drain(..n);
            Ok(n)
        }
    }

    /// A Sony engine on a helper that prints what the returned sender is
    /// given, and what waits for a condition.
    fn fed_engine() -> (
        Supervisor,
        Arc<RendererControl>,
        std::sync::mpsc::Sender<Vec<u8>>,
        std::thread::JoinHandle<()>,
    ) {
        let supervisor = frozen_supervisor();
        let sony = spec(HeadTrackingSource::Sony);
        let (control, _, publisher) = engine(&sony);
        supervisor.attach(Arc::clone(&control), Some(publisher), Some(sony));
        let (tx, rx) = std::sync::mpsc::channel();
        let shared = Arc::clone(&supervisor.shared);
        let generation = shared.lock().generation;
        let reader = std::thread::spawn(move || {
            read_stdout(
                shared,
                generation,
                next_session(),
                sony,
                Fed(rx, Vec::new()),
            )
        });
        (supervisor, control, tx, reader)
    }

    fn until(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn receiving(device: &str) -> Vec<u8> {
        format!(
            "S {{\"state\":\"receiving\",\"device\":{device},\"battery\":null,\"message\":null}}\n"
        )
        .into_bytes()
    }

    const POSE: &[u8] = b"P 0 0 0.38268343 0.9238795\n";
    const STALE: &[u8] =
        b"S {\"state\":\"stale\",\"device\":null,\"battery\":null,\"message\":null}\n";

    /// Capture Front on the pose just read: once it is taken in (the count
    /// of poses read moves before that).
    fn capture_front(control: &RendererControl) {
        until("the pose taken in", || {
            control.live.read().binaural.tracking.last_raw.is_some()
        });
        let step = renderer::binaural::CalibrationStep::Front;
        let mut live = control.live.write();
        assert_eq!(live.binaural.tracking.calibrate(step), Ok(false));
    }

    fn calibration_step(control: &RendererControl) -> usize {
        control.live.read().binaural.tracking.calibration.step() as usize
    }

    /// The name a session remembers is its own: after an interruption, the
    /// first name the resumed stream gives is not compared with the one of
    /// the stream before, whatever the order of named and unnamed statuses.
    #[test]
    fn the_first_name_of_a_resumed_stream_keeps_its_captures() {
        for resumed_unnamed in [true, false] {
            let (supervisor, control, tx, reader) = fed_engine();
            let device = || control.head_tracker_status().device.clone();
            tx.send(receiving("\"A\"")).unwrap();
            tx.send(POSE.to_vec()).unwrap();
            until("the pose of A", || supervisor.helper_poses_read() == 1);
            capture_front(&control);
            tx.send(STALE.to_vec()).unwrap();
            until("the stale status", || {
                control.head_tracker_status().state == HelperState::Stale
            });
            assert_eq!(calibration_step(&control), 0, "the interruption ends it");

            if resumed_unnamed {
                tx.send(receiving("null")).unwrap();
            }
            tx.send(POSE.to_vec()).unwrap();
            until("the resumed pose", || supervisor.helper_poses_read() == 2);
            capture_front(&control);
            tx.send(receiving("\"B\"")).unwrap();
            tx.send(POSE.to_vec()).unwrap();
            until("the name B", || device().as_deref() == Some("B"));
            until("its pose", || supervisor.helper_poses_read() == 3);
            assert_eq!(
                calibration_step(&control),
                1,
                "B is the first name of this session (unnamed first: {resumed_unnamed})"
            );
            // Another known name within the session is another device.
            tx.send(receiving("\"C\"")).unwrap();
            until("the name C", || device().as_deref() == Some("C"));
            assert_eq!(calibration_step(&control), 0);
            drop(tx);
            reader.join().unwrap();
        }
    }

    /// Poses that resume after the stale delay are another session even when
    /// the helper reports no interruption.
    #[test]
    fn a_stream_resumed_after_a_silent_gap_is_another_session() {
        let (supervisor, control, tx, reader) = fed_engine();
        tx.send(receiving("\"A\"")).unwrap();
        tx.send(POSE.to_vec()).unwrap();
        until("the first pose", || supervisor.helper_poses_read() == 1);
        capture_front(&control);
        std::thread::sleep(STREAM_GAP / 2);
        tx.send(POSE.to_vec()).unwrap();
        until("the second pose", || supervisor.helper_poses_read() == 2);
        assert_eq!(
            calibration_step(&control),
            1,
            "a short gap is the same stream"
        );
        std::thread::sleep(STREAM_GAP + Duration::from_millis(20));
        tx.send(POSE.to_vec()).unwrap();
        until("the resumed pose", || supervisor.helper_poses_read() == 3);
        assert_eq!(
            calibration_step(&control),
            0,
            "Front was of the stream before"
        );
        // The resumed pose itself is of the new session: it can be captured,
        // and the name given next is that session's first.
        capture_front(&control);
        tx.send(receiving("\"B\"")).unwrap();
        until("the name B", || {
            control.head_tracker_status().device.as_deref() == Some("B")
        });
        assert_eq!(calibration_step(&control), 1);
        drop(tx);
        reader.join().unwrap();
    }

    /// A blank device name names no device: the session goes on, and with
    /// it the captures taken in it, as for a status with no name at all.
    #[test]
    fn a_blank_device_name_keeps_the_session() {
        let (supervisor, control, tx, reader) = fed_engine();
        tx.send(receiving("\"A\"")).unwrap();
        tx.send(POSE.to_vec()).unwrap();
        until("the pose of A", || supervisor.helper_poses_read() == 1);
        capture_front(&control);
        for (n, blank) in ["\"\"", "\"  \"", "\"\\t\"", "null"]
            .into_iter()
            .enumerate()
        {
            tx.send(receiving(blank)).unwrap();
            tx.send(POSE.to_vec()).unwrap();
            until("the next pose", || {
                supervisor.helper_poses_read() == n as u64 + 2
            });
            assert_eq!(
                calibration_step(&control),
                1,
                "a blank name {blank} is no device"
            );
        }
        tx.send(receiving("\"A\"")).unwrap();
        tx.send(POSE.to_vec()).unwrap();
        until("A again", || supervisor.helper_poses_read() == 6);
        assert_eq!(calibration_step(&control), 1, "still A's session");
        drop(tx);
        reader.join().unwrap();
    }

    /// A reader that starts after a handover numbers its poses with the
    /// session the handover started, never with the older one it was
    /// started with: the engine left behind takes its poses again once it
    /// is back in front.
    #[test]
    fn a_reader_started_after_a_handover_feeds_the_engine_left_behind() {
        let supervisor = frozen_supervisor();
        let sony = spec(HeadTrackingSource::Sony);
        let (first, _, publisher) = engine(&sony);
        supervisor.attach(Arc::clone(&first), Some(publisher), Some(sony));
        // The session the helper starts with, taken before the handover…
        let started = next_session();
        let (second, _, publisher) = engine(&sony);
        let second_id = supervisor.attach(Arc::clone(&second), Some(publisher), Some(sony));
        supervisor.detach(second_id);
        // …and its reader running only after it.
        let generation = supervisor.shared.lock().generation;
        read_stdout(
            Arc::clone(&supervisor.shared),
            generation,
            started,
            sony,
            SONY_LINES,
        );
        assert!(
            turned(&first),
            "the engine back in front takes the poses again"
        );
    }

    /// The silence is read before the line that ends it: a status naming
    /// the device of a stream resumed after the stale delay is the first
    /// name of the new session, so another device named next is another
    /// session, whose captures are not combined with this one's.
    #[test]
    fn a_name_given_after_a_silent_gap_is_the_first_of_the_new_session() {
        let (supervisor, control, tx, reader) = fed_engine();
        let device = || control.head_tracker_status().device.clone();
        tx.send(receiving("\"A\"")).unwrap();
        tx.send(POSE.to_vec()).unwrap();
        until("the first pose", || supervisor.helper_poses_read() == 1);
        std::thread::sleep(STREAM_GAP + Duration::from_millis(20));
        // A announces itself before its resumed pose.
        tx.send(receiving("\"A\"")).unwrap();
        tx.send(POSE.to_vec()).unwrap();
        until("the resumed pose", || supervisor.helper_poses_read() == 2);
        capture_front(&control);
        assert_eq!(calibration_step(&control), 1);
        tx.send(receiving("\"B\"")).unwrap();
        until("the name B", || device().as_deref() == Some("B"));
        assert_eq!(
            calibration_step(&control),
            0,
            "B is another device than the A this session was named after"
        );
        drop(tx);
        reader.join().unwrap();
    }

    /// An engine captures only from a pose delivered to it while it is the
    /// active one. A handover to another engine ends what the one left
    /// behind had (its sample and its partial calibration), and a pose a
    /// reader picked it for before the handover is refused after it; back
    /// in front (the newer engine detached), it needs a pose of its own
    /// again before a recenter or a calibration step.
    #[test]
    fn an_engine_left_behind_captures_only_from_poses_delivered_to_it_afterwards() {
        let (supervisor, first, tx, reader) = fed_engine();
        let sony = spec(HeadTrackingSource::Sony);
        let front = renderer::binaural::CalibrationStep::Front;
        let no_sample = |control: &RendererControl| {
            let mut live = control.live.write();
            let tracking = &mut live.binaural.tracking;
            tracking.last_raw.is_none()
                && tracking.recenter().is_err()
                && tracking.calibrate(front).is_err()
        };
        tx.send(receiving("\"A\"")).unwrap();
        tx.send(POSE.to_vec()).unwrap();
        until("the first engine's pose", || {
            supervisor.helper_poses_read() == 1
        });
        capture_front(&first);
        assert_eq!(calibration_step(&first), 1);
        let before = supervisor.shared.lock().session;

        let (second, _, publisher) = engine(&sony);
        let second_id = supervisor.attach(Arc::clone(&second), Some(publisher), Some(sony));
        assert_eq!(calibration_step(&first), 0, "its partial calibration ends");
        assert!(no_sample(&first), "its sample is forgotten");
        // A pose picked for it before the handover, committed after.
        let late = renderer::binaural::HeadPose::from_quat(0.0, 0.0, 0.38268343, 0.9238795);
        assert!(!super::super::ingest_helper_pose(
            &first, sony, before, late
        ));
        assert!(
            no_sample(&first),
            "a pose of the delivery before is refused"
        );

        tx.send(POSE.to_vec()).unwrap();
        until("the second engine's pose", || {
            second.live.read().binaural.tracking.last_raw.is_some()
        });
        supervisor.detach(second_id);
        assert!(no_sample(&first), "back in front, nothing of its own yet");
        tx.send(POSE.to_vec()).unwrap();
        until("a pose delivered to it", || {
            supervisor.helper_poses_read() == 3
        });
        capture_front(&first);
        assert_eq!(calibration_step(&first), 1);
        drop(tx);
        reader.join().unwrap();
    }
}
