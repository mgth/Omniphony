//! Head-tracker hardware through the `omniphony-tracker` helper.
//!
//! Tracker hardware (the Waves Nx over Bluetooth LE, Sony's Head Tracker app
//! over its local UDP port) stays out of the engine's address space: a
//! separate executable talks to it and prints poses on its stdout. The
//! engine launches and supervises that helper itself, so head tracking works
//! in a plain player with no Studio running, which is why this lives in the
//! engine, owned by [`crate::Engine`], the one type both hosts (the `orender`
//! CLI and the `liborender` FFI library) run, and does not depend on the OSC
//! server being enabled.
//!
//! - [`protocol`]: the helper's stdout lines (`P x y z w`, `S {json}`).
//! - [`resolve`]: where the helper executable is looked for.
//! - [`supervisor`]: spawning, reading, restarting and reaping the helper.
//!
//! The OSC source (`render.binaural.head_tracking.source: osc`, the default)
//! costs nothing: no thread is started, and the render thread does no
//! head-tracker work at all. The supervisor's thread starts the first time
//! an engine's options call for a helper (a helper source with the binaural
//! output), on the control side: at the engine's construction, or on the
//! write of the live params that selects one. Every write that changes the
//! helper the options call for (`HeadTracking::helper_selection`, kept by
//! the live cell) wakes the supervisor thread from the writer's thread, once
//! the write is published ([`EngineLink::new`] sets that up), and the thread
//! re-reads the options and does the rest: locking, spawning, stopping.
//!
//! A host that yields the tracker to another process (the CLI renderer
//! entering standby for a player) withdraws its request with
//! [`EngineLink::standby`]: its helper stops at once, without the handoff
//! linger, so the player's helper can take the device or port, and
//! [`EngineLink::resume`] asks for it again, re-reading the options. An
//! engine whose drop hands the OSC port back to such a standby renderer
//! (`crate::Engine`'s drop) yields its helper the same way first.
//!
//! Poses from the helper and from OSC go through the same recenter,
//! calibration and smoothing ([`ingest_osc_pose`], [`ingest_helper_pose`]).
//! While a helper source is selected OSC poses on the configured address are
//! ignored (`HeadTracking::accepts_osc`), and a helper's poses are ingested
//! only while the live params call for that helper, so two sources never
//! fight over the head, also between an option change and the moment the
//! supervisor stops the helper.

pub mod protocol;
pub mod resolve;
pub mod supervisor;

use renderer::binaural::HeadPose;
use renderer::live_params::{LiveParams, RendererControl};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Poses this far apart are two streams, from OSC or from a helper: the
/// stream is said to (re)start (the live-state bundle goes out again, see
/// [`ingest_osc_pose`]), and the helper's poses after such a silence are
/// another session whatever it says. The helper reports its stream `stale`
/// after 2 s; the margin covers what its lines take to be read, so that the
/// engine's clock never cuts a stream the helper's own counts as one. One
/// threshold, on a monotonic clock. The live-state bump is judged per engine
/// (the last packet its tracking took in: two engines, or OSC and a helper,
/// never share it); the cut of a helper's session, per reader (the last pose
/// line it read).
pub(crate) const STREAM_GAP: Duration = Duration::from_millis(2250);

pub use supervisor::{HelperSpec, PosePublisher, Supervisor, SupervisorConfig, helper_args};

/// Feed the orientation of an OSC message on `addr` to the live head pose:
/// the recenter, axis calibration and smoothing of `HeadTracking::ingest`,
/// which a helper's poses go through too ([`ingest_helper_pose`]). Ingested
/// only if that is the tracking address while the OSC source is selected.
/// Returns whether it was. The check, the decoding and the commit are one
/// write section, so no pose of the stream before lands after an option
/// change; a refused one takes no copy of the params.
///
/// The moving pose rides the dedicated ~30 Hz `/state/head_pose` channel;
/// the full live-state bundle only needs to go out when the *stream*
/// (re)starts, so Studio's tracking gate arms from a snapshot that carries a
/// valid pose. Bumping it per packet, even throttled, kept the entire state
/// bundle rebroadcasting for as long as the tracker ran, and every idle
/// client re-applied an unchanged snapshot.
///
/// `parse` decodes the message's arguments in the given format (the one in
/// force inside the write section); `None` refuses the message.
pub fn ingest_osc_pose(
    ctrl: &RendererControl,
    addr: &str,
    parse: impl FnOnce(renderer::binaural::HeadTrackingFormat) -> Option<HeadPose>,
) -> bool {
    let resumed = {
        let mut live = ctrl.live.write();
        if !live.binaural.tracking.accepts_osc(addr) {
            return false;
        }
        let Some(raw) = parse(live.binaural.tracking.format) else {
            return false;
        };
        ingest_into(&mut live, raw)
    };
    if resumed {
        ctrl.bump_live_state();
    }
    true
}

