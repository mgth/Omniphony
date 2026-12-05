//! Head-tracker hardware through the `omniphony-tracker` helper.
//!
//! Tracker hardware (the Waves Nx over Bluetooth LE, Sony's Head Tracker app
//! over its local UDP port) stays out of the engine's address space: a
//! separate executable talks to it and prints poses on its stdout. The
//! engine launches and supervises that helper itself, so head tracking works
//! in a plain player with no Studio running — which is why this lives in the
//! engine, owned by [`crate::Engine`], the one type both hosts (the `orender`
//! CLI and the `liborender` FFI library) run, and does not depend on the OSC
//! server being enabled.
//!
//! - [`protocol`]: the helper's stdout lines (`P x y z w`, `S {json}`).
//! - [`resolve`]: where the helper executable is looked for.
//! - [`protection`]: whether a service may trust the helper installed next
//!   to it (its permissions).
//! - [`supervisor`]: spawning, reading, restarting and reaping the helper.
//!
//! The OSC source (`render.binaural.head_tracking.source: osc`, the default)
//! costs one parked thread (the supervisor's, started when the first engine
//! is built) and nothing is spawned until a helper source is selected while
//! the output is binaural. The per-frame check ([`EngineLink::sync`]) is one
//! lock-free load of the live params and the comparison of one integer, the
//! helper options' revision (`HeadTracking::helper_revision`, bumped by the
//! live params' writers whenever the source, the Sony port, the helper path
//! or the output mode changes); a change costs the render thread an unpark,
//! and the supervisor thread does the rest (re-reading the options,
//! locking, spawning). The supervisor records the revision it applied and
//! checks it again after every start or stop, so an edit made while it was
//! busy is never hidden, even one that returned to an earlier value.
//!
//! A host that yields the tracker to another process (the CLI renderer
//! entering standby for a player) withdraws its request with
//! [`EngineLink::standby`]: its helper stops at once, without the handoff
//! linger, so the player's helper can take the device or port, and
//! [`EngineLink::resume`] asks for it again, re-reading the options. An
//! engine whose drop hands the OSC port back to such a standby renderer
//! (`crate::Engine`'s drop) yields its helper the same way first, so the
//! resumed renderer finds the device or port free instead of waiting out
//! the linger meant for the next engine of a track change.
//!
//! Poses from the helper and from OSC go through the same recenter,
//! calibration and smoothing ([`ingest_osc_pose`], [`ingest_helper_pose`]).
//! While a helper source is selected OSC poses on the configured address are
//! ignored (`HeadTracking::accepts_osc`), and a helper's poses are ingested
//! only while the live params call for that helper ([`helper_wanted`]), so
//! two sources never fight over the head — also between an option change
//! and the next rendered frame, which stops the helper.

pub mod protection;
pub mod protocol;
pub mod resolve;
pub mod supervisor;

use renderer::binaural::HeadPose;
use renderer::live_params::{LiveParams, OutputMode, RendererControl};
use std::sync::{Arc, OnceLock};

pub use supervisor::{
    HelperSpec, Notifier, PosePublisher, Supervisor, SupervisorConfig, helper_args,
};

/// Feed the orientation of an OSC message on `addr` to the live head pose:
/// the recenter, axis calibration and smoothing of `HeadTracking::ingest`,
/// which a helper's poses go through too ([`ingest_helper_pose`]). Ingested only
/// if that is the tracking address while the OSC source is selected. Returns
/// whether it was. As for a helper's pose, the check and the commit are one
/// write section, so no pose of the stream before lands after an option
/// change; a refused one takes no copy of the params.
///
/// The moving pose rides the dedicated ~30 Hz `/state/head_pose` channel;
/// the full live-state bundle only needs to go out when the *stream*
/// (re)starts, so Studio's tracking gate arms from a snapshot that carries a
/// valid pose. Bumping it per packet — even throttled — kept the entire
/// state bundle rebroadcasting for as long as the tracker ran, and every
/// idle client re-applied an unchanged snapshot.
pub fn ingest_osc_pose(ctrl: &RendererControl, addr: &str, values: &[f32]) -> bool {
    {
        let mut live = ctrl.live.write();
        if !live.binaural.tracking.accepts_osc(addr) {
            return false;
        }
        let Some(raw) = live.binaural.tracking.format.parse(values) else {
            return false;
        };
        ingest_into(&mut live, raw);
    }
    note_packet(ctrl);
    true
}

