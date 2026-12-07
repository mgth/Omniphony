use anyhow::Result;
use rosc::{OscMessage, OscPacket};
use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use renderer::live_params::RendererControl;
use runtime_control::HostControlHandler;

mod client_registry;
mod decode;
mod dispatch;
mod export;
mod gaintable;
mod guard;
#[cfg(test)]
mod handoff_tests;
mod inbound;
mod measurement;
mod metadata_emit;
mod peer;
mod playout;
mod profiles;
mod recompute;
mod state_emit;
#[cfg(test)]
mod stream_tests;
mod telemetry;
mod transport;

pub use self::telemetry::MeterTimings;

use self::client_registry::OscClientRegistry;
use self::dispatch::{ControlOutcome, RealtimeSeqState, handle_control_message};
use self::export::{broadcast_live_state, send_live_state_to};
use self::gaintable::GaintableCache;
use self::peer::Peer;
use self::transport::{
    broadcast_string, ensure_send_buffer, flush_pending_logs, resolve_register_addr,
    send_buffered_logs_to_client, send_control_error, send_metering_state, send_raw_filtered,
};
use runtime_control::osc_contract;

/// Timeout after which a registered client (one that must heartbeat) is considered dead.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a starting instance waits for a yieldable holder of the OSC RX
/// port to shut down after `/omniphony/control/yield_port`. Generous on
/// purpose: the standby flushes its audio output and joins its threads before
/// the port is released.
const YIELD_REBIND_BUDGET: Duration = Duration::from_secs(5);

/// Poll interval while waiting for the RX port to free up after a yield request.
const YIELD_REBIND_POLL: Duration = Duration::from_millis(50);

/// Dynamic resume port advertised by a standby instance we displaced. When this
/// (port-taking) instance later releases the RX port — at `OscSender::Drop`,
/// e.g. mpv quitting — we send `/omniphony/control/resume` here so the standby
/// comes back. `None` until a `yield_port` reply carries it.
static RESUME_TARGET: Mutex<Option<u16>> = Mutex::new(None);

/// Send `/omniphony/control/yield_port` to the local holder of `rx_port` and,
/// briefly, listen for its reply advertising a dynamic resume port. A
/// standby-capable holder replies with [`STANDBY_RESUME_REPLY`] carrying the
/// port on which it will accept a later `resume`; we stash it in
/// [`RESUME_TARGET`]. A holder that just shuts down (older, or non-standby)
/// sends no reply — harmless.
fn send_yield_request(rx_port: u16) {
    let Ok(socket) = UdpSocket::bind("127.0.0.1:0") else {
        return;
    };
    let msg = OscMessage {
        addr: runtime_control::osc_contract::CONTROL_YIELD_PORT.to_string(),
        args: vec![],
    };
    if let Ok(bytes) = rosc::encoder::encode(&OscPacket::Message(msg)) {
        let _ = socket.send_to(&bytes, ("127.0.0.1", rx_port));
    }
    // Wait briefly for the standby's resume-port reply (point-to-point).
    let _ = socket.set_read_timeout(Some(Duration::from_millis(500)));
    let mut buf = [0u8; 256];
    if let Ok((len, _)) = socket.recv_from(&mut buf) {
        if let Ok((_, OscPacket::Message(reply))) = rosc::decoder::decode_udp(&buf[..len]) {
            if reply.addr == STANDBY_RESUME_REPLY {
                if let Some(rosc::OscType::Int(port)) = reply.args.first() {
                    if let Ok(port) = u16::try_from(*port) {
                        *RESUME_TARGET.lock().unwrap() = Some(port);
                        log::info!("standby holder will resume on port {port}");
                    }
                }
            }
        }
    }
}

/// Send `/omniphony/control/resume` to the standby port we recorded when we took
/// the RX port over, so the displaced standby re-acquires it. Called as this
/// instance releases the port (mpv quit / `orender_destroy`).
fn send_resume_to_standby() {
    let target = RESUME_TARGET.lock().unwrap().take();
    let Some(port) = target else { return };
    let Ok(socket) = UdpSocket::bind("127.0.0.1:0") else {
        return;
    };
    let msg = OscMessage {
        addr: runtime_control::osc_contract::CONTROL_RESUME.to_string(),
        args: vec![],
    };
    if let Ok(bytes) = rosc::encoder::encode(&OscPacket::Message(msg)) {
        let _ = socket.send_to(&bytes, ("127.0.0.1", port));
        log::info!("resume sent to standby on port {port}");
    }
}

/// Point-to-point reply address: a standby-capable instance answers a
/// `yield_port` with this, carrying the dynamic UDP port (Int) on which it will
/// listen for `/omniphony/control/resume`. Both sides live in this crate.
pub(crate) const STANDBY_RESUME_REPLY: &str = osc_contract::YIELD_RESUME_PORT;

/// Dynamic resume socket allocated by the yield handler when this instance is
/// asked to stand by. The render loop's standby path takes it to listen for
/// `CONTROL_RESUME` (and it is what frees once we re-acquire the RX port).
static RESUME_SOCKET: Mutex<Option<UdpSocket>> = Mutex::new(None);

/// Allocate the dynamic resume port for a standby handoff and stash its socket.
/// Returns the chosen port so the yield handler can advertise it to the
/// requester (mpv). The socket is non-blocking so the standby listener can poll.
pub(crate) fn prepare_standby_resume_port() -> Option<u16> {
    let sock = UdpSocket::bind("127.0.0.1:0").ok()?;
    sock.set_nonblocking(true).ok()?;
    let port = sock.local_addr().ok()?.port();
    *RESUME_SOCKET.lock().unwrap() = Some(sock);
    Some(port)
}

/// Reservation socket from [`negotiate_rx_port`]: keeps the RX port HELD
/// between the pre-flight negotiation and the real listener bind. Without it
/// the port would sit free during the whole engine build (bridge load, table
/// generation — seconds), long enough for Studio's auto-start watchdog to
/// probe it, spawn a fresh standby, and have that standby steal the
/// live-state sidecar meant for this instance.
static PORT_RESERVATION: Mutex<Option<(u16, UdpSocket)>> = Mutex::new(None);

/// Stop-flag of the OSC listener currently bound in THIS process. A successor
/// engine built while the old one is still alive — mpv switching audio tracks
/// creates the new track's engine before tearing the old one down — signals it
/// to drop the port directly, instead of the multi-second UDP yield wait that a
/// same-process, non-`--osc-yield` holder would just ignore (the cause of the
/// seconds-long stall on track change). External standby holders live in another
/// process and are handled by the UDP yield dance below, untouched.
static LOCAL_RX_RELEASE: Mutex<Option<Arc<LocalRelease>>> = Mutex::new(None);

/// How long to wait for the local listener to notice its stop-flag, exit,
/// hand its unsaved live state over (one config write, only when there is
/// something unsaved) and drop its socket (its read timeout is 200 ms). Far
/// below [`YIELD_REBIND_BUDGET`].
const LOCAL_RELEASE_GRACE: Duration = Duration::from_millis(800);

/// What a successor in this process reaches of the listener it replaces: the
/// listener's stop flag, and the handoff of what that listener accepted.
///
/// The successor reads its configuration as soon as it holds the port, while
/// the engine it replaces is still alive (mpv creates the new track's engine
/// before it destroys the old one). So the handoff cannot wait for that
/// engine's `Drop`: the listener thread itself closes the guard gate and
/// writes the live sidecar before it lets go of the port, and the successor,
/// which polls the bind, cannot read before that.
struct LocalRelease {
    /// The listener's stop flag ([`OscSender::listener_stop`]).
    stop: Arc<AtomicBool>,
    /// Raised with `stop` by a same-process successor: the listener hands
    /// its live state over before it releases the port.
    handoff_requested: AtomicBool,
    /// Whether this listener's state has been handed over (or deliberately
    /// not, on a reload), held for the duration of the capture. One capture
    /// per listener: once its port went to someone else with the handoff,
    /// that someone owns the live state, and a later write by this sender (its
    /// teardown, a standby entered again after a resume that could not rebind)
    /// would put an older state on disk for whatever starts next. Re-armed
    /// only when the sender binds the port again for a new listener.
    handed_off: Mutex<bool>,
}