/// [`ingest_osc_pose`] for a pose of `session` from the helper started for
/// `spec`: ingested only if the live params still call for that very helper
/// (a helper source with these options and the binaural output) and the
/// session is not over ([`end_helper_sessions`]). Returns whether it was.
///
/// The live params, not the request the supervisor last recorded, decide:
/// that request only follows the options once the supervisor thread has
/// re-read them. The check and the commit are one write section, which an
/// option change waits for, so no pose lands after the change. A refused
/// pose takes no copy of the params.
pub fn ingest_helper_pose(
    ctrl: &RendererControl,
    spec: HelperSpec,
    session: u64,
    raw: HeadPose,
) -> bool {
    let resumed = {
        let mut live = ctrl.live.write();
        if live.binaural.wanted_helper() != Some(spec)
            || session < live.binaural.tracking.helper_session
        {
            return false;
        }
        ingest_into(&mut live, raw)
    };
    if resumed {
        ctrl.bump_live_state();
    }
    true
}

/// Tell an engine that the helper sessions before `session` are over: no
/// recenter or calibration step may use their samples, and none of their
/// poses lands after this. Clients are told when that interrupts a
/// calibration.
pub fn end_helper_sessions(ctrl: &RendererControl, session: u64) {
    let interrupted = {
        let mut live = ctrl.live.write();
        if session <= live.binaural.tracking.helper_session {
            return;
        }
        let tracking = &mut live.binaural.tracking;
        let before = tracking.calibration.step();
        tracking.end_helper_sessions(session);
        before != tracking.calibration.step()
    };
    if interrupted {
        ctrl.bump_live_state();
    }
}

/// Take `raw` in; returns whether it (re)starts the stream: the first
/// packet this engine's tracking takes in since its samples were last
/// forgotten, or one after [`STREAM_GAP`] of silence. The caller bumps the
/// live state then, once the write guard is dropped.
fn ingest_into(live: &mut LiveParams, raw: HeadPose) -> bool {
    let now = Instant::now();
    let resumed = live
        .binaural
        .tracking
        .last_packet
        .is_none_or(|last| now.saturating_duration_since(last) >= STREAM_GAP);
    let current = live.binaural.head_pose;
    live.binaural.head_pose = live.binaural.tracking.ingest(raw, current, now);
    resumed
}

/// How long the process-wide supervisor keeps a helper running after the
/// last engine let go of it. A player builds a new engine at every track
/// change; a tracker that reconnects over Bluetooth at each one would leave
/// the start of every track untracked.
const ENGINE_HANDOFF_LINGER: Duration = Duration::from_secs(5);

/// Set once standalone `orender` runs as a Windows service.
static HELPER_LAUNCHES_REFUSED: AtomicBool = AtomicBool::new(false);

/// What a refused launch publishes (state `error`).
pub const SERVICE_REFUSAL: &str =
    "the tracker helper is not started when orender runs as a Windows service";

/// Never start a helper in this process from now on: called by standalone
/// `orender` when it runs as a Windows service. The service runs on its own
/// account (`NT SERVICE\omniphony-renderer`), not one of those that reach its
/// control port, and the helper lookup ([`resolve`]) searches places those
/// accounts may write (`PATH`, the per-user engine directory): a helper
/// source selected there is reported as an error instead of run.
pub fn refuse_helper_launches() {
    HELPER_LAUNCHES_REFUSED.store(true, Ordering::Relaxed);
}

pub(crate) fn helper_launches_refused() -> bool {
    HELPER_LAUNCHES_REFUSED.load(Ordering::Relaxed)
}

/// The process-wide supervisor every [`crate::Engine`] attaches to. Created
/// on first use; its thread starts only when a helper is first wanted. It
/// is never shut down: at process exit the helper's stdin closes with the
/// process, and the helper exits on that EOF. Since its threads outlive the
/// last engine, the library they run in is pinned in memory when the first
/// one starts ([`resolve::pin_module`]): a host may unload it after that
/// engine. With the OSC source, nothing is pinned.
pub fn global() -> &'static Supervisor {
    static GLOBAL: OnceLock<Supervisor> = OnceLock::new();
    GLOBAL.get_or_init(|| {
        Supervisor::new(SupervisorConfig {
            linger: ENGINE_HANDOFF_LINGER,
            ..SupervisorConfig::default()
        })
    })
}

