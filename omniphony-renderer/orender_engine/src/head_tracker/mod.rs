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
//! - [`supervisor`]: spawning, reading, restarting and reaping the helper.
//!
//! The OSC source (`render.binaural.head_tracking.source: osc`, the default)
//! costs nothing new: no thread is started and nothing is spawned until a
//! helper source is selected while the output is binaural. The per-frame
//! check ([`EngineLink::sync`]) is one lock-free load of the live params.
//!
//! Poses from the helper and from OSC go through the same recenter,
//! calibration and smoothing ([`ingest_pose`], [`ingest_helper_pose`]).
//! While a helper source is selected OSC poses on the configured address are
//! ignored (`HeadTracking::accepts_osc`), and a helper's poses are ingested
//! only while the live params call for that helper ([`helper_wanted`]), so
//! two sources never fight over the head — also between an option change
//! and the next rendered frame, which stops the helper.

pub mod protocol;
pub mod resolve;
pub mod supervisor;

use renderer::binaural::HeadPose;
use renderer::live_params::{LiveParams, OutputMode, RendererControl};
use std::sync::{Arc, OnceLock};

pub use supervisor::{HelperSpec, PosePublisher, Supervisor, SupervisorConfig};

/// Feed one raw sensor orientation to the live head pose: the recenter,
/// axis calibration and smoothing of `HeadTracking::ingest`. Shared by the
/// OSC listener and the helper's reader thread.
///
/// The moving pose rides the dedicated ~30 Hz `/state/head_pose` channel;
/// the full live-state bundle only needs to go out when the *stream*
/// (re)starts, so Studio's tracking gate arms from a snapshot that carries a
/// valid pose. Bumping it per packet — even throttled — kept the entire
/// state bundle rebroadcasting for as long as the tracker ran, and every
/// idle client re-applied an unchanged snapshot.
pub fn ingest_pose(ctrl: &RendererControl, raw: HeadPose) {
    {
        let mut live = ctrl.live.write();
        ingest_into(&mut live, raw);
    }
    note_packet(ctrl);
}

/// [`ingest_pose`] for a pose from the helper started for `spec`: ingested
/// only if the live params still call for that very helper — a helper
/// source with these options ([`HelperSpec::matches`]) and the binaural
/// output, the condition [`EngineLink::sync`] starts it on. Returns whether
/// it was.
///
/// The live params, not the request [`EngineLink::sync`] last made, decide:
/// that request only follows the options at the next rendered frame, and a
/// paused player renders none, so the helper keeps running until then. The
/// check and the commit are one write section, which an option change waits
/// for, so no pose lands after the change. A refused pose takes no copy of
/// the params (a write guard only read through publishes nothing).
pub fn ingest_helper_pose(ctrl: &RendererControl, spec: &HelperSpec, raw: HeadPose) -> bool {
    {
        let mut live = ctrl.live.write();
        if !helper_wanted(&live, spec) {
            return false;
        }
        ingest_into(&mut live, raw);
    }
    note_packet(ctrl);
    true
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
/// [`ingest_pose`]). Called once the write guard is dropped.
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
/// process, and the helper exits on that EOF.
pub fn global() -> &'static Supervisor {
    static GLOBAL: OnceLock<Supervisor> = OnceLock::new();
    GLOBAL.get_or_init(|| {
        Supervisor::new(SupervisorConfig {
            linger: ENGINE_HANDOFF_LINGER,
            ..SupervisorConfig::default()
        })
    })
}

/// One engine's tie to a supervisor: what it last asked for, so the
/// per-frame [`sync`](Self::sync) only talks to the supervisor on a change.
pub struct EngineLink {
    supervisor: &'static Supervisor,
    control: Arc<RendererControl>,
    /// Attached sink id, once a helper was first wanted.
    id: Option<u64>,
    /// The spec last requested (`None`: no helper).
    sent: Option<HelperSpec>,
    /// Kept until the first attach, then handed to the supervisor.
    publisher: Option<PosePublisher>,
}

impl EngineLink {
    pub fn new(supervisor: &'static Supervisor, control: Arc<RendererControl>) -> Self {
        Self {
            supervisor,
            control,
            id: None,
            sent: None,
            publisher: None,
        }
    }

    /// How helper poses reach the OSC clients' `/state/head_pose` channel
    /// (set when the engine's OSC server starts).
    pub fn set_pose_publisher(&mut self, publisher: Option<PosePublisher>) {
        match self.id {
            Some(id) => self.supervisor.set_publisher(id, publisher),
            None => self.publisher = publisher,
        }
    }

    /// Follow the live params: request the helper the head-tracking options
    /// call for, or none. Called once per rendered frame; with the OSC source
    /// it is one lock-free load and two comparisons.
    pub fn sync(&mut self) {
        let live = self.control.live.read();
        let tracking = &live.binaural.tracking;
        let wanted =
            tracking.source.uses_helper() && live.binaural.output_mode == OutputMode::Binaural;
        if !wanted {
            if self.sent.is_none() {
                return;
            }
            drop(live);
            self.send(None);
            return;
        }
        if self
            .sent
            .as_ref()
            .is_some_and(|sent| sent.matches(tracking))
        {
            return;
        }
        let spec = HelperSpec::from_tracking(tracking);
        drop(live);
        self.send(spec);
    }

    fn send(&mut self, spec: Option<HelperSpec>) {
        self.sent = spec.clone();
        match self.id {
            Some(id) => self.supervisor.request(id, spec),
            None => {
                let control = Arc::clone(&self.control);
                self.id = Some(self.supervisor.attach(control, self.publisher.take(), spec));
            }
        }
    }
}

impl Drop for EngineLink {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.supervisor.detach(id);
        }
    }
}