impl LocalRelease {
    fn new(stop: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            stop,
            handoff_requested: AtomicBool::new(false),
            handed_off: Mutex::new(false),
        })
    }

    /// Run `capture` unless this listener's state was already handed over,
    /// and count it as handed over from then on. Whoever comes second waits
    /// for the capture in progress: the listener thread does so before it
    /// releases the port.
    fn hand_off_once(&self, capture: impl FnOnce()) {
        let mut handed_off = self.handed_off.lock().unwrap_or_else(|e| e.into_inner());
        if !*handed_off {
            capture();
            *handed_off = true;
        }
    }

    /// The sender took its entry out of the registry to start a listener of
    /// its own: whatever a successor asked of the listener that is gone
    /// (its stop, its handoff) is not asked of the next one. Called under the
    /// registry's lock, after which no successor reaches these flags.
    fn withdraw_request(&self) {
        self.handoff_requested.store(false, Ordering::SeqCst);
        self.stop.store(false, Ordering::Release);
    }

    /// This sender holds the port again, for a new listener: whatever that
    /// one accepts is handed over when it gives the port up.
    fn rearm(&self) {
        *self.handed_off.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }

    #[cfg(test)]
    fn is_handed_off(&self) -> bool {
        *self.handed_off.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Bind the OSC RX socket. On `AddrInUse` with `request_yield`, ask the local
/// holder to yield (honoured only by `--osc-yield` instances) and poll for the
/// port to free up within `budget`. The non-conflict path is a single bind.
/// Releases this process's own port reservation first.
fn bind_rx_socket(
    rx_port: u16,
    request_yield: bool,
    budget: Duration,
) -> std::io::Result<UdpSocket> {
    {
        let mut reservation = PORT_RESERVATION.lock().unwrap();
        if reservation
            .as_ref()
            .is_some_and(|(port, _)| *port == rx_port)
        {
            *reservation = None;
        }
    }
    let first_err = match UdpSocket::bind(("0.0.0.0", rx_port)) {
        Ok(socket) => return Ok(socket),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && request_yield => e,
        Err(e) => return Err(e),
    };

    // Fast path for a same-process holder (mpv switching tracks: the old track's
    // engine still holds the port). It won't honour the UDP yield (not a
    // `--osc-yield` standby), so signal its listener to drop the port directly —
    // it exits within a poll and frees the port in ~250 ms instead of stalling
    // the new engine (and playback) for the full yield budget. The listener
    // hands its unsaved live state over before it lets go (`LocalRelease`),
    // so the caller may read its configuration as soon as this returns.
    let local_release = {
        let registry = LOCAL_RX_RELEASE.lock().unwrap();
        // Under the registry's lock: a sender restarting its own listener
        // takes its entry out and withdraws what was asked of it under the
        // same lock. The request before the stop flag, which the listener
        // reads first (`Release` here, `Acquire` there): a listener that
        // sees the flag sees the request.
        if let Some(release) = registry.as_ref() {
            release.handoff_requested.store(true, Ordering::SeqCst);
            release.stop.store(true, Ordering::Release);
        }
        registry.is_some()
    };
    if local_release {
        let deadline = std::time::Instant::now() + LOCAL_RELEASE_GRACE;
        loop {
            std::thread::sleep(YIELD_REBIND_POLL);
            match UdpSocket::bind(("0.0.0.0", rx_port)) {
                Ok(socket) => {
                    log::info!("OSC RX port {} reclaimed from the local listener", rx_port);
                    return Ok(socket);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                    if std::time::Instant::now() >= deadline {
                        // Not fatal: the port is still polled below, and the
                        // listener, when it does let go, has written its
                        // handoff first.
                        log::warn!(
                            "OSC RX port {}: the local listener did not hand over within {} ms; \
                             an engine that starts before the port frees reads its configuration \
                             from the file, without the unsaved live state of the one it replaces",
                            rx_port,
                            LOCAL_RELEASE_GRACE.as_millis()
                        );
                        break; // fall through to the external-holder yield dance
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    log::info!(
        "OSC RX port {} is busy; asking the holder to yield",
        rx_port
    );
    send_yield_request(rx_port);
    let start = std::time::Instant::now();
    let mut resent = false;
    loop {
        std::thread::sleep(YIELD_REBIND_POLL);
        match UdpSocket::bind(("0.0.0.0", rx_port)) {
            Ok(socket) => {
                log::info!("OSC RX port {} acquired after yield", rx_port);
                return Ok(socket);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                if start.elapsed() >= budget {
                    return Err(first_err);
                }
                // One UDP retry in case the first request was lost.
                if !resent && start.elapsed() >= budget / 2 {
                    resent = true;
                    send_yield_request(rx_port);
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// Pre-flight port negotiation for hosts that must settle ownership of the RX
/// port *before* loading config (the FFI host consumes the live-state sidecar
/// a yielded instance writes on shutdown). On success the bound socket is kept
/// as a process-wide reservation, released when the real listener (or the
/// degraded reporter) binds via `bind_rx_socket` — so the port is never
/// observably free between negotiation and the listener coming up.
pub fn negotiate_rx_port(rx_port: u16) -> bool {
    match bind_rx_socket(rx_port, true, YIELD_REBIND_BUDGET) {
        Ok(socket) => {
            *PORT_RESERVATION.lock().unwrap() = Some((rx_port, socket));
            true
        }
        Err(_) => false,
    }
}

/// Generic description of a single spatial audio object for OSC broadcast.
/// Built by the caller from whatever source format it uses.
pub struct ObjectMeta {
    pub name: String,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub coord_mode: String,
    pub direct_speaker_index: Option<u32>,
    /// Gain in dB (integer, -128 = silent).
    pub gain: f32,
    pub priority: f32,
    /// Per-axis object spatial extent (w, d, h), each in [0.0, 1.0].
    /// `[0.0, 0.0, 0.0]` denotes a point source.
    pub size: [f32; 3],
    /// `true` for a fixed channel (its pose comes from the channel plan —
    /// direct or virtualized), `false` for a dynamic object. Explicit per
    /// `docs/channel-object-contract.md` phase 4: clients must not infer
    /// this from `direct_speaker_index` (which stays as position info).
    pub fixed: bool,
    /// Canonical channel-label name for a fixed channel (`"L"`, `"TFL"`…);
    /// empty for dynamic objects.
    pub label: String,
    /// What this object is, as the generator that made it knows. Explicit for
    /// the same reason as `fixed`: clients used to read it off the name with a
    /// regular expression, so a rename silently reclassified everything.
    pub kind: crate::object_gen::ObjectKind,
}

impl Clone for ObjectMeta {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            coord_mode: self.coord_mode.clone(),
            label: self.label.clone(),
            ..*self
        }
    }

    /// Field by field, so the strings reuse their buffers: the render path
    /// copies each object frame into a list the telemetry thread handed back.
    fn clone_from(&mut self, source: &Self) {
        self.name.clone_from(&source.name);
        self.x = source.x;
        self.y = source.y;
        self.z = source.z;
        self.coord_mode.clone_from(&source.coord_mode);
        self.direct_speaker_index = source.direct_speaker_index;
        self.gain = source.gain;
        self.priority = source.priority;
        self.size = source.size;
        self.fixed = source.fixed;
        self.label.clone_from(&source.label);
        self.kind = source.kind;
    }
}

/// Epsilon for position/float comparison in delta OSC sending.
const OBJECT_EPSILON: f32 = 1e-6;

/// Snapshot of an object's comparable fields for delta detection.
#[derive(Clone)]
struct ObjectSnapshot {
    name: String,
    fixed: bool,
    label: String,
    x: f32,
    y: f32,
    z: f32,
    coord_mode: String,
    direct_speaker_index: Option<u32>,
    gain: f32,
    priority: f32,
    size: [f32; 3],
}

impl ObjectSnapshot {
    fn from_meta(o: &ObjectMeta) -> Self {
        Self {
            name: o.name.clone(),
            fixed: o.fixed,
            label: o.label.clone(),
            x: o.x,
            y: o.y,
            z: o.z,
            coord_mode: o.coord_mode.clone(),
            direct_speaker_index: o.direct_speaker_index,
            gain: o.gain,
            priority: o.priority,
            size: o.size,
        }
    }

    fn matches_position(&self, o: &ObjectMeta) -> bool {
        self.name == o.name
            && self.gain == o.gain
            && self.coord_mode == o.coord_mode
            && self.direct_speaker_index == o.direct_speaker_index
            && (self.x - o.x).abs() < OBJECT_EPSILON
            && (self.y - o.y).abs() < OBJECT_EPSILON
            && (self.z - o.z).abs() < OBJECT_EPSILON
            && (self.priority - o.priority).abs() < OBJECT_EPSILON
    }

    fn matches_meta(&self, o: &ObjectMeta) -> bool {
        self.fixed == o.fixed && self.label == o.label
    }

    fn matches_size(&self, o: &ObjectMeta) -> bool {
        (self.size[0] - o.size[0]).abs() < OBJECT_EPSILON
            && (self.size[1] - o.size[1]).abs() < OBJECT_EPSILON
            && (self.size[2] - o.size[2]).abs() < OBJECT_EPSILON
    }
}

pub struct OscSender {
    socket: Arc<UdpSocket>,
    /// Maps client address → last heartbeat time.
    /// `None`       = permanent client (the fixed `--osc-host` target), never times out.
    /// `Some(t)`    = registered via `/omniphony/register`, must send `/omniphony/heartbeat`
    ///                every <CLIENT_TIMEOUT/2 seconds or it will be dropped.
    clients: Arc<OscClientRegistry>,
    /// Shared live parameters + pending VBAP swap.
    /// Set by `attach_renderer_control` before `start_listener` is called.
    control: Option<Arc<RendererControl>>,
    /// Optional host-owned control handler (audio output/input). Set by hosts
    /// that bring their own audio layer (the CLI's `host_audio::HostAudio`);
    /// unset for the embedded liborender host so the core stays audio-free.
    /// Receives /control/{audio,input}/* messages the core doesn't handle and
    /// contributes /state/audio + /state/input to the live-state bundle.
    host_handler: Option<Arc<dyn HostControlHandler>>,
    /// Set by the listener when a client registers: the telemetry thread sends
    /// the next object frame in full.
    force_full_next: Arc<AtomicBool>,
    /// The stream telemetry's queue to its thread (#670): what the render path
    /// reports goes out from there, never from the caller.
    telemetry: telemetry::Telemetry,
    /// Random identifier for THIS producer instance, echoed in every
    /// `/omniphony/heartbeat/ack`. A client that sees this value change knows a
    /// *different* renderer instance now answers on the same RX port (a CLI⇄mpv
    /// swap) even when the link never visibly dropped, and can re-handshake.
    /// Stable for the lifetime of the instance (incl. standby/resume cycles).
    instance_epoch: i32,
    /// Stop flag for the background OSC listener thread.
    listener_stop: Arc<AtomicBool>,
    /// This sender's entry in [`LOCAL_RX_RELEASE`] while it listens: the
    /// stop flag above and the one handoff of what the listener accepted.
    local_release: Arc<LocalRelease>,
    /// Closed to guarded bundles while a standby or the teardown captures
    /// the live state (`guard::GuardGate`).
    guard_gate: Arc<guard::GuardGate>,
    /// Join handle for the background OSC listener thread.
    listener_thread: Mutex<Option<JoinHandle<()>>>,
    /// RX port the listener last bound, so `resume` re-acquires the same one.
    rx_port: u16,
    /// Stop flag + handle for the standby resume-listener thread (active only
    /// while this instance is standing by, waiting for `resume`).
    standby_stop: Arc<AtomicBool>,
    standby_thread: Mutex<Option<JoinHandle<()>>>,
    /// Whether the OSC RX listener is currently bound and running. Set once the
    /// listener thread is spawned, cleared on `enter_standby` and on a swallowed
    /// bind failure in `start_listener`. Lets the standby loop tell a real resume
    /// (port re-acquired) from one that failed because the port is still held, so
    /// it can re-arm standby instead of running portless (which strands Studio).
    listener_bound: bool,
    /// Whether the last `start_listener` also bound the stream transport (TCP,
    /// loopback) on the same port number. `start_listener` runs on datagrams
    /// alone when that bind fails, and still reports `listener_bound`. A
    /// startup result only: a same-process successor that reclaims the port
    /// stops the acceptor without touching it. Read by the tests, which need
    /// a listener that took both ports.
    #[cfg_attr(not(test), allow(dead_code))]
    stream_bound: bool,
    /// Set by `resume` so the listener it starts adopts the live state the
    /// departing host handed off in the sidecar. Only a resume takes over from
    /// another instance; the first `start_listener` of a process follows the
    /// engine's own startup load, which already consumed any sidecar.
    adopt_live_on_listen: bool,
}

/// Receive buffer of the control listener: larger than any UDP payload, so no
/// datagram is ever truncated on receipt. Control messages run to tens of
/// kilobytes (a backend file of up to 60 000 bytes, a whole-layout JSON).
const RX_DATAGRAM_MAX: usize = 65_536;

/// Rate limit for a warning the listener would otherwise log once per
/// datagram, so a lost control message is visible without a misbehaving
/// sender flooding the log. One occurrence is logged at `warn`; the ones that
/// follow within [`Self::INTERVAL`] are held back (logged at `debug` only) and
/// their count is reported with the next warning, or on its own once the
/// interval is over.
#[derive(Default)]
struct WarnLimiter {
    last: Option<std::time::Instant>,
    held_back: u32,
}

impl WarnLimiter {
    const INTERVAL: Duration = Duration::from_secs(5);

    /// Counts one occurrence at `now`: `Some(n)` when it is to be logged, `n`
    /// being the occurrences held back since the last one that was; `None`
    /// when it is held back itself.
    fn record(&mut self, now: std::time::Instant) -> Option<u32> {
        if self
            .last
            .is_some_and(|last| now.duration_since(last) < Self::INTERVAL)
        {
            self.held_back = self.held_back.saturating_add(1);
            return None;
        }
        self.last = Some(now);
        Some(std::mem::take(&mut self.held_back))
    }

    /// The count still held back once the interval is over, for when no
    /// further occurrence comes to carry it. Returned once.
    fn overdue(&mut self, now: std::time::Instant) -> Option<u32> {
        if self.held_back == 0 {
            return None;
        }
        let last = self.last?;
        (now.duration_since(last) >= Self::INTERVAL).then(|| std::mem::take(&mut self.held_back))
    }

    /// Logs `message` at `warn`, or at `debug` when it is held back. Whether
    /// it was logged at `warn`, so a reply can be held to the same rate.
    fn report(&mut self, message: std::fmt::Arguments<'_>) -> bool {
        match self.record(std::time::Instant::now()) {
            Some(0) => log::warn!("{message}"),
            Some(held_back) => {
                log::warn!("{message} ({held_back} more since the last report)")
            }
            None => {
                log::debug!("{message}");
                return false;
            }
        }
        true
    }

    /// Reports the occurrences still held back when the interval ended with
    /// none to carry them: the tail of a burst. `what` names them.
    fn flush(&mut self, what: &str) {
        if self.held_back == 0 {
            return;
        }
        if let Some(held_back) = self.overdue(std::time::Instant::now()) {
            log::warn!("OSC: {held_back} more {what} since the last report");
        }
    }
}

/// Apply one control message from `src` and tell it what became of it: the
/// path of a lone control and of each control of a guarded bundle. While a
/// measurement session owns the renderer (`measuring`), none is applied. A
/// guard alone, outside a bundle, guards nothing and is refused.
/// A control refused before it reaches its handler. A lone guard is
/// malformed whatever the engine is doing: said first, so a client is not
/// told to retry what can never be valid.
fn refused_before_dispatch(addr: &str, measuring: bool) -> Option<ControlOutcome> {
    if addr == osc_contract::CONTROL_GUARD {
        Some(ControlOutcome::Invalid(
            "a guard opens a bundle; sent alone it guards nothing".into(),
        ))
    } else if measuring {
        Some(ControlOutcome::NotAllowed(
            "a measurement session owns the renderer; end it before changing settings".into(),
        ))
    } else {
        None
    }
}

#[cfg(test)]
mod refused_before_dispatch_tests {
    use super::*;

    /// A lone guard is invalid, a measurement running or not; other
    /// controls are refused only while one runs.
    #[test]
    fn a_lone_guard_is_invalid_before_the_measurement_lock() {
        for measuring in [false, true] {
            assert!(matches!(
                refused_before_dispatch(osc_contract::CONTROL_GUARD, measuring),
                Some(ControlOutcome::Invalid(_))
            ));
        }
        assert!(refused_before_dispatch(osc_contract::CONTROL_ROOM_RATIO_REAR, false).is_none());
        assert!(matches!(
            refused_before_dispatch(osc_contract::CONTROL_ROOM_RATIO_REAR, true),
            Some(ControlOutcome::NotAllowed(_))
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_control(
    msg: &OscMessage,
    src: &Peer,
    ctrl: &Arc<RendererControl>,
    measuring: bool,
    host: Option<&Arc<dyn HostControlHandler>>,
    realtime_seq: &mut RealtimeSeqState,
    socket: &Arc<UdpSocket>,
    clients: &Arc<OscClientRegistry>,
    gaintable_cache: &Arc<GaintableCache>,
    control_errors: &mut WarnLimiter,
) {
    let outcome = if let Some(refused) = refused_before_dispatch(&msg.addr, measuring) {
        refused
    } else {
        handle_control_message(
            msg,
            src,
            ctrl,
            host,
            realtime_seq,
            socket,
            clients,
            gaintable_cache,
        )
    };
    report_control_outcome(socket, src, &msg.addr, outcome, control_errors);
}

/// Tell the sender of a control message what became of it, when it was not
/// applied ([`osc_contract::STATE_CONTROL_ERROR`]). Every refusal is answered:
/// the reply goes to the one sender, the way the message came. The log is held
/// to `limiter`'s rate, since a client retrying a control the engine does not
/// know would otherwise fill it.
fn report_control_outcome(
    socket: &UdpSocket,
    src: &Peer,
    addr: &str,
    outcome: ControlOutcome,
    limiter: &mut WarnLimiter,
) {
    let (code, message) = match outcome {
        ControlOutcome::Handled => return,
        ControlOutcome::Invalid(reason) => (osc_contract::CONTROL_ERROR_INVALID_ARGUMENTS, reason),
        ControlOutcome::NotAllowed(reason) => (osc_contract::CONTROL_ERROR_NOT_ALLOWED, reason),
        ControlOutcome::Unhandled if osc_contract::is_known_control(addr) => (
            osc_contract::CONTROL_ERROR_NOT_APPLIED,
            "not applied: its arguments were refused, or this engine host does not \
             implement it"
                .to_string(),
        ),
        ControlOutcome::Unhandled => (
            osc_contract::CONTROL_ERROR_UNKNOWN_ADDRESS,
            "unknown control address".to_string(),
        ),
    };
    limiter.report(format_args!("OSC: {addr} from {src}: {message}"));
    send_control_error(socket, src, addr, code, &message);
}

impl OscSender {
    pub fn new(default_target: SocketAddrV4) -> Result<Self> {
        let socket = UdpSocket::bind("0.0.0.0:0")?;
        // Every state bundle and every reply leaves through this socket.
        ensure_send_buffer(&socket);
        let clients = Arc::new(OscClientRegistry::new(CLIENT_TIMEOUT));
        clients.insert_permanent(&Peer::Udp(SocketAddr::V4(default_target)));
        // Per-instance id: mixes pid and a sub-second timestamp so it differs
        // both across processes (CLI vs the mpv-embedded host) and across
        // successive instances in the same process. Only its *change* matters,
        // not its distribution, so a cheap hash avoids pulling in an RNG crate.
        let instance_epoch = {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            (std::process::id() ^ nanos.rotate_left(13)) as i32
        };
        let socket = Arc::new(socket);
        let force_full_next = Arc::new(AtomicBool::new(true));
        let telemetry = telemetry::Telemetry::spawn(
            Arc::clone(&socket),
            Arc::clone(&clients),
            Arc::clone(&force_full_next),
        )?;
        let listener_stop = Arc::new(AtomicBool::new(false));
        Ok(Self {
            socket,
            clients,
            control: None,
            host_handler: None,
            force_full_next,
            telemetry,
            instance_epoch,
            local_release: LocalRelease::new(Arc::clone(&listener_stop)),
            listener_stop,
            guard_gate: Default::default(),
            listener_thread: Mutex::new(None),
            rx_port: 0,
            standby_stop: Arc::new(AtomicBool::new(false)),
            standby_thread: Mutex::new(None),
            listener_bound: false,
            stream_bound: false,
            adopt_live_on_listen: false,
        })
    }

    /// Attach the renderer control object so the OSC listener can read/write live params
    /// and trigger VBAP recomputes.  Must be called **before** `start_listener`.
    pub fn attach_renderer_control(&mut self, control: Arc<RendererControl>) {
        self.control = Some(control);
    }

    /// Attach a host control handler (audio output/input layer). Hosts that
    /// own audio (the CLI) register their `host_audio::HostAudio` here; the
    /// embedded liborender host registers nothing so the core stays audio-free.
    pub fn attach_host_handler(&mut self, handler: Arc<dyn HostControlHandler>) {
        self.host_handler = Some(handler);
    }

    /// Start the OSC registration listener on `rx_port`.
    ///
    /// Clients send `/omniphony/register [i listen_port?]` from their listening socket.
    /// If the optional `Int` arg is present it overrides the source port (useful when
    /// the client's send and receive ports differ).
    /// On registration the client immediately receives the current live-state bundle.
    ///
    /// `request_yield`: on a port conflict, ask the local holder to yield
    /// (honoured only by `--osc-yield` standby instances) and retry. If the
    /// port still can't be bound the engine keeps running without a listener
    /// (loud error, no audio regression) — a port squatter must never cost the
    /// listener spatial audio.
    pub fn start_listener(&mut self, rx_port: u16, request_yield: bool) -> Result<()> {
        self.rx_port = rx_port;
        let socket = Arc::clone(&self.socket);
        let clients = Arc::clone(&self.clients);
        let control = self.control.clone();
        let host_handler = self.host_handler.clone();
        let force_full_next = Arc::clone(&self.force_full_next);
        let instance_epoch = self.instance_epoch;
        if let Some(ctrl) = &control {
            ctrl.set_instance_epoch(instance_epoch);
        }
        let stop = Arc::clone(&self.listener_stop);

        if let Some(handle) = self.listener_thread.lock().unwrap().take() {
            self.listener_stop.store(true, Ordering::Relaxed);
            let _ = handle.join();
            self.listener_stop.store(false, Ordering::Relaxed);
        }
        // This sender holds no port now, whatever the same-process registry
        // still says of it (its entry outlives a standby). Left there, a bind
        // that finds the port held by another process for a moment (a resume
        // sent before the departing host has let go) would "release" this
        // sender's own listener: raise the very stop flag the listener about
        // to start reads, which then ends at once and leaves the host deaf
        // while it reports that it listens.
        {
            let mut local = LOCAL_RX_RELEASE.lock().unwrap();
            if local
                .as_ref()
                .is_some_and(|entry| Arc::ptr_eq(entry, &self.local_release))
            {
                *local = None;
            }
            self.local_release.withdraw_request();
        }
        // Whatever listener ran before is gone, and with it its stream port.
        self.stream_bound = false;

        let rx_socket = match bind_rx_socket(rx_port, request_yield, YIELD_REBIND_BUDGET) {
            Ok(socket) => socket,
            Err(e) => {
                log::error!(
                    "OSC listener: failed to bind port {} ({}); running without OSC control",
                    rx_port,
                    e
                );
                self.listener_bound = false;
                return Ok(());
            }
        };
        // The stream transport on the same port number, loopback only (#680).
        // Without it the engine runs on datagrams, as before revision 2.
        let bound_port = rx_socket.local_addr().map(|a| a.port()).unwrap_or(rx_port);
        let tcp_listener = match std::net::TcpListener::bind(("127.0.0.1", bound_port)) {
            Ok(listener) => Some(listener),
            Err(e) => {
                log::warn!(
                    "OSC: stream transport unavailable on 127.0.0.1:{bound_port} ({e}); \
                     datagrams only"
                );
                None
            }
        };
        let stream_bound = tcp_listener.is_some();
        let (feeds, inbound) = inbound::spawn_feeds(
            Arc::new(rx_socket),
            tcp_listener,
            Arc::clone(&clients),
            Arc::clone(&stop),
        )?;
        // Register this listener so a same-process successor (mpv track switch)
        // can reclaim the port instantly instead of timing out the UDP yield.
        {
            let mut local = LOCAL_RX_RELEASE.lock().unwrap();
            // The port is this sender's again: what the listener about to
            // start accepts is handed over afresh, before the entry is
            // there for a successor to find.
            self.local_release.rearm();
            *local = Some(Arc::clone(&self.local_release));
        }
        let local_release = Arc::clone(&self.local_release);
        log::info!("OSC listener ready on port {}", rx_port);

        // Taken only once the bind above succeeded: a resume that could not
        // re-acquire the port re-arms standby, and the next attempt must still
        // adopt the handoff.
        let adopt_live = std::mem::take(&mut self.adopt_live_on_listen);
        // A listener of its own from here on, serving what is current.
        self.guard_gate.open();
        let guard_gate = Arc::clone(&self.guard_gate);

        let handle = std::thread::Builder::new()
            .name("osc-listener".into())
            .spawn(move || {
                let mut realtime_seq = RealtimeSeqState::default();
                let mut measurement = control.as_ref().map(|ctrl|
                    measurement::Service::new(Arc::clone(ctrl), instance_epoch, host_handler.clone()));
                // Serialized gain table is cached here and shared with the
                // recompute threads this loop spawns, so it's re-serialized only
                // when the topology actually changes (not per push/heartbeat).
                let gaintable_cache = Arc::new(GaintableCache::new());
                let mut last_log_seq = live_log::records_since(0)
                    .last()
                    .map(|record| record.seq)
                    .unwrap_or(0);
                let mut last_host_state_generation =
                    host_handler.as_ref().map(|h| h.state_generation());
                let mut last_live_state_generation =
                    control.as_ref().map(|c| c.live_state_generation());
                // Overlay display prefs: the same generation-poll pattern. The
                // mpv shim flips them through the FFI toggles, so a client that
                // only ever hears its own OSC pushes would drift.
                let mut last_overlay_generation: Option<u64> = None;
                // The output a companion's level noise plays on, as last told
                // to the clients: Studio strikes through a gain it skips.
                let mut last_noise: Option<measurement::NoiseOutput> = None;

                // Resuming from standby: take over the live state the departing
                // host left in the sidecar. Deliberately *after* the generation
                // snapshots above — the adoption bumps the live-state generation
                // so the poll below sees it move and broadcasts the adopted
                // values. Sampling the generation after the mutation instead
                // would leave Studio showing the state we just replaced.
                if adopt_live {
                    if let Some(ref ctrl) = control {
                        profiles::adopt_handoff_live_state(
                            ctrl,
                            &socket,
                            &clients,
                            &gaintable_cache,
                        );
                    }
                }

                // This loop follows `render_layout_outdated` (below) and tells
                // the clients; the renderer's own follower stands down while
                // it runs, and takes over again when it stops (standby, a
                // stop), whichever way the loop ends.
                struct RelayoutClaim(Option<Arc<RendererControl>>);
                impl Drop for RelayoutClaim {
                    fn drop(&mut self) {
                        if let Some(ctrl) = &self.0 {
                            ctrl.set_relayout_by_host(false);
                        }
                    }
                }
                if let Some(ref ctrl) = control {
                    ctrl.set_relayout_by_host(true);
                }
                let _relayout_claim = RelayoutClaim(control.clone());

                let mut decode_errors = WarnLimiter::default();
                let mut control_errors = WarnLimiter::default();
                loop {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    if let Some(service) = measurement.as_mut() {
                        service.poll(std::time::Instant::now());
                        let noise = service.noise_output();
                        if noise != last_noise {
                            last_noise = noise;
                            transport::publish_state(&socket, &clients, || {
                                vec![OscMessage {
                                    addr: osc_contract::STATE_MEASUREMENT_NOISE.to_string(),
                                    args: measurement::noise_args(noise),
                                }]
                            });
                        }
                    }
                    decode_errors.flush("undecodable datagram(s) dropped");
                    control_errors.flush("control message(s) not applied");
                    flush_pending_logs(&socket, &clients, &mut last_log_seq);
                    if let Some(host) = host_handler.as_ref() {
                        let generation = host.state_generation();
                        if last_host_state_generation != Some(generation) {
                            last_host_state_generation = Some(generation);
                            if let Some(ref ctrl) = control {
                                broadcast_live_state(ctrl, Some(host), &socket, &clients);
                            }
                        }
                    }
                    {
                        let generation = crate::overlay::state_generation();
                        if last_overlay_generation != Some(generation) {
                            last_overlay_generation = Some(generation);
                            // Read under the publication lock: mpv writes the
                            // overlay prefs from its own thread.
                            transport::publish_state(&socket, &clients, || {
                                vec![OscMessage {
                                    addr: osc_contract::STATE_OVERLAY.to_string(),
                                    args: vec![rosc::OscType::String(
                                        crate::overlay::display_state_json(),
                                    )],
                                }]
                            });
                        }
                    }
                    // Re-broadcast when core live state changed asynchronously on the
                    // audio thread (e.g. auto-gain lowering the master gain). Coalesced
                    // to this loop's poll cadence (≤200 ms) so loud passages can't flood.
                    if let Some(ref ctrl) = control {
                        let generation = ctrl.live_state_generation();
                        if last_live_state_generation != Some(generation) {
                            last_live_state_generation = Some(generation);
                            broadcast_live_state(ctrl, host_handler.as_ref(), &socket, &clients);
                        }
                        // A BRIR set landed or went away, or the output
                        // switched between speakers and headphones with one
                        // selected: the topology is rebuilt on the layout the
                        // render now pans onto (the set's loudspeakers or the
                        // editable layout, see `prepare_topology_rebuild`,
                        // which also invalidates the gain model).
                        if ctrl.render_layout_outdated() {
                            recompute::trigger_layout_recompute(
                                ctrl,
                                &socket,
                                &clients,
                                &gaintable_cache,
                            );
                        }
                        // A stream's bridge hinted another evaluation grid:
                        // rebuilt while the grid follows the bridge, at idle
                        // priority, the installed table rendering meanwhile.
                        if ctrl.bridge_grid_pending() {
                            recompute::follow_bridge_grid(
                                ctrl,
                                &socket,
                                &clients,
                                &gaintable_cache,
                            );
                        }
                        // One-shot clip notification carrying the offending speaker
                        // index (set on the audio thread on any detected clip,
                        // regardless of auto-gain). Coalesced to the poll cadence so a
                        // loud passage emits at most one per tick.
                        if let Some(speaker_idx) = ctrl.take_clip_pending() {
                            if let Ok(bytes) =
                                rosc::encoder::encode(&OscPacket::Message(OscMessage {
                                    addr: osc_contract::STATE_CLIP.to_string(),
                                    args: vec![rosc::OscType::Int(speaker_idx as i32)],
                                }))
                            {
                                send_raw_filtered(&socket, &clients, &bytes, |_| true);
                            }
                        }
                        // A band set the speaker stage's worker could not
                        // build (the previous bands keep rendering), or the
                        // empty string once a later build went through: on
                        // the address a failed topology rebuild reports to,
                        // which is what it is to a client.
                        if let Some(message) = ctrl.take_band_build_error() {
                            broadcast_string(
                                &socket,
                                &clients,
                                osc_contract::STATE_SPEAKERS_RECOMPUTE_ERROR,
                                &message,
                            );
                        }
                    }
                    match inbound.recv_timeout(Duration::from_millis(200)) {
                        Ok(inbound::Inbound { bytes, from }) => {
                            let src = &from;
                            let len = bytes.len();
                            match decode::decode_datagram(&bytes) {
                                Ok((_, OscPacket::Message(msg)))
                                    if msg.addr == osc_contract::REGISTER =>
                                {
                                    let client = resolve_register_addr(src, &msg.args);
                                    let (is_new, metering_enabled) = clients.register(&client);
                                    if is_new {
                                        log::info!("OSC client registered: {}", client);
                                    }
                                    // A new/reconnected client needs a complete object snapshot.
                                    force_full_next.store(true, Ordering::Relaxed);
                                    // Send the current state bundle, including layout and speakers.
                                    if let Some(ref ctrl) = control {
                                        send_live_state_to(ctrl, host_handler.as_ref(), &socket, &clients, &client);
                                    }
                                    send_buffered_logs_to_client(&socket, &client, 0);
                                    send_metering_state(&socket, &client, metering_enabled);
                                    measurement::send_noise_to(&socket, &client, last_noise);
                                }
                                Ok((_, OscPacket::Message(msg)))
                                    if msg.addr == osc_contract::HEARTBEAT =>
                                {
                                    let client = resolve_register_addr(src, &msg.args);
                                    let is_known = clients.heartbeat(&client);
                                    let reply_addr = if is_known {
                                        log::trace!("OSC heartbeat/ack → {}", client);
                                        osc_contract::HEARTBEAT_ACK
                                    } else {
                                        osc_contract::HEARTBEAT_UNKNOWN
                                    };
                                    // Echo this instance's epoch so the client can
                                    // detect a producer swap behind the same port,
                                    // and the state generation so it can tell it
                                    // missed the last update of a burst.
                                    let reply = OscMessage {
                                        addr: reply_addr.to_string(),
                                        args: vec![
                                            rosc::OscType::Int(instance_epoch),
                                            rosc::OscType::Int(
                                                clients.state_generation() as i32,
                                            ),
                                        ],
                                    };
                                    match rosc::encoder::encode(&OscPacket::Message(reply)) {
                                        Ok(bytes) => {
                                            if let Err(e) = client.send(&socket, &bytes) {
                                                log::warn!(
                                                    "Failed to send heartbeat reply to {}: {}",
                                                    client,
                                                    e
                                                );
                                            }
                                        }
                                        Err(e) => {
                                            log::warn!("Failed to encode heartbeat reply: {}", e)
                                        }
                                    }
                                }

                                // A client whose state generation fell behind:
                                // the snapshot again, and nothing else.
                                Ok((_, OscPacket::Message(msg)))
                                    if msg.addr == osc_contract::CONTROL_STATE_REFRESH =>
                                {
                                    let client = resolve_register_addr(src, &msg.args);
                                    if let Some(ref ctrl) = control {
                                        log::debug!("OSC state refresh → {client}");
                                        send_live_state_to(ctrl, host_handler.as_ref(), &socket, &clients, &client);
                                    }
                                    measurement::send_noise_to(&socket, &client, last_noise);
                                }

                                // A barrier: everything this client sent before
                                // has been dispatched (see osc_contract::SYNC).
                                Ok((_, OscPacket::Message(msg)))
                                    if msg.addr == osc_contract::SYNC =>
                                {
                                    let ack = OscMessage {
                                        addr: osc_contract::SYNC_ACK.to_string(),
                                        args: msg.args,
                                    };
                                    if let Ok(bytes) =
                                        rosc::encoder::encode(&OscPacket::Message(ack))
                                        && let Err(e) = src.send(&socket, &bytes)
                                    {
                                        log::debug!("Failed to send sync ack to {src}: {e}");
                                    }
                                }

                                Ok((_, OscPacket::Message(msg)))
                                    if msg.addr == osc_contract::measurement::REQUEST_ADDRESS =>
                                {
                                    use osc_contract::measurement as protocol;
                                    let response = match msg.args.as_slice() {
                                        [rosc::OscType::String(json)] if json.len() <= protocol::MAX_PACKET_BYTES => {
                                            match serde_json::from_str::<protocol::Request>(json) {
                                                Ok(request) => match measurement.as_mut() {
                                                    Some(service) => service.handle(request, src, std::time::Instant::now()),
                                                    None => protocol::Response { version: protocol::reply_version(request.version), request_id: request.request_id,
                                                        reply: measurement::error("unavailable", "renderer control is unavailable") },
                                                },
                                                Err(_) => protocol::Response { version: protocol::VERSION, request_id: 0,
                                                    reply: measurement::error("invalid_request", "invalid measurement JSON") },
                                            }
                                        }
                                        _ => protocol::Response { version: protocol::VERSION, request_id: 0,
                                            reply: measurement::error("invalid_request", "expected one bounded JSON string") },
                                    };
                                    if let Ok(json) = serde_json::to_string(&response) {
                                        let reply = OscMessage { addr: protocol::REPLY_ADDRESS.into(), args: vec![rosc::OscType::String(json)] };
                                        if let Ok(bytes) = rosc::encoder::encode(&OscPacket::Message(reply)) { let _ = src.send(&socket, &bytes); }
                                    }
                                }

                                // ── Live-parameter control messages ─────────────────────────────────
                                Ok((_, OscPacket::Message(msg)))
                                    if msg.addr.starts_with("/omniphony/control/") =>
                                {
                                    if let Some(ref ctrl) = control {
                                        let measuring = measurement.as_ref().is_some_and(|service| service.active());
                                        apply_control(
                                            &msg,
                                            src,
                                            ctrl,
                                            measuring,
                                            host_handler.as_ref(),
                                            &mut realtime_seq,
                                            &socket,
                                            &clients,
                                            &gaintable_cache,
                                            &mut control_errors,
                                        );
                                    }
                                }

                                // A guarded bundle (osc_contract::CONTROL_GUARD):
                                // its controls, all of them in order, only
                                // while the engine instance and the profile
                                // generation they were validated for are
                                // current. Checked here, in the thread that
                                // also carries out profile operations.
                                // Any bundle holding a guard comes here, a
                                // misplaced one included: refused before
                                // anything in it is applied.
                                Ok((unconsumed, OscPacket::Bundle(bundle))) if guard::holds_guard(&bundle) => {
                                    if let Some(ref ctrl) = control {
                                        // Held to the bundle's last control: a
                                        // capture that closes the gate waits.
                                        let _applying = guard_gate.applying();
                                        let current = guard::Current {
                                            instance_epoch,
                                            profile_generation: ctrl.profile_generation(),
                                            ending: guard_gate.is_closed()
                                                || guard::ending(
                                                    sys::ShutdownHandle::is_restart_from_config_requested(),
                                                    sys::shutdown::is_standby_requested(),
                                                    sys::ShutdownHandle::is_requested(),
                                                    sys::shutdown::is_restartable(),
                                                ),
                                            // A clock that cannot be read
                                            // takes every dated bundle as
                                            // future: only immediate ones
                                            // pass.
                                            now: rosc::OscTime::try_from(std::time::SystemTime::now())
                                                .unwrap_or(rosc::OscTime { seconds: 0, fractional: 0 }),
                                        };
                                        match guard::check(&bundle, unconsumed, current) {
                                            Ok(controls) => {
                                                let measuring = measurement.as_ref().is_some_and(|service| service.active());
                                                for msg in controls {
                                                    apply_control(
                                                        msg,
                                                        src,
                                                        ctrl,
                                                        measuring,
                                                        host_handler.as_ref(),
                                                        &mut realtime_seq,
                                                        &socket,
                                                        &clients,
                                                        &gaintable_cache,
                                                        &mut control_errors,
                                                    );
                                                }
                                            }
                                            Err(refusal) => {
                                                control_errors.report(format_args!(
                                                    "OSC: guarded bundle from {src}: {}",
                                                    refusal.message
                                                ));
                                                send_control_error(
                                                    &socket,
                                                    src,
                                                    osc_contract::CONTROL_GUARD,
                                                    refusal.code,
                                                    &refusal.message,
                                                );
                                            }
                                        }
                                    }
                                }

                                // Any other packet (incl. bundles) may be a
                                // head-tracking feed on a user-configured address
                                // (e.g. SensorsOSC `/android/rotationvector`).
                                Ok((_, packet)) => {
                                    if let Some(ref ctrl) = control {
                                        if apply_head_tracking_packet(&packet, ctrl) {
                                            maybe_broadcast_head_pose(ctrl, &socket, &clients);
                                        }
                                    }
                                }
                                Err(e) => {
                                    // Answered at the rate it is logged: the
                                    // sender is unknown, and may be no client
                                    // at all.
                                    let reason = format!("{e}");
                                    if decode_errors.report(format_args!(
                                        "OSC: dropped an undecodable {len}-byte datagram from {src}: {reason}"
                                    )) {
                                        send_control_error(
                                            &socket,
                                            src,
                                            "",
                                            osc_contract::CONTROL_ERROR_UNDECODABLE,
                                            &reason,
                                        );
                                    }
                                }
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                // A successor in this process asked for the port
                // (`bind_rx_socket`): it reads its configuration as soon as
                // it binds, long before this sender is dropped. Nothing is
                // dispatched any more, so what was accepted is final: close
                // the gate (as a standby and the teardown do), write the
                // handoff once, and only then let go of the port. What still
                // arrives on the port is dropped with it, never half applied.
                if stop.load(Ordering::Acquire)
                    && local_release.handoff_requested.load(Ordering::SeqCst)
                {
                    guard_gate.close();
                    local_release.hand_off_once(|| {
                        write_live_handoff_sidecar(control.as_ref(), host_handler.as_deref());
                    });
                }
                // Release the ports before this thread ends: whoever joins it
                // (a standby, a successor in this process) binds them next.
                feeds.join();
            })?;

        *self.listener_thread.lock().unwrap() = Some(handle);
        self.listener_bound = true;
        self.stream_bound = stream_bound;

        Ok(())
    }

    /// Hand this sender's unsaved live state over ([`write_live_handoff_sidecar`]),
    /// unless it already was since the sender last bound its port.
    fn hand_off_live_state(&self) {
        self.local_release.hand_off_once(|| {
            write_live_handoff_sidecar(self.control.as_ref(), self.host_handler.as_deref());
        });
    }

    /// Enter standby: stop the OSC RX listener (freeing `rx_port` for an
    /// mpv-embedded renderer) and start a tiny resume-watch thread on the
    /// dynamic socket the yield handler advertised. It resumes this instance
    /// when `/omniphony/control/resume` arrives there, or — as a crash safety
    /// net — when `rx_port` becomes bindable again. The process stays alive; the
    /// render loop releases its audio output in parallel.
    pub fn enter_standby(&mut self) {
        // Hand off any unsaved live state to the successor (e.g. the mpv-embedded
        // renderer that just asked us to yield) *before* we release the RX port.
        // The successor's `negotiate_rx_port` waits for the port to free, then
        // `from_paths` reads `config + sidecar` — so writing here, while the port
        // is still ours, guarantees it sees the file. Without this a live import
        // (or any unsaved edit) made in this instance was stranded in memory and
        // mpv came up on the stale on-disk config. Mirrors the `Drop` handoff,
        // except we stay alive and keep our in-memory state for a later resume.
        // The gate closes the listener to guarded bundles from before the
        // capture until the listener has exited. The host loop takes the
        // standby request only after this returns, so the pending flag and
        // the gate together leave no moment open between the request and
        // the listener's exit.
        self.guard_gate.close();
        self.hand_off_live_state();

        // Release the RX port: stop + join the listener thread.
        self.listener_stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.listener_thread.lock().unwrap().take() {
            let _ = handle.join();
        }
        self.listener_stop.store(false, Ordering::Relaxed);
        self.listener_bound = false;
        self.stream_bound = false;

        let resume_socket = RESUME_SOCKET.lock().unwrap().take();
        let rx_port = self.rx_port;
        let stop = Arc::clone(&self.standby_stop);
        stop.store(false, Ordering::Relaxed);
        let handle = std::thread::Builder::new()
            .name("osc-standby".into())
            .spawn(move || {
                let mut buf = [0u8; 1024];
                let mut last_probe = std::time::Instant::now();
                loop {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    // Primary path: a `resume` on the advertised dynamic port.
                    if let Some(ref sock) = resume_socket {
                        if let Ok((len, _)) = sock.recv_from(&mut buf) {
                            if let Ok((_, OscPacket::Message(msg))) =
                                rosc::decoder::decode_udp(&buf[..len])
                            {
                                if msg.addr == runtime_control::osc_contract::CONTROL_RESUME {
                                    sys::shutdown::request_resume();
                                    return;
                                }
                            }
                        }
                    }
                    // Safety net: if mpv crashed without sending `resume`, the RX
                    // port simply frees up. Probe it occasionally (test-bind,
                    // release immediately so `resume` can re-bind cleanly).
                    if last_probe.elapsed() >= Duration::from_secs(2) {
                        last_probe = std::time::Instant::now();
                        if let Ok(probe) = UdpSocket::bind(("0.0.0.0", rx_port)) {
                            drop(probe);
                            sys::shutdown::request_resume();
                            return;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
            .ok();
        *self.standby_thread.lock().unwrap() = handle;
    }

    /// Resume from standby: stop the resume-watch thread and re-acquire the RX
    /// port (re-binding `rx_port`, asking any lingering holder to yield).
    pub fn resume(&mut self) -> Result<()> {
        self.standby_stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.standby_thread.lock().unwrap().take() {
            let _ = handle.join();
        }
        self.standby_stop.store(false, Ordering::Relaxed);
        *RESUME_SOCKET.lock().unwrap() = None;
        // The host that just handed the port back wrote its unsaved live state
        // to the sidecar as it went; the listener we are about to start picks
        // it up. Without this we would come back on our pre-yield state and
        // silently discard everything done while the other host held the port.
        self.adopt_live_on_listen = true;
        let rx_port = self.rx_port;
        self.start_listener(rx_port, true)
    }

    /// Whether the OSC RX listener is currently bound and running. After
    /// [`resume`](Self::resume), `false` means the port could not be re-acquired (still held
    /// by mpv): the caller should re-arm standby rather than run portless.
    pub fn is_listening(&self) -> bool {
        self.listener_bound
    }

    /// Whether the last `start_listener` bound both transports. `false` with
    /// a bound datagram port means the stream bind failed (typically: the
    /// port was held by someone else) and the listener started on datagrams
    /// only. Not a live status: a
    /// same-process successor reclaiming the port does not clear it.
    #[cfg(test)]
    pub(crate) fn stream_bound_at_start(&self) -> bool {
        self.listener_bound && self.stream_bound
    }

    /// Whether any client is live. Lock-free, for the render path: the
    /// answer is refreshed on every registry change and every telemetry tick,
    /// so a client that timed out is noticed within one.
    pub fn has_osc_clients(&self) -> bool {
        self.clients.is_any_live()
    }

    pub fn has_metering_clients(&self) -> bool {
        self.clients.is_any_metering_live()
    }

    /// Pre-enable (or disable) metering on the permanent default target so that
    /// `--osc-metering` / `render.osc_metering` makes meter bundles flow to the
    /// configured OSC host without requiring a runtime enable message.
    pub fn set_default_metering(&self, enabled: bool) {
        self.clients.set_metering_for_permanent(enabled);
    }

    pub fn has_diag_clients(&self) -> bool {
        self.clients.is_any_diag_live()
    }
}

impl Drop for OscSender {
    fn drop(&mut self) {
        // What the render path queued goes out before the goodbye below.
        self.telemetry.shutdown();

        // Are we still the current same-process RX-port registrant? A successor
        // engine (mpv switching audio tracks) overwrites LOCAL_RX_RELEASE with
        // its own stop flag when it reclaims the port in `start_listener`, which
        // runs *before* this (now superseded) engine is dropped. If we no longer
        // match, this drop is a handoff to that successor, not a real release.
        let still_port_owner = LOCAL_RX_RELEASE
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|entry| Arc::ptr_eq(entry, &self.local_release));

        // If we took the RX port over from a standby instance, wake it back up
        // as we release the port (e.g. mpv quitting). Done while the port is
        // still ours, so the standby's re-bind races nothing — but only on a
        // real release. On a same-process track-switch handoff the successor
        // already holds the port, so resuming the external standby now would be
        // premature: it would fail to re-bind, drop out of standby and run
        // portless, stranding Studio on `reconnecting`. Keep RESUME_TARGET so
        // the eventual final release (real mpv quit) delivers the resume.
        if still_port_owner {
            send_resume_to_standby();
        }

        // Whatever ends this sender (a quit, a restart, the end of a run, an
        // embedded host destroying its engine), no guarded bundle is applied
        // from here on: not into the state being handed off, nor after it.
        // Closed before the restart mode is read: a bundle being applied may
        // end with `reload_config`, and its request must be seen here.
        self.guard_gate.close();
        // Graceful-shutdown handoff, done while the RX port is still held so a
        // successor polling for the port is guaranteed to see the sidecar by
        // the time the port frees up. Skipped on reload_config, whose contract
        // is "discard live state and re-read the config"; kept on a restart
        // that hands the live state over to the next pipeline.
        //
        // Not when this sender's state was already handed over with its port
        // (`LocalRelease`: to a successor in this process, or at a standby it
        // has not resumed from): whoever took the port owns the live state
        // now, so a second sidecar would hold a state it never saw, or an
        // older one than it left, and be picked up by whatever starts next.
        // If the listener is handing over right now, this waits for it.
        let reloading = sys::ShutdownHandle::is_restart_from_config_requested();
        let keep_live = !reloading || sys::ShutdownHandle::is_restart_keeping_live();
        self.local_release.hand_off_once(|| {
            if keep_live {
                write_live_handoff_sidecar(self.control.as_ref(), self.host_handler.as_deref());
            }
        });
        if !reloading {
            // Goodbye broadcast: lets clients reconnect to the next instance
            // immediately instead of waiting out their heartbeat timeout.
            let goodbye = OscMessage {
                addr: runtime_control::osc_contract::STATE_SHUTDOWN.to_string(),
                args: vec![rosc::OscType::String("shutdown".to_string())],
            };
            if let Ok(bytes) = rosc::encoder::encode(&OscPacket::Message(goodbye)) {
                send_raw_filtered(&self.socket, &self.clients, &bytes, |_| true);
            }
        }

        self.listener_stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.listener_thread.lock().unwrap().take() {
            let _ = handle.join();
        }
        // Also stop + join the standby resume-watch thread if this engine is
        // dropped while in standby (RX port yielded to an mpv-embedded renderer).
        // Without this it outlives the OscSender, probing `rx_port` after its
        // owner is gone — a live thread leaked per destroy/create cycle.
        self.standby_stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.standby_thread.lock().unwrap().take() {
            let _ = handle.join();
        }
        // Deregister from the same-process release registry only if we are still
        // the entry there (a successor may have already overwritten it — see
        // `still_port_owner` above, computed atomically at the start of drop).
        if still_port_owner {
            *LOCAL_RX_RELEASE.lock().unwrap() = None;
        }
    }
}

/// Write the unsaved live-state handoff sidecar so a successor instance
/// (a restarting CLI, or the mpv-embedded renderer taking the RX port over)
/// picks the changes up. Best-effort and a no-op when there's nothing dirty
/// or no config path. Callers must invoke this **while the RX port is still
/// held**: the FFI host settles port ownership before reading the config
/// (`negotiate_rx_port` → `from_paths` → `load_or_default_with_live`), so a
/// sidecar written before the port frees is guaranteed to be consumed. Called
/// through [`LocalRelease::hand_off_once`], so one listener's state is
/// written once: by its own thread for a successor in this process, else by
/// the standby or the teardown, whichever gives the port up.
fn write_live_handoff_sidecar(
    control: Option<&Arc<RendererControl>>,
    host_handler: Option<&dyn HostControlHandler>,
) {
    let Some(control) = control else {
        return;
    };
    // Only unsaved changes are worth handing over; a clean state would just
    // make the successor flag a phantom "unsaved" diff.
    if !control.config_dirty.load(Ordering::Relaxed) {
        return;
    }
    let Some(path) = control.config_path.lock().as_ref().cloned() else {
        return;
    };
    let sidecar = renderer::config::live_sidecar_path(&path);
    match runtime_control::persist::save_live_config_to_path(control, host_handler, &path, &sidecar)
    {
        Ok(()) => {
            // A fresh sidecar invalidates any overlay this process consumed
            // earlier (destroy→create cycles of the FFI host re-read it).
            renderer::config::clear_live_overlay_cache(&path);
            log::info!("live state handed off to {}", sidecar.display());
        }
        Err(e) => log::warn!("failed to write live-state sidecar: {e}"),
    }
}

/// Numeric OSC args → `f32`, dropping anything that is not a number.
///
/// Sensor apps pick their own tag for the same reading, so this goes through
/// the shared parser rather than deciding again which tags count.
fn collect_f32(args: &[rosc::OscType]) -> Vec<f32> {
    args.iter()
        .filter_map(|a| runtime_control::osc::parse_f32_arg(Some(a)))
        .collect()
}

/// Apply a head-tracking packet if its address matches the configured tracking
/// address. Recurses into bundles (sensor apps often batch readings). Reads the
/// config from the live params and writes them only on a match.
/// Returns `true` if the pose was updated.
fn apply_head_tracking_packet(packet: &OscPacket, ctrl: &RendererControl) -> bool {
    match packet {
        OscPacket::Message(msg) => {
            let format = {
                let live = ctrl.live.read();
                if !live.binaural.tracking.matches(&msg.addr) {
                    return false;
                }
                live.binaural.tracking.format
            };
            let args = collect_f32(&msg.args);
            if let Some(raw) = format.parse(&args) {
                {
                    let mut live = ctrl.live.write();
                    let current = live.binaural.head_pose;
                    live.binaural.head_pose =
                        live.binaural
                            .tracking
                            .ingest(raw, current, std::time::Instant::now());
                }
                // The moving pose rides the dedicated ~30 Hz `/state/head_pose`
                // channel (see `maybe_broadcast_head_pose`); the full live-state
                // bundle only needs to go out when the *stream* (re)starts, so
                // Studio's tracking gate arms from a snapshot that carries a
                // valid pose. Bumping it per packet — even throttled — kept the
                // entire state bundle rebroadcasting for as long as the tracker
                // ran, and every idle client re-applied an unchanged snapshot.
                static LAST_PACKET_MS: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                const STREAM_RESUME_GAP_MS: u64 = 2_000;
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let last = LAST_PACKET_MS.swap(now_ms, std::sync::atomic::Ordering::Relaxed);
                if last == 0 || now_ms.saturating_sub(last) >= STREAM_RESUME_GAP_MS {
                    ctrl.bump_live_state();
                }
                return true;
            }
            false
        }
        OscPacket::Bundle(bundle) => {
            let mut updated = false;
            for inner in &bundle.content {
                updated |= apply_head_tracking_packet(inner, ctrl);
            }
            updated
        }
    }
}

/// Lightweight head-pose channel: a 4-float `/omniphony/state/head_pose`
/// message at ~30 Hz, so the Studio 3D head can follow tracking with low
/// latency without re-sending the full state JSON (which stays at 10 Hz for
/// the text readout).
fn maybe_broadcast_head_pose(
    ctrl: &RendererControl,
    socket: &std::net::UdpSocket,
    clients: &OscClientRegistry,
) {
    static LAST_POSE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last = LAST_POSE_MS.load(std::sync::atomic::Ordering::Relaxed);
    if now_ms.saturating_sub(last) < 33 {
        return;
    }
    LAST_POSE_MS.store(now_ms, std::sync::atomic::Ordering::Relaxed);
    let pose = ctrl.live.read().binaural.head_pose;
    transport::broadcast_ffff(
        socket,
        clients,
        osc_contract::STATE_HEAD_POSE,
        pose.w as f32,
        pose.x as f32,
        pose.y as f32,
        pose.z as f32,
    );
}

/// Scaffolding shared by the tests, here and in the submodules, that start a
/// real listener or otherwise reach the process-wide port state.
#[cfg(test)]
mod test_support {
    use super::*;

    /// Serialises the tests that exercise a port-contention path or start a
    /// listener, since they share the process-global [`LOCAL_RX_RELEASE`]
    /// registry and [`RESUME_TARGET`] slot.
    pub(super) static SERIAL: Mutex<()> = Mutex::new(());

    /// Grab a free UDP port by binding port 0, then release it.
    pub(super) fn free_port() -> u16 {
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        s.local_addr().unwrap().port()
    }

    pub(super) fn test_sender() -> OscSender {
        OscSender::new(SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 1)).unwrap()
    }

    /// A sender driving `control` whose listener is bound on both transports
    /// (datagram and stream), and its port.
    ///
    /// [`free_port`] leaves the port unclaimed until the listener binds it,
    /// and a test that does not hold [`SERIAL`] may be handed it meanwhile.
    /// It is also only known free for UDP: the same number may be in use on
    /// TCP (a loopback connection's ephemeral end, from any test), and then
    /// `start_listener` runs on datagrams alone. Either way, take another port.
    pub(super) fn listening_sender(control: &Arc<RendererControl>) -> (OscSender, u16) {
        listening_sender_on(control, std::iter::repeat_with(free_port).take(8))
    }

    /// [`listening_sender`] over the given candidate ports, in order.
    pub(super) fn listening_sender_on(
        control: &Arc<RendererControl>,
        ports: impl IntoIterator<Item = u16>,
    ) -> (OscSender, u16) {
        let mut sender = test_sender();
        sender.attach_renderer_control(Arc::clone(control));
        let port = listen_on_both(&mut sender, ports)
            .expect("no port free on both transports for the test listener");
        (sender, port)
    }

    /// (Re)start `sender`'s listener on the first of `ports` where it binds
    /// both transports, and return that port; `None` once they run out.
    pub(super) fn listen_on_both(
        sender: &mut OscSender,
        ports: impl IntoIterator<Item = u16>,
    ) -> Option<u16> {
        for port in ports {
            // Each call stops the listener the previous one started.
            sender.start_listener(port, false).unwrap();
            if sender.is_listening() && sender.stream_bound_at_start() {
                return Some(port);
            }
        }
        None
    }
}

#[cfg(test)]
mod warn_limiter_tests {
    use super::*;
    use std::time::Instant;

    const INTERVAL: Duration = WarnLimiter::INTERVAL;

    #[test]
    fn one_warning_per_interval_carries_the_count_held_back() {
        let start = Instant::now();
        let mut limiter = WarnLimiter::default();
        assert_eq!(limiter.record(start), Some(0), "the first one is logged");
        assert_eq!(limiter.record(start + INTERVAL / 4), None);
        assert_eq!(limiter.record(start + INTERVAL / 2), None);
        assert_eq!(
            limiter.record(start + INTERVAL),
            Some(2),
            "the next one past the interval reports the two held back"
        );
        // The interval runs again from that warning, with a fresh count.
        assert_eq!(limiter.record(start + INTERVAL + INTERVAL / 2), None);
        assert_eq!(limiter.record(start + INTERVAL * 2), Some(1));
    }

    #[test]
    fn the_tail_of_a_burst_is_reported_once_the_interval_is_over() {
        let start = Instant::now();
        let mut limiter = WarnLimiter::default();
        assert_eq!(limiter.overdue(start), None, "nothing happened yet");
        assert_eq!(limiter.record(start), Some(0));
        assert_eq!(limiter.record(start + INTERVAL / 4), None);
        assert_eq!(limiter.record(start + INTERVAL / 2), None);
        assert_eq!(
            limiter.overdue(start + INTERVAL / 2),
            None,
            "a later occurrence may still carry the count"
        );
        assert_eq!(limiter.overdue(start + INTERVAL), Some(2));
        assert_eq!(limiter.overdue(start + INTERVAL * 2), None, "reported once");
        // The count went out on its own: the next occurrence has none to carry.
        assert_eq!(limiter.record(start + INTERVAL * 2), Some(0));
    }
}

#[cfg(test)]
mod yield_tests {
    use super::test_support::{SERIAL, free_port, test_sender};
    use super::*;

    /// A socket of the test's own to send to, held for the test's duration:
    /// a sender's drop broadcasts its goodbye to its target, which must never
    /// be a port a live instance listens on (9000 is the default one).
    fn sink() -> (UdpSocket, SocketAddrV4) {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        (
            socket,
            SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, port),
        )
    }

    /// A same-process holder (the previous track's listener) is reclaimed via the
    /// direct release registry, not the multi-second external yield dance.
    #[test]
    fn local_listener_releases_port_without_yield() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let port = free_port();
        let holder = UdpSocket::bind(("0.0.0.0", port)).unwrap();
        // Simulate the osc-listener thread: drop its socket once the stop-flag is
        // set, freeing the port — like its read-timeout tick does on shutdown.
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let h = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(20));
            }
            drop(holder);
        });
        *LOCAL_RX_RELEASE.lock().unwrap() = Some(LocalRelease::new(Arc::clone(&stop)));

        let socket = bind_rx_socket(port, true, YIELD_REBIND_BUDGET)
            .expect("reclaims the port from the local listener");
        assert_eq!(socket.local_addr().unwrap().port(), port);
        // The local listener was signalled (the fast path ran, not a yield).
        assert!(stop.load(Ordering::Relaxed));

        *LOCAL_RX_RELEASE.lock().unwrap() = None;
        h.join().unwrap();
    }

    /// A resume that re-acquires the port must arm the handoff adoption and then
    /// consume the flag, so the listener adopts exactly once. `control` is unset
    /// here, so the adoption itself no-ops — what is pinned is the arming.
    #[test]
    fn resume_arms_then_consumes_the_handoff_adoption() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let mut sender = test_sender();
        sender.rx_port = free_port();
        assert!(
            !sender.adopt_live_on_listen,
            "nothing to adopt before a resume"
        );

        sender.resume().expect("re-acquires a free port");
        assert!(sender.is_listening());
        assert!(
            !sender.adopt_live_on_listen,
            "the started listener must consume the flag, so a later plain \
             start_listener does not adopt a second time"
        );

        sender.listener_stop.store(true, Ordering::Relaxed);
        if let Some(handle) = sender.listener_thread.lock().unwrap().take() {
            let _ = handle.join();
        }
        *LOCAL_RX_RELEASE.lock().unwrap() = None;
    }

    /// The host that took the port tells the standby to resume before it has
    /// let go of it, so the standby's re-bind finds the port held and waits.
    /// Its own listener's stop flag, left in the same-process registry from
    /// before the standby, must not be taken for a holder to stop: the
    /// listener that starts on it would end at once, and the host would run
    /// deaf while saying it listens.
    #[test]
    fn a_resume_before_the_port_is_free_keeps_its_listener() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let control = renderer::test_support::fixture_control();
        let (mut sender, port) = super::test_support::listening_sender(&control);
        assert!(!sender.guard_gate.is_closed());
        sender.enter_standby();
        // Closed to guarded bundles from before the handoff was captured.
        assert!(sender.guard_gate.is_closed());

        // The taker: still on the port for a moment after its "resume".
        let taker = UdpSocket::bind(("0.0.0.0", port)).expect("the standby released the port");
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(taker);
        });
        sender.resume().expect("resume");
        release.join().unwrap();

        assert!(sender.is_listening());
        assert!(
            !sender.guard_gate.is_closed(),
            "the resumed listener serves guards"
        );
        // A listener started on a raised stop flag would be gone by now.
        std::thread::sleep(Duration::from_millis(600));
        assert!(
            !sender.listener_stop.load(Ordering::Relaxed),
            "the resumed listener was told to stop"
        );
        assert!(
            UdpSocket::bind(("0.0.0.0", port)).is_err(),
            "the resumed listener let go of the port"
        );
        // The teardown closes it before it captures the handoff.
        let gate = Arc::clone(&sender.guard_gate);
        drop(sender);
        assert!(gate.is_closed());
    }

    /// A resume that cannot re-acquire the port re-arms standby and tries again
    /// later. The adoption flag must survive that failure — dropping it there
    /// would strand the departing host's live state in a sidecar nobody reads.
    #[test]
    fn failed_resume_keeps_the_handoff_adoption_armed() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let port = free_port();
        // A squatter that never answers the yield: bind_rx_socket exhausts its
        // budget and start_listener returns without a listener.
        let _squatter = UdpSocket::bind(("0.0.0.0", port)).unwrap();
        *LOCAL_RX_RELEASE.lock().unwrap() = None;

        let mut sender = test_sender();
        sender.rx_port = port;
        sender
            .resume()
            .expect("a busy port is not an error, just no listener");

        assert!(!sender.is_listening(), "the port was held throughout");
        assert!(
            sender.adopt_live_on_listen,
            "the adoption must stay armed for the retry that follows re-arming standby"
        );
    }

    /// A standby holder that replies to a `yield_port` with a dynamic resume
    /// port must have that port captured by the taker, which then delivers
    /// `resume` there as it releases the port.
    #[test]
    fn standby_resume_port_is_captured_and_resume_delivered() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let holder = UdpSocket::bind("127.0.0.1:0").unwrap();
        holder
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let rx_port = holder.local_addr().unwrap().port();
        let resume = UdpSocket::bind("127.0.0.1:0").unwrap();
        resume
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let resume_port = resume.local_addr().unwrap().port();

        // Holder side: on yield, advertise the resume port to the sender.
        let h = std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            if let Ok((_, src)) = holder.recv_from(&mut buf) {
                let reply = OscMessage {
                    addr: STANDBY_RESUME_REPLY.to_string(),
                    args: vec![rosc::OscType::Int(resume_port as i32)],
                };
                let bytes = rosc::encoder::encode(&OscPacket::Message(reply)).unwrap();
                let _ = holder.send_to(&bytes, src);
            }
        });

        *RESUME_TARGET.lock().unwrap() = None;
        send_yield_request(rx_port);
        assert_eq!(*RESUME_TARGET.lock().unwrap(), Some(resume_port));

        send_resume_to_standby();
        let mut buf = [0u8; 256];
        let (len, _) = resume.recv_from(&mut buf).expect("resume delivered");
        let (_, pkt) = rosc::decoder::decode_udp(&buf[..len]).unwrap();
        match pkt {
            OscPacket::Message(m) => {
                assert_eq!(m.addr, runtime_control::osc_contract::CONTROL_RESUME)
            }
            _ => panic!("expected a resume message"),
        }
        // Taking it cleared the target.
        assert!(RESUME_TARGET.lock().unwrap().is_none());
        h.join().unwrap();
    }

    /// A *superseded* engine — a same-process successor (mpv switching audio
    /// tracks) has already overwritten [`LOCAL_RX_RELEASE`] with its own stop
    /// flag — must NOT resume the external standby when dropped: the successor
    /// still holds the RX port, so resuming now would make the standby fail to
    /// re-bind and strand Studio. [`RESUME_TARGET`] is preserved for the eventual
    /// real release. Regression guard for the multi-track-then-quit stuck bug.
    #[test]
    fn superseded_drop_preserves_resume_target() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_sink, target) = sink();
        let sender = OscSender::new(target).unwrap();

        // A successor reclaimed the port: the registry points at a *different*
        // stop flag than this (now superseded) sender's.
        let successor_stop = Arc::new(AtomicBool::new(false));
        *LOCAL_RX_RELEASE.lock().unwrap() = Some(LocalRelease::new(successor_stop));
        *RESUME_TARGET.lock().unwrap() = Some(12345);

        drop(sender);

        assert_eq!(
            *RESUME_TARGET.lock().unwrap(),
            Some(12345),
            "a track-switch handoff must not consume the standby resume target"
        );
        // The superseded drop must not clear the successor's registry entry.
        assert!(LOCAL_RX_RELEASE.lock().unwrap().is_some());

        *LOCAL_RX_RELEASE.lock().unwrap() = None;
        *RESUME_TARGET.lock().unwrap() = None;
    }

    /// The current RX-port owner (no successor took over) DOES resume the standby
    /// on drop — the real port release, e.g. mpv quitting — clearing
    /// [`RESUME_TARGET`] and deregistering its own [`LOCAL_RX_RELEASE`] entry.
    #[test]
    fn owner_drop_resumes_standby_and_clears_registry() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_sink, target) = sink();
        let sender = OscSender::new(target).unwrap();

        // This sender is still the current registrant (no handoff happened).
        *LOCAL_RX_RELEASE.lock().unwrap() = Some(Arc::clone(&sender.local_release));
        let (standby, standby_addr) = sink();
        standby
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        *RESUME_TARGET.lock().unwrap() = Some(standby_addr.port());

        drop(sender);

        assert!(
            RESUME_TARGET.lock().unwrap().is_none(),
            "a real release fires resume to (and clears) the standby target"
        );
        let mut buf = [0u8; 256];
        let (len, _) = standby.recv_from(&mut buf).expect("the resume datagram");
        match rosc::decoder::decode_udp(&buf[..len]).expect("valid OSC").1 {
            OscPacket::Message(msg) => {
                assert_eq!(msg.addr, runtime_control::osc_contract::CONTROL_RESUME)
            }
            other => panic!("expected a message, got {other:?}"),
        }
        assert!(
            LOCAL_RX_RELEASE.lock().unwrap().is_none(),
            "the owner deregisters itself on drop"
        );
    }

    #[test]
    fn bind_succeeds_on_free_port() {
        // Take SERIAL like every other test in this module. `free_port` binds
        // port 0, reads the assigned port and drops the socket, so the port is
        // free-but-unclaimed until `bind_rx_socket` takes it. Without the lock
        // a sibling test can win that window and this one fails with
        // EADDRINUSE — observed as a flake in a repeated release run.
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let port = free_port();
        let socket = bind_rx_socket(port, true, Duration::from_millis(200)).expect("free port");
        assert_eq!(socket.local_addr().unwrap().port(), port);
    }

    #[test]
    fn bind_fails_after_budget_when_holder_keeps_port_and_yield_was_sent() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let port = free_port();
        let holder = UdpSocket::bind(("0.0.0.0", port)).unwrap();
        holder
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();

        let err = bind_rx_socket(port, true, Duration::from_millis(200))
            .expect_err("holder never releases the port");
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);

        // The holder must have received exactly the yield request.
        let mut buf = [0u8; 256];
        let (len, _) = holder.recv_from(&mut buf).expect("yield datagram");
        let (_, packet) = rosc::decoder::decode_udp(&buf[..len]).expect("valid OSC");
        match packet {
            OscPacket::Message(msg) => {
                assert_eq!(msg.addr, runtime_control::osc_contract::CONTROL_YIELD_PORT)
            }
            other => panic!("expected a message, got {other:?}"),
        }
    }

    #[test]
    fn negotiation_reservation_holds_the_port_until_the_listener_binds() {
        // Losing the `free_port` window makes the negotiation ask the local
        // listener to release the port: whichever one a sibling test started.
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let port = free_port();
        assert!(negotiate_rx_port(port), "free port must negotiate");
        // The reservation keeps the port held: an external bind must fail …
        assert_eq!(
            UdpSocket::bind(("0.0.0.0", port)).unwrap_err().kind(),
            std::io::ErrorKind::AddrInUse
        );
        // … but this process's own listener bind releases it and succeeds.
        let socket = bind_rx_socket(port, false, Duration::from_millis(100))
            .expect("listener bind must reuse the reserved port");
        assert_eq!(socket.local_addr().unwrap().port(), port);
    }

    #[test]
    fn bind_recovers_when_holder_yields() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let port = free_port();
        let holder = UdpSocket::bind(("0.0.0.0", port)).unwrap();
        holder
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        // Holder thread: release the port upon receiving the yield request.
        let t = std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            let _ = holder.recv_from(&mut buf);
            drop(holder);
        });

        let socket =
            bind_rx_socket(port, true, Duration::from_secs(5)).expect("port freed after yield");
        assert_eq!(socket.local_addr().unwrap().port(), port);
        t.join().unwrap();
    }
}

#[cfg(test)]
mod send_size_tests {
    use super::export::MAX_STATE_DATAGRAM;
    use super::*;

    /// A datagram of the largest size the live state is split into leaves the
    /// sender's own socket and arrives whole. macOS and the BSDs refuse a UDP
    /// send larger than the socket's send buffer, which starts at 9,216 bytes
    /// there, so this only passes on them when the sender has raised it.
    #[test]
    fn a_maximum_size_state_datagram_leaves_the_sender_socket() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let SocketAddr::V4(target) = receiver.local_addr().unwrap() else {
            unreachable!("bound to an IPv4 address");
        };
        let sender = OscSender::new(target).unwrap();

        send_raw_filtered(
            &sender.socket,
            &sender.clients,
            &vec![0x5a; MAX_STATE_DATAGRAM],
            |_| true,
        );

        let mut buf = vec![0u8; 70_000];
        let len = receiver.recv(&mut buf).expect("the datagram arrives");
        assert_eq!(len, MAX_STATE_DATAGRAM);
    }
}