/// One engine's tie to a supervisor. Everything it does is on the control
/// side; the render thread never touches it.
pub struct EngineLink {
    supervisor: &'static Supervisor,
    id: u64,
}

impl EngineLink {
    /// Attach an engine to `supervisor`, wanting the helper its live
    /// options call for now, and have every later write that changes that
    /// helper wake the supervisor (or start its thread, the first time one
    /// is wanted). Locks and may start the supervisor thread: not for the
    /// audio path.
    pub fn new(supervisor: &'static Supervisor, control: Arc<RendererControl>) -> Self {
        // Set before the attach, so that no write between the two goes
        // unnoticed: a write either sees the watch or is published before
        // `set_on_published` returns (it waits on the cell's writer mutex),
        // a wake before the attach finds nothing to do, and the attach
        // reads the options under the supervisor's lock, after it. Never
        // called while holding a write of `control.live`, which it would
        // wait on. One watch per control: a later
        // engine on the same control is followed through the first one's,
        // which wakes the same process-wide supervisor in production.
        let watching = control.live.set_on_published(
            |before, after| {
                before.binaural.tracking.helper_selection
                    != after.binaural.tracking.helper_selection
            },
            move || supervisor.options_changed(),
        );
        if !watching {
            log::debug!("head tracker: the live params already have a watch");
        }
        let id = supervisor.attach_engine(control, None);
        Self { supervisor, id }
    }

    /// How helper poses reach the OSC clients' `/state/head_pose` channel
    /// (set when the engine's OSC server starts).
    pub fn set_pose_publisher(&mut self, publisher: Option<PosePublisher>) {
        self.supervisor.set_publisher(self.id, publisher);
    }

    /// Yield the tracker to another process (the host stands by for a
    /// player): the helper is stopped now, without the handoff linger,
    /// unless a later engine of this process wants it, and this returns
    /// once it is gone. Control side; it blocks for up to the helper's stop.
    pub fn standby(&mut self) {
        self.supervisor.release(self.id);
    }

    /// Take the tracker back after [`standby`](Self::standby): the helper
    /// the live options call for now is requested again, whatever changed
    /// during the standby.
    pub fn resume(&mut self) {
        self.supervisor.reacquire(self.id);
    }
}