/// [`ingest_osc_pose`] for a pose from the helper started for `spec`: ingested
/// only if the live params still call for that very helper — a helper
/// source with these options ([`HelperSpec::matches`]) and the binaural
/// output, the condition [`EngineLink::sync`] starts it on. Returns whether
/// was. A pose of a session that is over ([`end_helper_sessions`]) is refused.
///
/// The live params, not the request [`EngineLink::sync`] last made, decide:
/// that request only follows the options at the next rendered frame, and a
/// paused player renders none, so the helper keeps running until then. The
/// check and the commit are one write section, which an option change waits
/// for, so no pose lands after the change. A refused pose takes no copy of
/// the params (a write guard only read through publishes nothing).
pub fn ingest_helper_pose(
    ctrl: &RendererControl,
    spec: &HelperSpec,
    session: u64,
    raw: HeadPose,
) -> bool {
    {
        let mut live = ctrl.live.write();
        if !helper_wanted(&live, spec) || session < live.binaural.tracking.helper_session {
            return false;
        }
        ingest_into(&mut live, raw);
    }
    note_packet(ctrl);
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

/// Whether `live` calls for the helper `spec` names (allocation-free).
pub fn helper_wanted(live: &LiveParams, spec: &HelperSpec) -> bool {
    live.binaural.output_mode == OutputMode::Binaural && spec.matches(&live.binaural.tracking)
}

fn ingest_into(live: &mut LiveParams, raw: HeadPose) {
    let current = live.binaural.head_pose;
    live.binaural.head_pose =
        live.binaural
            .tracking
            .ingest(raw, current, std::time::Instant::now());
}

/// After a pose: bump the live state when the stream (re)starts (see
/// [`ingest_osc_pose`]). Called once the write guard is dropped.
fn note_packet(ctrl: &RendererControl) {
    static LAST_PACKET_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    const STREAM_RESUME_GAP_MS: u64 = 2_000;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last = LAST_PACKET_MS.swap(now_ms, std::sync::atomic::Ordering::Relaxed);
    if last == 0 || now_ms.saturating_sub(last) >= STREAM_RESUME_GAP_MS {
        ctrl.bump_live_state();
    }
}

/// How long the process-wide supervisor keeps a helper running after the
/// last engine let go of it. A player builds a new engine at every track
/// change; a tracker that reconnects over Bluetooth at each one would leave
/// the start of every track untracked.
const ENGINE_HANDOFF_LINGER: std::time::Duration = std::time::Duration::from_secs(5);

/// The process-wide supervisor every [`crate::Engine`] attaches to. Created
/// on first use; its thread starts only when a helper is first wanted. It
/// is never shut down: at process exit the helper's stdin closes with the
/// process, and the helper exits on that EOF. Since its threads outlive the
/// last engine, the library they run in is pinned in memory
/// ([`resolve::pin_module`]): a host may unload it after that engine.
pub fn global() -> &'static Supervisor {
    static GLOBAL: OnceLock<Supervisor> = OnceLock::new();
    GLOBAL.get_or_init(|| {
        if !resolve::pin_module() {
            log::debug!("head tracker: the engine's module could not be pinned in memory");
        }
        Supervisor::new(SupervisorConfig {
            linger: ENGINE_HANDOFF_LINGER,
            ..SupervisorConfig::default()
        })
    })
}

/// The helper `live` calls for: a helper source with the binaural output,
/// `None` otherwise. Allocates (the spec owns its path): control side and
/// supervisor thread only.
pub fn wanted_spec(live: &LiveParams) -> Option<HelperSpec> {
    if live.binaural.output_mode != OutputMode::Binaural {
        return None;
    }
    HelperSpec::from_tracking(&live.binaural.tracking)
}