impl Drop for EngineLink {
    fn drop(&mut self) {
        self.supervisor.detach(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use renderer::binaural::HeadTrackingSource;
    use renderer::live_params::OutputMode;

    /// A stream (re)starts per engine, on a monotonic clock: the first pose
    /// an engine takes in sends its live state out, also while another
    /// engine is receiving, and so does a pose after [`STREAM_GAP`] of
    /// silence on that engine; poses closer together do not, from OSC or
    /// from a helper alike (one threshold for both).
    #[test]
    fn a_stream_restart_is_noticed_per_engine() {
        let engine = || {
            let control = renderer::test_support::fixture_control();
            {
                let mut live = control.live.write();
                live.binaural.output_mode = OutputMode::Binaural;
                live.binaural.tracking.source = HeadTrackingSource::Osc;
                live.binaural.tracking.address = Some(Arc::from("/head"));
            }
            control
        };
        let (a, b) = (engine(), engine());
        // A quaternion `[x, y, z, w]`, read as one by the default format.
        let values = [0.0, 0.0, 0.0, 1.0];
        let osc = |control: &RendererControl| {
            let before = control.live_state_generation();
            assert!(ingest_osc_pose(control, "/head", |format| format.parse(&values)));
            control.live_state_generation() != before
        };
        assert!(osc(&a), "the first pose starts a's stream");
        assert!(!osc(&a), "the next one continues it");
        assert!(osc(&b), "b's stream is its own, a's does not hide it");
        assert!(!osc(&a));

        // A silence of STREAM_GAP, on a's clock alone.
        let silent = Instant::now().checked_sub(STREAM_GAP).unwrap();
        a.live.write().binaural.tracking.last_packet = Some(silent);
        assert!(osc(&a), "a pose after the silence restarts it");
        assert!(!osc(&b));

        // The helper source uses the same threshold.
        let pose = HeadPose::identity();
        a.live.write().binaural.tracking.source = HeadTrackingSource::Nx;
        a.live.write().binaural.tracking.last_packet = Some(Instant::now());
        let nx = a.live.read().binaural.wanted_helper().unwrap();
        let helper = |control: &RendererControl| {
            let before = control.live_state_generation();
            assert!(ingest_helper_pose(control, nx, u64::MAX, pose));
            control.live_state_generation() != before
        };
        assert!(!helper(&a), "within the gap: the same stream");
        a.live.write().binaural.tracking.last_packet = Some(silent);
        assert!(helper(&a), "after it: another");
    }

    /// The OSC source costs no thread: an engine attached with it, and
    /// every write that leaves the source on OSC (the address, the Sony
    /// port, the output mode), start none, up to the engine's drop.
    #[test]
    fn the_osc_source_starts_no_thread() {
        let supervisor: &'static Supervisor =
            Box::leak(Box::new(Supervisor::new(SupervisorConfig::default())));
        let control = renderer::test_support::fixture_control();
        control.live.write().binaural.output_mode = OutputMode::Binaural;
        let link = EngineLink::new(supervisor, Arc::clone(&control));
        let writes: [&dyn Fn(&mut LiveParams); 4] = [
            &|live| live.binaural.tracking.address = Some(Arc::from("/head")),
            &|live| live.binaural.tracking.sony_port = 4251,
            &|live| live.binaural.output_mode = OutputMode::SpeakerArray,
            &|live| live.binaural.output_mode = OutputMode::Binaural,
        ];
        for write in writes {
            write(&mut control.live.write());
            assert!(!supervisor.thread_started());
        }
        // A helper source with the speakers wants no helper either.
        {
            let mut live = control.live.write();
            live.binaural.output_mode = OutputMode::SpeakerArray;
            live.binaural.tracking.source = HeadTrackingSource::Sony;
        }
        assert!(!supervisor.thread_started());
        drop(link);
        supervisor.shutdown();
        assert!(!supervisor.thread_started());
    }

    /// A write of the live params that leaves the helper alone (all but a
    /// change of source, Sony port or output mode under a helper source)
    /// never waits on the supervisor: the render thread's own rare writes
    /// run the watch too.
    #[test]
    fn a_write_that_leaves_the_helper_alone_never_waits_on_the_supervisor() {
        let supervisor: &'static Supervisor =
            Box::leak(Box::new(Supervisor::new(SupervisorConfig::default())));
        let control = renderer::test_support::fixture_control();
        let _link = EngineLink::new(supervisor, Arc::clone(&control));
        let held = supervisor.lock_for_test();
        let (tx, rx) = std::sync::mpsc::channel();
        let writer = {
            let control = Arc::clone(&control);
            std::thread::spawn(move || {
                control.live.write().binaural.tracking.smoothing = 0.5;
                control.live.write().binaural.tracking.sony_port = 4251;
                if let Some(mut live) = control.live.try_write() {
                    live.binaural.head_pose = HeadPose::identity();
                }
                tx.send(()).unwrap();
            })
        };
        assert!(
            rx.recv_timeout(Duration::from_secs(5)).is_ok(),
            "a write waited on the supervisor's lock"
        );
        drop(held);
        writer.join().unwrap();
    }
}

/// A folder of its own for one test that writes files.
///
/// Its name carries the process id and a per-process counter, so two test
/// runs at once (two `cargo test` of the same build, or the same test
/// binary run twice) never share a folder: one run never removes or
/// rewrites the files another is checking. It is created next to the test
/// binary, on the build's disk, and removed when dropped, also when the test
/// panics.
#[cfg(test)]
pub(crate) struct ScratchDir(std::path::PathBuf);

#[cfg(test)]
impl ScratchDir {
    pub(crate) fn new(name: &str) -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!(
                "{name}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
        // A folder left by an earlier process that had this id.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.0
    }
}

#[cfg(test)]
impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod scratch_tests {
    use super::ScratchDir;

    /// Two folders asked for under one name are distinct, exist while held,
    /// and are gone once dropped.
    #[test]
    fn each_scratch_dir_is_its_own_and_removed_on_drop() {
        let (a, b) = (
            ScratchDir::new("orender-scratch"),
            ScratchDir::new("orender-scratch"),
        );
        assert_ne!(a.path(), b.path());
        assert!(a.path().is_dir() && b.path().is_dir());
        let (pa, pb) = (a.path().to_path_buf(), b.path().to_path_buf());
        drop((a, b));
        assert!(!pa.exists() && !pb.exists());
    }
}