/// One engine's tie to a supervisor.
///
/// Everything that locks, allocates or starts a thread happens on the
/// control side: [`new`](Self::new) (engine construction) attaches the
/// engine with the helper its options call for and makes sure the
/// supervisor thread runs; [`standby`](Self::standby) and
/// [`resume`](Self::resume) yield and take back the tracker. The per-frame
/// [`sync`](Self::sync) only compares the helper options' revision with the
/// one it last saw and, on a change, unparks the supervisor thread
/// ([`Notifier`]), which re-reads the options and does the rest.
pub struct EngineLink {
    supervisor: &'static Supervisor,
    control: Arc<RendererControl>,
    id: u64,
    notifier: Notifier,
    /// The helper options' revision last seen by [`sync`](Self::sync) (or
    /// at attach).
    sent: u64,
}

impl EngineLink {
    /// Attach an engine to `supervisor`, wanting the helper its live
    /// options call for now. Locks and may start the supervisor thread:
    /// not for the audio path.
    pub fn new(supervisor: &'static Supervisor, control: Arc<RendererControl>) -> Self {
        let (id, sent, notifier) = supervisor.attach_engine(Arc::clone(&control), None);
        Self {
            supervisor,
            control,
            id,
            notifier,
            sent,
        }
    }

    /// How helper poses reach the OSC clients' `/state/head_pose` channel
    /// (set when the engine's OSC server starts).
    pub fn set_pose_publisher(&mut self, publisher: Option<PosePublisher>) {
        self.supervisor.set_publisher(self.id, publisher);
    }

    /// Follow the live params: have the supervisor run the helper the
    /// head-tracking options call for, or none. Called once per rendered
    /// frame: a lock-free load of the live params and the comparison of
    /// one integer, whatever the options hold (the helper path is
    /// unbounded; it is compared on the writer's side); on a change, an
    /// unpark. No lock, no allocation, no thread start.
    pub fn sync(&mut self) {
        let revision = self.control.live.read().binaural.tracking.helper_revision;
        if revision != self.sent {
            self.sent = revision;
            self.notifier.notify();
        }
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
    use renderer::binaural::{HeadTrackingSource, HelperState};
    use std::time::Duration;

    /// The render thread's `sync` never waits on the supervisor: with its
    /// lock held elsewhere, a frame that turns a helper on, changes its port
    /// or turns it off still returns at once. The supervisor follows once
    /// the lock is free.
    #[test]
    fn sync_takes_no_supervisor_lock() {
        let supervisor: &'static Supervisor =
            Box::leak(Box::new(Supervisor::new(SupervisorConfig::default())));
        let control = renderer::test_support::fixture_control();
        {
            let mut live = control.live.write();
            live.binaural.output_mode = OutputMode::Binaural;
            live.binaural.tracking.source = HeadTrackingSource::Osc;
        }
        let mut link = EngineLink::new(supervisor, Arc::clone(&control));

        let held = supervisor.lock_for_test();
        let (tx, rx) = std::sync::mpsc::channel();
        let frames = {
            let control = Arc::clone(&control);
            std::thread::spawn(move || {
                let mut frame = |change: &dyn Fn(&mut LiveParams)| {
                    change(&mut control.live.write());
                    link.sync();
                    link.sync();
                };
                frame(&|live| live.binaural.tracking.source = HeadTrackingSource::Sony);
                frame(&|live| live.binaural.tracking.sony_port = 4251);
                frame(&|live| live.binaural.tracking.source = HeadTrackingSource::Nx);
                tx.send(()).unwrap();
                link
            })
        };
        assert!(
            rx.recv_timeout(Duration::from_secs(5)).is_ok(),
            "sync waited on the supervisor's lock"
        );
        drop(held);
        let link = frames.join().unwrap();

        // The supervisor caught up with the last options: the Nx helper,
        // missing here.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while control.head_tracker_status().state != HelperState::Missing {
            assert!(
                std::time::Instant::now() < deadline,
                "{:?}",
                control.head_tracker_status()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(link);
        supervisor.shutdown();
    }
}
