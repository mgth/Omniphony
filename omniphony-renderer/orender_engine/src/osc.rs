use anyhow::Result;
use rosc::{OscMessage, OscPacket};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use renderer::live_params::RendererControl;
use runtime_control::HostControlHandler;

mod client_registry;
pub(crate) mod decode;
mod dispatch;
mod export;
#[cfg(test)]
mod file_config_tests;
mod gaintable;
mod guard;
#[cfg(test)]
mod handoff_tests;
mod hrtf_upload;
mod inbound;
mod keeper;
mod measurement;
mod metadata_emit;
mod peer;
mod playout;
mod profiles;
mod recompute;
mod relay;
mod remote_auth;
#[cfg(test)]
mod remote_tests;
mod state_emit;
#[cfg(test)]
mod stream_tests;
mod telemetry;
mod tls;
mod transport;

pub use self::telemetry::MeterTimings;

use self::client_registry::OscClientRegistry;
use self::dispatch::{
    ControlOutcome, RealtimeSeqState, handle_control_message, hrtf_upload_peer_closed,
    hrtf_upload_waited, store_upload_peer_closed, store_upload_waited,
};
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
/// comes back. `None` until a `yield_port` reply carries it, or the word of a
/// standby this instance did not displace ([`standby_announced`]).
static RESUME_TARGET: Mutex<Option<u16>> = Mutex::new(None);

/// The authenticated port that standby keeps relaying on, when its reply or
/// its word named one: this machine's remote clients are then its,
/// relayed to this engine, and the pairing requests this engine is asked go
/// to its resume port ([`RESUME_TARGET`]). Set and cleared with it.
static RELAYED_BY: Mutex<Option<u16>> = Mutex::new(None);

/// The standby's resume port and the port it relays on, when an engine
/// stands by and relays to this one.
fn relayed_by() -> Option<(u16, u16)> {
    let standby = (*RESUME_TARGET.lock().unwrap())?;
    let relay = (*RELAYED_BY.lock().unwrap())?;
    Some((standby, relay))
}

/// A `/omniphony/control/yield_port` sent to the local holder of the RX
/// port, and the socket its reply comes back on. A standby-capable holder
/// replies with [`STANDBY_RESUME_REPLY`], carrying the port on which it will
/// accept a later `resume` and, when it keeps the authenticated listener, the
/// port it relays on: stashed in [`RESUME_TARGET`] and [`RELAYED_BY`]. A
/// holder that just shuts down (older, or non-standby) sends no reply.
///
/// The socket stays open, and is read, for as long as the negotiation for
/// the port lasts ([`bind_rx_socket`]): a busy holder can answer late, and
/// still release the port in time. It sends the reply before it lets the
/// port go, so the reply is in by the time the port binds.
///
/// The request goes to the address this instance listens on ([`local_address`]):
/// two engines sharing a config share `render.osc_bind`, and a holder bound to
/// `127.0.0.2` never sees a datagram sent to `127.0.0.1`.
///
/// It is sent from that address too: a holder bound to every address learns
/// from it where this engine's stream transport listens, and relays its
/// authenticated clients there ([`relay_address`]).
struct YieldAsk {
    socket: UdpSocket,
    target: (Ipv4Addr, u16),
}

impl YieldAsk {
    /// Ask the holder of `rx_port` to yield. `None`: no socket to ask from.
    fn send(bind: Ipv4Addr, rx_port: u16) -> Option<Self> {
        // `127.0.0.1` where this engine's address cannot be bound (macOS has
        // no other loopback address): its control port cannot bind there
        // either.
        let socket = UdpSocket::bind((local_address(bind), 0))
            .or_else(|_| UdpSocket::bind("127.0.0.1:0"))
            .ok()?;
        let ask = Self {
            socket,
            target: (local_address(bind), rx_port),
        };
        ask.resend();
        // Asked even when the reply cannot be read without waiting.
        ask.socket.set_nonblocking(true).ok()?;
        Some(ask)
    }

    /// Ask again, from the same socket: a reply to either request is read.
    fn resend(&self) {
        let msg = OscMessage {
            addr: runtime_control::osc_contract::CONTROL_YIELD_PORT.to_string(),
            args: vec![],
        };
        if let Ok(bytes) = rosc::encoder::encode(&OscPacket::Message(msg)) {
            let _ = self.socket.send_to(&bytes, self.target);
        }
    }

    /// Take the replies received so far, without waiting.
    fn take_replies(&self) {
        let mut buf = [0u8; 256];
        loop {
            match self.socket.recv_from(&mut buf) {
                Ok((len, _)) => note_yield_reply(&buf[..len]),
                // Windows reports a request that found the port closed on
                // the next receive; a reply may still be behind it.
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
                Err(_) => return,
            }
        }
    }
}

/// Stash what a holder's reply to a yield request says.
fn note_yield_reply(datagram: &[u8]) {
    let Ok((_, OscPacket::Message(reply))) = decode::decode_datagram(datagram) else {
        return;
    };
    if let Some((resume, relay)) = yield_reply(&reply) {
        *RESUME_TARGET.lock().unwrap() = Some(resume);
        *RELAYED_BY.lock().unwrap() = relay;
        log::info!("standby holder will resume on port {resume}");
        if let Some(relay) = relay {
            log::info!(
                "remote control: the standby keeps the authenticated listener on \
                 port {relay} and relays its clients to this engine"
            );
        }
    }
}

/// The resume port and, when it relays, the relay port a standby names in
/// its [`STANDBY_RESUME_REPLY`]; `None` for any other message.
fn yield_reply(reply: &OscMessage) -> Option<(u16, Option<u16>)> {
    let port = |at: usize| match reply.args.get(at) {
        Some(rosc::OscType::Int(port)) => u16::try_from(*port).ok(),
        _ => None,
    };
    (reply.addr == STANDBY_RESUME_REPLY)
        .then(|| port(0))
        .flatten()
        .map(|resume| (resume, port(1)))
}

/// The [`STANDBY_RESUME_REPLY`] of a standby that takes `resume` on
/// `resume_port` and relays on `relay_port`, when it does.
pub(crate) fn yield_reply_packet(resume_port: u16, relay_port: Option<u16>) -> Option<Vec<u8>> {
    let ports = std::iter::once(resume_port).chain(relay_port);
    rosc::encoder::encode(&OscPacket::Message(OscMessage {
        addr: STANDBY_RESUME_REPLY.to_string(),
        args: ports.map(|p| rosc::OscType::Int(i32::from(p))).collect(),
    }))
    .ok()
}

/// Tell the engine holding the control port, at `holder`, that this one
/// stands by on `resume_socket` and relays, in the words of its yield reply.
/// For a holder that never asked it to yield, and so was told nothing: one
/// that took the port when the engine before it left, before this one could
/// take it back. The others know already, and ignore it, as does an engine
/// that predates it. Nothing is said by a standby that does not relay.
fn announce_standby(resume_socket: &UdpSocket, holder: SocketAddrV4) {
    let Some(relay) = inbound::running_front_port() else {
        return;
    };
    if let Ok(local) = resume_socket.local_addr()
        && let Some(packet) = yield_reply_packet(local.port(), Some(relay))
    {
        let _ = resume_socket.send_to(&packet, holder);
    }
}

/// A standby's word ([`announce_standby`]) received on the control port:
/// its resume port, when this engine is to send pairing requests there from
/// now on. Only an engine with no pairing desk heeds it: its own listener
/// could not open (the standby holds the port), its config asks for none, or
/// remote control is the renderer service's.
/// Only from the socket the word names, on `127.0.0.1` as every resume
/// socket is: no client on another machine, relayed or not, and none on this
/// one speaks for another socket.
/// Recorded as a yield reply is, unless this engine displaced another
/// standby, which it still has to resume: the engines this process starts
/// next forward there too, and the last one resumes the standby as it leaves.
fn standby_announced(msg: &OscMessage, from: &Peer, pairing: &Pairing) -> Option<u16> {
    let Pairing::Off(_) = pairing else {
        return None;
    };
    let (resume, Some(relay)) = yield_reply(msg)? else {
        return None;
    };
    match from {
        Peer::Udp(SocketAddr::V4(from))
            if *from.ip() == Ipv4Addr::LOCALHOST && from.port() == resume => {}
        _ => return None,
    }
    let mut target = RESUME_TARGET.lock().unwrap();
    if target.is_none_or(|known| known == resume) {
        *target = Some(resume);
        *RELAYED_BY.lock().unwrap() = Some(relay);
    }
    log::info!(
        "remote control: an engine standing by keeps the authenticated listener on port {relay} \
         and relays its clients to this engine; pairing requests go on to it (port {resume})"
    );
    Some(resume)
}

/// The loopback address a program on this machine reaches the engine at,
/// for a control port bound to `bind`: that address when it is a loopback
/// one (`127.0.0.2`), `127.0.0.1` when the port listens on every interface.
/// Where the holder of the RX port is asked to yield, where the stream
/// transport listens, and where the engine's replies come from. Never an
/// outside address: the holder only takes `yield_port` from loopback, and
/// the stream transport is loopback only.
pub fn local_address(bind: Ipv4Addr) -> Ipv4Addr {
    if bind.is_loopback() {
        bind
    } else {
        Ipv4Addr::LOCALHOST
    }
}

/// Where a standby bound to `bind` relays its authenticated clients: the
/// loopback address the engine that took its control port listens on.
///
/// A standby bound to a loopback address only hears a yield request sent
/// to that address, which is the requester's own ([`local_address`]): so,
/// its own. A standby bound to every address hears one sent to any
/// loopback address: the requester's is the one it asked from
/// ([`YieldAsk`]). `127.0.0.1` when there is none (a request that did not
/// come from loopback), as before the requester said.
fn relay_address(bind: Ipv4Addr, requester: Option<Ipv4Addr>) -> Ipv4Addr {
    if bind.is_loopback() {
        return bind;
    }
    requester
        .filter(Ipv4Addr::is_loopback)
        .unwrap_or(Ipv4Addr::LOCALHOST)
}

/// The socket every reply and state bundle leaves through. On a control
/// port bound to a loopback address other than `127.0.0.1`, it is bound to
/// that address: a client that asked `127.0.0.2` only takes the engine's
/// answers from `127.0.0.2`, and a datagram from a wildcard socket to a
/// loopback client would come from `127.0.0.1` (a monitoring target on
/// another machine is then sent to apart, `Peer::send_with`). Otherwise any
/// address, so a client on the network (`0.0.0.0`) is reached from the
/// interface that leads to it. Also any address when the address cannot be
/// bound (only `127.0.0.1` exists on macOS): the engine still runs, its
/// control port then failing to bind there too.
fn reply_socket(bind: Ipv4Addr) -> std::io::Result<UdpSocket> {
    if bind.is_loopback() && bind != Ipv4Addr::LOCALHOST {
        match UdpSocket::bind((bind, 0)) {
            Ok(socket) => {
                self::peer::LOOPBACK_BOUND_SENDERS.store(true, Ordering::Relaxed);
                return Ok(socket);
            }
            Err(e) => {
                log::warn!("OSC: cannot send from {bind} ({e}); replies leave from any address")
            }
        }
    }
    UdpSocket::bind("0.0.0.0:0")
}

/// Send `/omniphony/control/resume` to the standby port we recorded when we took
/// the RX port over, so the displaced standby re-acquires it. Called as this
/// instance releases the port (mpv quit / `orender_destroy`).
fn send_resume_to_standby() {
    let target = RESUME_TARGET.lock().unwrap().take();
    *RELAYED_BY.lock().unwrap() = None;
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

/// The renderer service as this machine has it. Not asked in tests, which
/// play every role themselves and must not depend on whether the machine
/// running them has the service installed: [`keeper::keeper`]'s own tests
/// cover each answer, and a test that needs another sets
/// [`TEST_RENDERER_SERVICE`] under [`test_support::SERIAL`].
#[cfg(not(test))]
fn machine_renderer_service() -> sys::RendererService {
    sys::renderer_service()
}
#[cfg(test)]
fn machine_renderer_service() -> sys::RendererService {
    *TEST_RENDERER_SERVICE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}
/// The renderer service the engines a test starts see: none, unless the
/// test says otherwise.
#[cfg(test)]
static TEST_RENDERER_SERVICE: Mutex<sys::RendererService> =
    Mutex::new(sys::RendererService::NotInstalled);

/// Dynamic resume socket allocated by the yield handler when this instance is
/// asked to stand by, until the render loop's standby path takes it to
/// listen for `CONTROL_RESUME`: from then on it is that engine's own
/// ([`OscSender::enter_standby`]). With it, the loopback address the
/// request came from, when it came from one ([`relay_address`]).
static RESUME_SOCKET: Mutex<Option<(UdpSocket, Option<Ipv4Addr>)>> = Mutex::new(None);

/// Allocate the dynamic resume port for a standby handoff and stash its socket,
/// with the loopback address the requester asked from. Returns the chosen
/// port so the yield handler can advertise it to the requester (mpv).
///
/// One socket per handover: while the one made for an earlier request still
/// waits for the standby to take it, it is advertised again. Two players may
/// ask before the port is free, and either may win it: the port each was told
/// has to be the one the standby listens on. The address kept is that of the
/// last to ask; it only matters to a standby bound to every address
/// ([`relay_address`]), asked from two different loopback ones.
///
/// The socket is non-blocking so the standby listener can poll. It answers the
/// pairing requests forwarded to it, a client list among them, so it sends
/// a datagram as large as the engine's own socket does.
pub(crate) fn prepare_standby_resume_port(requester: Option<Ipv4Addr>) -> Option<u16> {
    let mut pending = RESUME_SOCKET.lock().unwrap();
    if let Some((sock, latest)) = pending.as_mut()
        && let Ok(local) = sock.local_addr()
    {
        *latest = requester;
        return Some(local.port());
    }
    let sock = UdpSocket::bind("127.0.0.1:0").ok()?;
    sock.set_nonblocking(true).ok()?;
    ensure_send_buffer(&sock);
    let port = sock.local_addr().ok()?.port();
    *pending = Some((sock, requester));
    Some(port)
}

/// Reservation socket from [`negotiate_rx_port`]: keeps the RX port HELD
/// between the pre-flight negotiation and the real listener bind. Without it
/// the port would sit free during the whole engine build (bridge load, table
/// generation — seconds), long enough for Studio's auto-start watchdog to
/// probe it, spawn a fresh standby, and have that standby steal the
/// live-state sidecar meant for this instance.
static PORT_RESERVATION: Mutex<Option<(u16, UdpSocket)>> = Mutex::new(None);

/// The OSC listener currently registered in THIS process ([`LocalRelease`]:
/// its stop flag and its handoff; the entry outlives a standby until the
/// sender starts a listener again or is dropped). A successor
/// engine built while the old one is still alive — mpv switching audio tracks
/// creates the new track's engine before tearing the old one down — signals it
/// to drop the port directly, instead of the multi-second UDP yield wait that a
/// same-process, non-`--osc-yield` holder would just ignore (the cause of the
/// seconds-long stall on track change). External standby holders live in another
/// process and are handled by the UDP yield dance below, untouched.
static LOCAL_RX_RELEASE: Mutex<Option<Arc<LocalRelease>>> = Mutex::new(None);

/// How long to wait for the local listener to notice its stop-flag, exit,
/// hand its live state over (at most one config read and one sidecar
/// write, see [`write_live_handoff_sidecar`]) and drop its socket (its read timeout is 200 ms). Far
/// below [`YIELD_REBIND_BUDGET`].
const LOCAL_RELEASE_GRACE: Duration = Duration::from_millis(800);

/// What a successor in this process reaches of the listener it replaces: the
/// listener's stop flag, and the handoff of what that listener accepted.
///
/// The successor reads its configuration as soon as it holds the port, while
/// the engine it replaces is still alive (mpv creates the new track's engine
/// before it destroys the old one). So the handoff cannot wait for that
/// engine's `Drop`: the listener thread itself writes the live sidecar before
/// it lets go of the port, and the successor, which polls the bind, cannot
/// read before that.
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
    /// only when the sender binds the port again for a new listener. A
    /// sender starts with nothing to hand over: until it has held the port,
    /// whoever holds it owns the live state, and this sender's teardown
    /// (one whose first bind failed, the port held by an engine that would
    /// not yield) must not replace that owner's handoff with its own state.
    handed_off: Mutex<bool>,
}

impl LocalRelease {
    fn new(stop: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            stop,
            handoff_requested: AtomicBool::new(false),
            // Nothing held yet: armed by the first successful bind.
            handed_off: Mutex::new(true),
        })
    }

    /// Run `capture` unless this listener's state was already handed over,
    /// and count it as handed over from then on. Whoever comes second waits
    /// for the capture in progress: the listener thread does so before it
    /// releases the port. Counted before the capture runs, so that one
    /// that panics (the listener unwinding frees the port) is not retried
    /// after the port is gone.
    fn hand_off_once(&self, capture: impl FnOnce()) {
        let mut handed_off = self.handed_off.lock().unwrap_or_else(|e| e.into_inner());
        if !*handed_off {
            *handed_off = true;
            capture();
        }
    }

    /// The sender took its entry out of the registry to start a listener of
    /// its own: whatever a successor asked of the listener that is gone (its
    /// stop, its handoff) is not asked of the next one. Called once the
    /// entry has left the registry, after which no successor reaches these
    /// flags.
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
    bind: Ipv4Addr,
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
    let first_err = match UdpSocket::bind((bind, rx_port)) {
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
        // takes its entry out under the same lock (and withdraws what was
        // asked of it once out), so no request reaches the listener it
        // starts next. The request before the stop flag, which the listener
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
            match UdpSocket::bind((bind, rx_port)) {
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
                            "OSC RX port {}: the local listener has not let go within {} ms; \
                             still waiting for it through the yield path",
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
    let ask = YieldAsk::send(bind, rx_port);
    let take_replies = || {
        if let Some(ask) = &ask {
            ask.take_replies();
        }
    };
    let start = std::time::Instant::now();
    let mut resent = false;
    loop {
        std::thread::sleep(YIELD_REBIND_POLL);
        let bound = UdpSocket::bind((bind, rx_port));
        // Read before deciding anything: who keeps remote control is said
        // in the reply, which comes before the port is free.
        take_replies();
        match bound {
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
                    if let Some(ask) = &ask {
                        ask.resend();
                    }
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
pub fn negotiate_rx_port(bind: Ipv4Addr, rx_port: u16) -> bool {
    match bind_rx_socket(bind, rx_port, true, YIELD_REBIND_BUDGET) {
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
    /// "Mute static objects" mutes this slot's channel: it is on, and the
    /// channel is not moving (`SpatialRenderer::channel_muted_as_static`).
    pub still: bool,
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
        set_text(&mut self.name, &source.name);
        self.x = source.x;
        self.y = source.y;
        self.z = source.z;
        self.coord_mode.clone_from(&source.coord_mode);
        self.direct_speaker_index = source.direct_speaker_index;
        self.gain = source.gain;
        self.priority = source.priority;
        self.size = source.size;
        self.fixed = source.fixed;
        set_text(&mut self.label, &source.label);
        self.kind = source.kind;
        self.still = source.still;
    }
}

/// The memory of a text kept for the next one, in bytes, when that is shorter:
/// a name of any length is not left behind in every object that had it.
const KEPT_TEXT: usize = 256;

/// `text` is `source` from now on, in the memory it has when that will do.
pub(crate) fn set_text(text: &mut String, source: &str) {
    if text.capacity() > KEPT_TEXT.max(source.len()) {
        *text = String::new();
    }
    text.clear();
    text.push_str(source);
}

#[cfg(test)]
mod text_tests {
    use super::*;

    /// A long name is not left behind where it was, and a short one takes no
    /// memory of its own.
    #[test]
    fn a_text_is_replaced_in_place_but_for_a_long_one() {
        let mut text = String::from("a name");
        let memory = text.as_ptr();
        set_text(&mut text, "other");
        assert_eq!((text.as_str(), text.as_ptr()), ("other", memory));
        let long = "n".repeat(100_000);
        set_text(&mut text, &long);
        assert_eq!(text, long);
        set_text(&mut text, "short");
        assert_eq!(text, "short");
        assert!(text.capacity() <= KEPT_TEXT);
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
    still: bool,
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
            still: o.still,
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
        self.fixed == o.fixed && self.label == o.label && self.still == o.still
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
    /// Keeps the locality probe this engine advertises (`locality` in its
    /// capabilities) for as long as the sender exists: the file goes with
    /// the last engine of the process that holds it.
    locality: Option<runtime_control::locality::Holder>,
    /// Stop flag for the background OSC listener thread.
    listener_stop: Arc<AtomicBool>,
    /// This sender's entry in [`LOCAL_RX_RELEASE`] while it listens: the
    /// stop flag above and the one handoff of what the listener accepted.
    local_release: Arc<LocalRelease>,
    /// Join handle for the background OSC listener thread.
    listener_thread: Mutex<Option<JoinHandle<()>>>,
    /// RX port the listener last bound, so `resume` re-acquires the same one.
    rx_port: u16,
    /// Address the RX port is bound to (`render.osc_bind`): loopback unless
    /// the host opened it with [`OscSender::listening_on`].
    rx_bind: Ipv4Addr,
    /// Where the authenticated listener for clients on other machines binds
    /// (`render.remote_control_port`), when the config asks for one.
    remote_control: Option<std::net::SocketAddrV4>,
    /// Where that listener keeps its identity and its clients, when not the
    /// engine's config directory (the tests).
    remote_control_dir: Option<std::path::PathBuf>,
    /// The authenticated listener once open: kept through standby, when it
    /// relays its clients to the engine that took the control port, and
    /// ended with the listener otherwise ([`inbound::RemoteFront`]).
    remote_front: Option<Arc<inbound::RemoteFront>>,
    /// Stop flag + handle for the standby resume-listener thread (active only
    /// while this instance is standing by, waiting for `resume`).
    standby_stop: Arc<AtomicBool>,
    /// The thread gives back the resume socket it watched when it ends.
    standby_thread: Mutex<Option<JoinHandle<Option<UdpSocket>>>>,
    /// What this engine's standby gave back, kept after a resume that found
    /// the port still held: it stands by again on that socket, where the
    /// engine holding the port still resumes it and forwards pairing. This
    /// engine's own, once taken from [`RESUME_SOCKET`] (which only hands a
    /// new one from the yield handler to the standby): no other engine of
    /// the process takes or closes it. `Some(None)` when the standby gave
    /// nothing back (its thread failed): it stands by again without one,
    /// rather than on whatever socket the process slot holds then.
    resume_socket: Option<Option<UdpSocket>>,
    /// The loopback address the engine that took the control port asked
    /// from ([`RESUME_SOCKET`]), kept with [`Self::resume_socket`]: where
    /// this engine's standby relays.
    standby_requester: Option<Ipv4Addr>,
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
    /// Signalled by the listener `resume` started once it has applied the
    /// handed-off live state; `resume` waits on it.
    adopted: Option<std::sync::mpsc::Receiver<()>>,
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

    /// Nothing reported yet ([`Default`], for a `static`).
    const fn new() -> Self {
        Self {
            last: None,
            held_back: 0,
        }
    }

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
        ControlOutcome::NotApplied(reason) => (osc_contract::CONTROL_ERROR_NOT_APPLIED, reason),
        ControlOutcome::NotAllowed(reason) => (osc_contract::CONTROL_ERROR_NOT_ALLOWED, reason),
        ControlOutcome::Stale(reason) => (osc_contract::CONTROL_ERROR_STALE_DESTINATION, reason),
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
    limiter.report(format_args!(
        "OSC: {} from {src}: {}",
        transport::bounded(addr, transport::ECHOED_ADDRESS_MAX),
        transport::bounded(&message, transport::ERROR_MESSAGE_MAX)
    ));
    send_control_error(socket, src, addr, code, &message);
}

impl OscSender {
    pub fn new(default_target: SocketAddrV4) -> Result<Self> {
        Self::listening_on(default_target, Ipv4Addr::LOCALHOST)
    }

    /// A sender whose control port will be bound to `bind`
    /// (`render.osc_bind`): `0.0.0.0` opens it to the network, a loopback
    /// address other than `127.0.0.1` keeps it to this machine at that
    /// address (its local clients hear it from there; a monitoring target
    /// on another machine is still sent to).
    pub fn listening_on(default_target: SocketAddrV4, bind: Ipv4Addr) -> Result<Self> {
        let socket = reply_socket(bind)?;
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
            locality: Some(runtime_control::locality::Holder::new()),
            local_release: LocalRelease::new(Arc::clone(&listener_stop)),
            listener_stop,
            listener_thread: Mutex::new(None),
            rx_port: 0,
            rx_bind: bind,
            remote_control: None,
            remote_control_dir: None,
            remote_front: None,
            standby_stop: Arc::new(AtomicBool::new(false)),
            standby_thread: Mutex::new(None),
            resume_socket: None,
            standby_requester: None,
            listener_bound: false,
            stream_bound: false,
            adopt_live_on_listen: false,
            adopted: None,
        })
    }

    /// Publishes the live head pose on `/state/head_pose` to this server's
    /// clients, throttled to ~30 Hz like the OSC-fed pose: what the
    /// head-tracker helper's poses go out through, since they never cross
    /// the listener.
    pub fn head_pose_publisher(&self) -> crate::head_tracker::PosePublisher {
        let socket = Arc::clone(&self.socket);
        let clients = Arc::clone(&self.clients);
        Arc::new(move |ctrl: &RendererControl| maybe_broadcast_head_pose(ctrl, &socket, &clients))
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

    /// Where the next [`Self::start_listener`] opens the authenticated
    /// listener for clients on other machines (`docs/remote-control.md`);
    /// `None`, the default, opens none.
    pub fn set_remote_control(&mut self, addr: Option<std::net::SocketAddrV4>) {
        self.remote_control = addr;
    }

    /// Keep the authenticated listener's identity and clients in `dir`
    /// rather than in the engine's config directory.
    #[cfg(test)]
    pub(crate) fn set_remote_control_dir(&mut self, dir: std::path::PathBuf) {
        self.remote_control_dir = Some(dir);
    }

    /// Advertise no locality probe: for a sender that may outlive every
    /// exit path that would remove it (the library's process-wide degraded
    /// reporter), and that has no engine whose files a client could share.
    /// Its clients treat it as remote, which is always safe.
    pub fn without_locality(&mut self) {
        self.locality = None;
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

        // Out of the same-process registry first, whatever it still says of
        // this sender (its entry outlives a standby): no successor reaches
        // this sender's flags from here on, so a request it made before is
        // seen by the listener stopping below (which then hands over; the
        // successor still has to win the port back from this sender's
        // rebind), and none can come in between that
        // stop and the withdrawal after it. Left there, a bind that finds the
        // port held by another process for a moment (a resume sent before the
        // departing host has let go) would "release" this sender's own
        // listener: raise the very stop flag the listener about to start
        // reads, which then ends at once and leaves the host deaf while it
        // reports that it listens.
        {
            let mut local = LOCAL_RX_RELEASE.lock().unwrap();
            if local
                .as_ref()
                .is_some_and(|entry| Arc::ptr_eq(entry, &self.local_release))
            {
                *local = None;
            }
        }
        if let Some(handle) = self.listener_thread.lock().unwrap().take() {
            self.listener_stop.store(true, Ordering::Release);
            let _ = handle.join();
        }
        // Whatever was asked of the listener that is gone (its stop, its
        // handoff) is not asked of the next one.
        self.local_release.withdraw_request();
        // Whatever listener ran before is gone, and with it its stream port.
        self.stream_bound = false;

        if !self.rx_bind.is_loopback() {
            log::warn!(
                "OSC: the control port listens on {}:{rx_port}, reachable from the network \
                 (render.osc_bind); remote clients cannot reach the controls that touch \
                 files or the process",
                self.rx_bind
            );
        }
        let rx_socket =
            match bind_rx_socket(self.rx_bind, rx_port, request_yield, YIELD_REBIND_BUDGET) {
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
        // On the loopback address the datagrams are taken at: two engines on
        // 127.0.0.2 and 127.0.0.3 share a port number, each its own.
        let stream_ip = local_address(self.rx_bind);
        let tcp_listener = match std::net::TcpListener::bind((stream_ip, bound_port)) {
            Ok(listener) => Some(listener),
            Err(e) => {
                log::warn!(
                    "OSC: stream transport unavailable on {stream_ip}:{bound_port} ({e}); \
                     datagrams only"
                );
                None
            }
        };
        // The authenticated listener for clients on other machines: the one
        // kept through a standby this listener resumes from, a new one when
        // the config asks for it, or none when the engine this one took the
        // control port from keeps it and relays (`keeper`).
        let checks = relay::RelayChecks {
            control: control.clone(),
            host: host_handler.clone(),
        };
        let running = self
            .remote_front
            .as_ref()
            .filter(|front| front.is_running())
            .map(Arc::clone);
        // A standby an engine before this one was told of may have stopped
        // since, unnoticed when nobody asked to pair.
        if let Some((standby, _)) = relayed_by() {
            forget_a_gone_standby(standby);
        }
        let keeper = match running {
            Some(_) => keeper::Keeper::Itself,
            None => keeper::keeper(
                relayed_by(),
                sys::is_renderer_service(),
                machine_renderer_service,
                self.remote_control.is_some(),
            ),
        };
        let remote_listener = match (&keeper, running, self.remote_control) {
            (keeper::Keeper::Itself, Some(front), _) => {
                front.set_checks(checks);
                Some(Ok(front))
            }
            (keeper::Keeper::Itself, None, Some(addr)) => {
                let dir = self
                    .remote_control_dir
                    .clone()
                    // Next to this engine's config (`RendererControl::stores`),
                    // never another engine's of the same process.
                    .or_else(|| match control.as_ref() {
                        Some(control) => control.stores().dir(),
                        None => renderer::managed_files::config_dir(),
                    });
                let opened =
                    inbound::RemoteListener::open(addr, dir.as_deref()).and_then(|listener| {
                        inbound::RemoteFront::start(listener, checks)
                            .map_err(|e| format!("could not start the authenticated listener: {e}"))
                    });
                if let Ok(front) = &opened {
                    self.remote_front = Some(Arc::clone(front));
                }
                Some(opened)
            }
            _ => None,
        };
        // What a pairing request is answered with: the desk, the standby that
        // keeps it, or why there is none.
        let mut pairing = match (&remote_listener, keeper) {
            (Some(Ok(front)), _) => Pairing::Desk(front.desk()),
            (Some(Err(reason)), _) => Pairing::Off(ListenerOff {
                unconfigured: false,
                why: format!("the authenticated listener is off: {reason}"),
            }),
            (None, keeper::Keeper::Standby { standby, relay }) => {
                if self.remote_control.is_some() {
                    log::info!(
                        "remote control: the engine standing by keeps the authenticated \
                         listener (port {relay}) and relays its clients here; this engine \
                         opens none, and sends pairing requests on to it"
                    );
                }
                Pairing::Forward { standby }
            }
            (None, keeper) => {
                if let keeper::Keeper::Service(why) = &keeper
                    && self.remote_control.is_some()
                {
                    log::warn!("remote control: no authenticated listener: {why}");
                }
                Pairing::Off(listener_off(keeper))
            }
        };
        let remote_listener = remote_listener.and_then(Result::ok);
        let stream_bound = tcp_listener.is_some();
        let (feeds, inbound) = inbound::spawn_feeds(
            Arc::new(rx_socket),
            tcp_listener,
            remote_listener,
            Arc::clone(&clients),
            Arc::clone(&stop),
        )?;
        // Register this listener so a same-process successor (mpv track switch)
        // can reclaim the port instantly instead of timing out the UDP yield.
        {
            let mut local = LOCAL_RX_RELEASE.lock().unwrap();
            // The port is this sender's again: what the listener about to
            // start accepts is handed over afresh, before the entry is there
            // for a successor to find.
            self.local_release.rearm();
            *local = Some(Arc::clone(&self.local_release));
        }
        let local_release = Arc::clone(&self.local_release);
        log::info!("OSC listener ready on port {}", rx_port);

        // Taken only once the bind above succeeded: a resume that could not
        // re-acquire the port re-arms standby, and the next attempt must still
        // adopt the handoff.
        let adopt_live = std::mem::take(&mut self.adopt_live_on_listen);
        // Dropped by the listener once the adoption is done (or if the
        // thread never runs it), which is what `resume` waits for.
        let adoption_done = adopt_live.then(|| {
            let (done, adopted) = std::sync::mpsc::sync_channel::<()>(0);
            self.adopted = Some(adopted);
            done
        });

        let handle = std::thread::Builder::new()
            .name("osc-listener".into())
            .spawn(move || {
                let mut realtime_seq = RealtimeSeqState::default();
                // The SOFA upload in progress, if any: this thread's, so it
                // goes when the listener does (standby, shutdown).
                let mut hrtf_upload = hrtf_upload::HrtfUpload::with_idle_timeout(
                    hrtf_upload::listener_idle_timeout(),
                );
                // The upload into a store in progress, if any: the same.
                let mut store_upload = runtime_control::file_upload::FileUpload::with_idle_timeout(
                    hrtf_upload::listener_idle_timeout(),
                );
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
                drop(adoption_done);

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
                    let wait_started = std::time::Instant::now();
                    let received = inbound.recv_timeout(Duration::from_millis(200));
                    // Before the packet is dispatched: one that comes after
                    // an upload's idle time does not revive it.
                    let waited = wait_started.elapsed();
                    hrtf_upload_waited(&mut hrtf_upload, waited);
                    store_upload_waited(&mut store_upload, waited, &socket, &clients);
                    // A test holds the dispatcher here, a packet in hand.
                    #[cfg(test)]
                    if let Ok(inbound::Inbound::Packet { from, .. }) = &received {
                        remote_tests::dispatch_hold_point(from);
                    }
                    match received {
                        Ok(inbound::Inbound::Closed(peer)) => {
                            hrtf_upload_peer_closed(&mut hrtf_upload, &peer);
                            store_upload_peer_closed(&mut store_upload, &peer, &socket, &clients);
                        }
                        // A connection whose credential was revoked or
                        // replaced since: what it queued before is dropped,
                        // never dispatched with the role it no longer has.
                        Ok(inbound::Inbound::Packet { from, .. }) if from.is_revoked() => {}
                        // The credit goes back once the packet is dispatched,
                        // at the end of this arm.
                        Ok(inbound::Inbound::Packet {
                            bytes,
                            from,
                            credit: _credit,
                        }) => {
                            let src = &from;
                            let len = bytes.len();
                            match decode::decode_datagram(&bytes) {
                                Ok((_, OscPacket::Message(msg)))
                                    if msg.addr == osc_contract::REGISTER =>
                                {
                                    let client = resolve_register_addr(src, &msg.args);
                                    match clients.register(&client) {
                                        Some((is_new, metering_enabled)) => {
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
                                        // The registry is full: not served.
                                        None => log::debug!(
                                            "OSC client {client} not registered: {} clients already",
                                            client_registry::MAX_CLIENTS
                                        ),
                                    }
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

                                // A standby this engine did not displace
                                // says where pairing requests go.
                                Ok((_, OscPacket::Message(msg)))
                                    if msg.addr == STANDBY_RESUME_REPLY =>
                                {
                                    if let Some(standby) = standby_announced(&msg, src, &pairing) {
                                        pairing = Pairing::Forward { standby };
                                    }
                                }

                                // Pairing a client of another machine, asked
                                // from this one (docs/remote-control.md).
                                Ok((_, OscPacket::Message(msg))) if is_pairing(&msg.addr) => {
                                    let reply = match &pairing {
                                        Pairing::Forward { standby }
                                            if src.role() == runtime_control::remote_policy::Role::Local =>
                                        {
                                            forward_pairing(msg, *standby, instance_epoch, src.clone(), Arc::clone(&socket))
                                        }
                                        // Refused before any desk is looked at.
                                        Pairing::Forward { .. } => Some(pairing_reply(
                                            &msg,
                                            src.role(),
                                            Err(&ListenerOff { unconfigured: false, why: String::new() }),
                                            instance_epoch,
                                        )),
                                        Pairing::Desk(desk) => {
                                            Some(pairing_reply(&msg, src.role(), Ok(desk), instance_epoch))
                                        }
                                        Pairing::Off(off) => {
                                            Some(pairing_reply(&msg, src.role(), Err(off), instance_epoch))
                                        }
                                    };
                                    if let Some(bytes) = reply.as_ref().and_then(pair_reply_packet) {
                                        let _ = src.send(&socket, &bytes);
                                    }
                                }

                                // ── Live-parameter control messages ─────────────────────────────────
                                // One alone, or all of a guarded bundle's:
                                // the same checks for each (`guard`).
                                Ok((_, packet)) if guard::carries_controls(&packet, &bytes) => {
                                    if let Some(ref ctrl) = control {
                                        let current = guard::Current::of(ctrl, instance_epoch);
                                        let controls = guard::controls(packet, &bytes, current)
                                            .unwrap_or_else(|refused| {
                                                report_control_outcome(
                                                    &socket,
                                                    src,
                                                    osc_contract::CONTROL_GUARD,
                                                    refused,
                                                    &mut control_errors,
                                                );
                                                Vec::new()
                                            });
                                        for msg in controls {
                                            #[cfg(test)]
                                            guard::tests::about_to_dispatch(src);
                                            // Revoked since the bundle's first
                                            // control: the rest is dropped, as
                                            // the packets behind it are.
                                            if src.is_revoked() {
                                                break;
                                            }
                                            let outcome = if measurement.as_ref().is_some_and(|service| service.active()) {
                                                ControlOutcome::NotAllowed("a measurement session owns the renderer; end it before changing settings".into())
                                            } else { handle_control_message(
                                                &msg,
                                                src,
                                                ctrl,
                                                host_handler.as_ref(),
                                                &mut realtime_seq,
                                                &mut hrtf_upload,
                                                &mut store_upload,
                                                &socket,
                                                &clients,
                                                &gaintable_cache,
                                            ) };
                                            report_control_outcome(
                                                &socket,
                                                src,
                                                &msg.addr,
                                                outcome,
                                                &mut control_errors,
                                            );
                                        }
                                    }
                                }

                                // Any other packet (incl. bundles) may be a
                                // head-tracking feed on a user-configured address
                                // (e.g. SensorsOSC `/android/rotationvector`).
                                Ok((_, packet)) => {
                                    // A viewer watches: its packets move nothing.
                                    if let Some(ref ctrl) = control
                                        && src.role() >= runtime_control::remote_policy::Role::Operator
                                    {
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
                // dispatched any more, so what was accepted is final: write
                // the handoff once, and only then let go of the port. What
                // still arrives on the port is dropped with it, never half
                // applied.
                if stop.load(Ordering::Acquire)
                    && local_release.handoff_requested.load(Ordering::SeqCst)
                {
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

    /// Stop and join the listener thread, which frees the port; with
    /// `hand_over`, the thread hands the live state over first, once out of
    /// its dispatch loop (`LocalRelease`), as for a successor in this process.
    fn stop_listener_handing_over(&self, hand_over: bool) {
        if hand_over {
            self.local_release
                .handoff_requested
                .store(true, Ordering::SeqCst);
        }
        self.listener_stop.store(true, Ordering::Release);
        if let Some(handle) = self.listener_thread.lock().unwrap().take() {
            let _ = handle.join();
        }
        self.local_release
            .handoff_requested
            .store(false, Ordering::SeqCst);
    }

    /// Give the port up for good (the teardown): the listener thread hands
    /// the live state over once out of its dispatch loop, then frees the
    /// port; with no listener running, this thread writes it. `keep_live`
    /// false is a reload, whose contract is to discard the live state: the
    /// state is marked handed over first, so that a successor's request
    /// coinciding with the reload does not make the listener write it
    /// (unless the listener had already begun that write: the port went to
    /// the successor first).
    fn release_port(&self, keep_live: bool) {
        if !keep_live {
            self.local_release.hand_off_once(|| {});
        }
        self.stop_listener_handing_over(keep_live);
        self.hand_off_live_state();
    }

    /// The handoff write itself, outside the once-latch and the listener
    /// thread, for the tests of what [`write_live_handoff_sidecar`] writes.
    #[cfg(test)]
    fn write_live_handoff_sidecar(&self) {
        write_live_handoff_sidecar(self.control.as_ref(), self.host_handler.as_deref());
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
        // Standing by already: nothing to hand off or release, and the
        // standby goes on on its own resume socket.
        if self.standby_thread.lock().unwrap().is_some() {
            return;
        }
        // Its own, kept by a resume that failed, with the address of the
        // engine that holds the port; else the one the yield handler made
        // and advertised, with the address the request came from: looked
        // at now, taken once the listener has stopped (below).
        let kept = self.resume_socket.take();
        let after_failed_resume = kept.is_some();
        if kept.is_none() {
            self.standby_requester = RESUME_SOCKET
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|(_, requester)| *requester);
        }
        let (rx_bind, rx_port) = (self.rx_bind, self.rx_port);
        let stand_by = |front: Option<&Arc<inbound::RemoteFront>>, requester| {
            if let Some(front) = front.filter(|f| f.is_running()) {
                let player = relay_address(rx_bind, requester);
                front.stand_by(SocketAddrV4::new(player, rx_port));
            }
        };

        // The authenticated listener stays: its clients are relayed to the
        // engine that takes the control port. Said before the listener
        // stops, which would otherwise take it along.
        stand_by(self.remote_front.as_ref(), self.standby_requester);

        // Hand off any unsaved live state to the successor (e.g. the mpv-embedded
        // renderer that just asked us to yield) *before* we release the RX port.
        // The successor's `negotiate_rx_port` waits for the port to free, then
        // `from_paths` reads `config + sidecar` — so writing before the port
        // frees guarantees it sees the file. Without this a live import
        // (or any unsaved edit) made in this instance was stranded in memory and
        // mpv came up on the stale on-disk config. Mirrors the `Drop` handoff,
        // except we stay alive and keep our in-memory state for a later resume.
        // Written by the listener thread once it is out of its dispatch loop,
        // before it frees the port: what it accepted up to then is in the
        // handoff, and nothing after. Once: a standby entered again after a
        // resume that could not rebind (the taker still holds the port)
        // writes nothing, the taker owns the live state.
        self.stop_listener_handing_over(true);
        // No listener to write it (none was running).
        self.hand_off_live_state();
        self.listener_stop.store(false, Ordering::Release);
        self.listener_bound = false;
        self.stream_bound = false;
        // A yield request the listener answered while it stopped asked for
        // the standby this is: left set, it would stand this engine by again
        // once it resumes, with no engine to relay to.
        let _ = sys::shutdown::take_standby_request();

        // Taken once the listener has stopped: a yield request it answered
        // meanwhile (the requester asks again halfway through its wait, or
        // another player asks too) advertised it as well. Relayed afresh if
        // that one came from elsewhere.
        let resume_socket = match kept {
            Some(kept) => kept,
            None => {
                let (socket, requester) = RESUME_SOCKET.lock().unwrap().take().unzip();
                let requester = requester.flatten();
                if requester != self.standby_requester {
                    stand_by(self.remote_front.as_ref(), requester);
                    self.standby_requester = requester;
                }
                socket
            }
        };

        // The pairing requests the engine taking the port sends on: answered
        // on the resume socket, by the listener this engine keeps.
        let desk = self
            .remote_front
            .as_ref()
            .filter(|front| front.is_running())
            .map(|front| front.desk());
        let no_listener = ListenerOff {
            unconfigured: false,
            why: "the engine standing by has no authenticated listener".to_string(),
        };
        let instance_epoch = self.instance_epoch;
        let holder = SocketAddrV4::new(relay_address(rx_bind, self.standby_requester), rx_port);
        let stop = Arc::clone(&self.standby_stop);
        stop.store(false, Ordering::Relaxed);
        let handle = std::thread::Builder::new()
            .name("osc-standby".into())
            .spawn(move || {
                // Given back however this ends (the thread's result): a
                // resume that finds the port still held stands by again on
                // the same socket, the one the engine holding the port
                // resumes and forwards pairing to.
                // A pairing request with the longest name the engine reads.
                let mut buf = vec![0u8; 64 << 10];
                let announce = || {
                    if let Some(socket) = &resume_socket {
                        announce_standby(socket, holder);
                    }
                };
                // A resume that found the port held: maybe by an engine that
                // took it as the one before left. Told at once, and again at
                // each probe below, since it may not be listening yet.
                if after_failed_resume {
                    announce();
                }
                let mut last_probe = std::time::Instant::now();
                loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    // Primary path: a `resume` on the advertised dynamic port.
                    if let Some(sock) = &resume_socket {
                        if let Ok((len, from)) = sock.recv_from(&mut buf) {
                            if let Ok((_, OscPacket::Message(msg))) =
                                decode::decode_datagram(&buf[..len])
                            {
                                if msg.addr == runtime_control::osc_contract::CONTROL_RESUME {
                                    sys::shutdown::request_resume();
                                    break;
                                }
                                // Bound to loopback: whoever asks is on this
                                // machine, as a client of the control port is.
                                if is_pairing(&msg.addr) {
                                    // Its own instance: the engine that
                                    // forwards the request checked the one
                                    // it named, and puts its own on the
                                    // answer.
                                    let reply = pairing_reply(
                                        &msg,
                                        runtime_control::remote_policy::Role::Local,
                                        desk.as_ref().ok_or(&no_listener),
                                        instance_epoch,
                                    );
                                    if let Some(bytes) = pair_reply_packet(&reply)
                                        && let Err(e) = sock.send_to(&bytes, from)
                                    {
                                        log::warn!(
                                            "remote control: could not answer a pairing request \
                                             forwarded from {from} ({} bytes): {e}",
                                            bytes.len()
                                        );
                                    }
                                }
                            }
                        }
                    }
                    // Safety net: if mpv crashed without sending `resume`, the RX
                    // port simply frees up. Probe it occasionally (test-bind,
                    // release immediately so `resume` can re-bind cleanly).
                    if last_probe.elapsed() >= Duration::from_secs(2) {
                        last_probe = std::time::Instant::now();
                        match UdpSocket::bind((rx_bind, rx_port)) {
                            Ok(probe) => {
                                drop(probe);
                                sys::shutdown::request_resume();
                                break;
                            }
                            // Held, by the engine this one yielded to or by
                            // one that came after it, unseen from here.
                            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => announce(),
                            Err(_) => {}
                        }
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                resume_socket
            })
            .ok();
        *self.standby_thread.lock().unwrap() = handle;
    }

    /// Resume from standby: stop the resume-watch thread and re-acquire the RX
    /// port (re-binding `rx_port`, asking any lingering holder to yield).
    /// With the port taken, returns once the listener has adopted the live
    /// state the departing host handed off (at most 10 s).
    pub fn resume(&mut self) -> Result<()> {
        self.standby_stop.store(true, Ordering::Relaxed);
        let socket = self
            .standby_thread
            .lock()
            .unwrap()
            .take()
            .and_then(|handle| handle.join().ok().flatten());
        self.standby_stop.store(false, Ordering::Relaxed);
        // The host that just handed the port back wrote its unsaved live state
        // to the sidecar as it went; the listener we are about to start picks
        // it up. Without this we would come back on our pre-yield state and
        // silently discard everything done while the other host held the port.
        self.adopt_live_on_listen = true;
        let rx_port = self.rx_port;
        let started = self.start_listener(rx_port, true);
        // The resume socket goes once the port is ours again. Kept when it is
        // not: this engine stands by again on it ([`Self::enter_standby`]),
        // where the engine holding the port still resumes it and forwards
        // pairing.
        self.resume_socket = if started.is_ok() && self.is_listening() {
            self.standby_requester = None;
            None
        } else {
            // With no standby since (a resume asked twice), the one kept
            // before.
            Some(socket.or_else(|| self.resume_socket.take().flatten()))
        };
        // Return once the listener has applied the handed-off state: what
        // the caller does next (the engine takes its head tracker back)
        // must follow the returned settings, not the pre-yield ones.
        if let Some(adopted) = self.adopted.take()
            && adopted.recv_timeout(Duration::from_secs(10))
                == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        {
            log::warn!("standby resume: the handed-off state took over 10 s to apply");
        }
        started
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

impl OscSender {
    /// Whether dropping this server now would send a resume to a standby
    /// renderer of another process: it holds the RX port as this process's
    /// current listener (not superseded by a same-process successor, a
    /// track change) and a displaced standby left its resume port. What the
    /// engine checks to yield its head tracker before the drop.
    pub(crate) fn resumes_external_standby_on_drop(&self) -> bool {
        let still_port_owner = LOCAL_RX_RELEASE
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|entry| Arc::ptr_eq(entry, &self.local_release));
        still_port_owner && RESUME_TARGET.lock().unwrap().is_some()
    }
}

impl Drop for OscSender {
    fn drop(&mut self) {
        // What the render path queued goes out before the goodbye below.
        self.telemetry.shutdown();

        // Are we still the current same-process RX-port registrant? A successor
        // engine (mpv switching audio tracks) overwrites LOCAL_RX_RELEASE with
        // its own entry when it reclaims the port in `start_listener`, which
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
        // Written by the listener thread once it is out of its dispatch loop
        // (`release_port`).
        let reloading = sys::ShutdownHandle::is_restart_from_config_requested();
        let keep_live = !reloading || sys::ShutdownHandle::is_restart_keeping_live();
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

        self.release_port(keep_live);
        // Also stop + join the standby resume-watch thread if this engine is
        // dropped while in standby (RX port yielded to an mpv-embedded renderer).
        // Without this it outlives the OscSender, probing `rx_port` after its
        // owner is gone — a live thread leaked per destroy/create cycle.
        self.standby_stop.store(true, Ordering::Relaxed);
        // The resume socket this engine stands by on (given back by that
        // thread, or kept by a resume that failed) goes with it: the engine
        // that holds the port then finds nobody standing by.
        if let Some(handle) = self.standby_thread.lock().unwrap().take() {
            drop(handle.join());
        }
        self.resume_socket = None;
        // The authenticated listener, kept through a standby: its clients,
        // relayed or not, go with the engine.
        if let Some(front) = self.remote_front.take() {
            front.stop_and_join();
        }
        // Deregister from the same-process release registry only if we are still
        // the entry there: a successor may have overwritten it, before this
        // drop (`still_port_owner`) or while the listener wrote the handoff.
        let mut local = LOCAL_RX_RELEASE.lock().unwrap();
        if local
            .as_ref()
            .is_some_and(|entry| Arc::ptr_eq(entry, &self.local_release))
        {
            *local = None;
        }
    }
}

/// Write the unsaved live-state handoff sidecar so a successor instance
/// (a restarting CLI, or the mpv-embedded renderer taking the RX port over)
/// picks the changes up. Best-effort. Written when the state is unsaved, or
/// when it runs another profile than the file's active one (a clean handoff,
/// `live_saved`); otherwise nothing is written and the overlay this process
/// consumed is dropped (kept when the file fails to parse), so that the next
/// read in this process is the file's. A no-op without a config path. Written **while the RX port is still held** (by the
/// listener thread, before it frees the port), or by a sender with no
/// listener running: the FFI host settles port ownership before reading the
/// config (`negotiate_rx_port` → `from_paths` → `load_or_default_with_live`),
/// so a sidecar written before the port frees is guaranteed to be consumed. A
/// failed write still counts as the handoff: the port goes with it, and a
/// retry after that would be the late sidecar this ordering prevents. Called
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
    let Some(path) = control.config_path.lock().as_ref().cloned() else {
        return;
    };
    // Unsaved changes are worth handing over, and so is which profile
    // runs when the file has another one active; a clean state of the
    // file's own profile would hand over nothing.
    if !runtime_control::persist::live_handoff_wanted(control, &path) {
        // An overlay consumed earlier is the file's state by now (a clean
        // host of the file's active profile): the next instance in this
        // process reads the file, not that copy. Unless the file fails
        // to parse: the copy is then the last state that ran.
        if control.config_status().as_deref()
            != Some(renderer::config::ConfigLoadStatus::ParseError.as_str())
        {
            renderer::config::clear_live_overlay_cache(&path);
        }
        return;
    }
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

/// The orientation components of a pose message: its leading numeric
/// arguments, at most the four a quaternion takes. The first argument that
/// is not a number ends them, so a component that is a string leaves too
/// few for any format instead of letting the next number slide into its
/// place; arguments after them (a sensor app's metadata) are ignored.
/// Whether each is finite is for [`parse_pose`], which knows how many the
/// format reads.
///
/// Sensor apps pick their own tag for the same reading, so this goes through
/// the shared parser rather than deciding again which tags count.
fn collect_f32(args: &[rosc::OscType]) -> Vec<f32> {
    args.iter()
        .map_while(|a| runtime_control::osc::parse_f32_arg(Some(a)))
        .take(4)
        .collect()
}

/// The pose `format` reads from `components` ([`collect_f32`]). A component
/// the format reads that is not finite refuses the message; one past them
/// (a fourth number after Euler angles or a rotation vector) is metadata.
/// `auto` and `quat` read four when there are four, so a fourth that is not
/// finite refuses them, instead of `auto` falling back to the three before
/// it as a rotation vector.
fn parse_pose(
    format: renderer::binaural::HeadTrackingFormat,
    components: &[f32],
) -> Option<renderer::binaural::HeadPose> {
    use renderer::binaural::HeadTrackingFormat::{Euler, RotVec};
    let read = match format {
        Euler | RotVec => 3,
        _ => 4,
    };
    let used = &components[..components.len().min(read)];
    used.iter()
        .all(|v| v.is_finite())
        .then(|| format.parse(used))
        .flatten()
}

#[cfg(test)]
mod pose_argument_tests {
    use super::{collect_f32, parse_pose};
    use renderer::binaural::HeadTrackingFormat;
    use rosc::OscType::{self, Double, Float, Int, String as Str};

    fn parse(format: HeadTrackingFormat, args: &[OscType]) -> bool {
        parse_pose(format, &collect_f32(args)).is_some()
    }

    /// A component that is not a number, or not finite, refuses the
    /// message in every format: no later number takes its place. Metadata
    /// after complete components is still ignored.
    #[test]
    fn a_pose_component_out_of_place_refuses_the_message() {
        use HeadTrackingFormat::{Auto, Euler, Quat, RotVec};
        let bad = Str("bad".into());
        for format in [Auto, Quat, RotVec, Euler] {
            assert!(
                !parse(format, &[Float(0.0), Float(0.0), bad.clone(), Float(1.0)]),
                "{format:?}"
            );
            assert!(
                !parse(format, &[bad.clone(), Float(0.0), Float(0.0), Float(1.0)]),
                "{format:?}"
            );
            assert!(
                !parse(
                    format,
                    &[Float(f32::NAN), Float(0.0), Float(0.0), Float(1.0)]
                ),
                "{format:?}"
            );
            assert!(
                !parse(
                    format,
                    &[
                        Float(0.0),
                        Float(f32::INFINITY),
                        Float(0.0),
                        Float(1.0),
                        Float(0.0)
                    ]
                ),
                "{format:?}"
            );
        }
        // A last component that is not finite refuses the message, also in
        // `auto`, where the three numbers before it would otherwise read as
        // a rotation vector.
        for last in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            for format in [Auto, Quat] {
                assert!(
                    !parse(format, &[Float(0.0), Float(0.0), Float(1.0), Float(last)]),
                    "{format:?} {last}"
                );
            }
        }
        // A fourth number after Euler angles or a rotation vector is
        // metadata, finite or not.
        for last in [f32::NAN, f32::INFINITY] {
            assert!(parse(
                Euler,
                &[Int(90), Float(0.0), Float(0.0), Float(last)]
            ));
            assert!(parse(
                RotVec,
                &[Float(0.1), Float(0.0), Float(0.0), Float(last)]
            ));
        }
        // Complete components, then metadata: read.
        let meta = Str("sensor-7".into());
        assert!(parse(
            Quat,
            &[Float(0.0), Float(0.0), Float(0.0), Float(1.0), meta.clone()]
        ));
        assert!(parse(
            Auto,
            &[Float(0.0), Float(0.0), Float(0.0), Float(1.0), meta.clone()]
        ));
        assert!(parse(
            RotVec,
            &[Float(0.1), Float(0.0), Float(0.0), meta.clone()]
        ));
        assert!(parse(
            Euler,
            &[Int(90), Double(0.0), Float(0.0), meta.clone()]
        ));
        // Auto reads three leading numbers as a rotation vector, as before.
        assert_eq!(
            collect_f32(&[Float(0.1), Float(0.0), Float(0.0), meta]),
            vec![0.1, 0.0, 0.0]
        );
        // At most four components are kept.
        assert_eq!(collect_f32(&vec![Float(1.0); 6]).len(), 4);
    }
}

#[cfg(test)]
mod pose_packet_tests {
    use super::apply_head_tracking_packet;
    use rosc::{OscMessage, OscPacket, OscType::Float};

    /// A pose message whose fourth number is not finite is refused in
    /// `auto` before anything changes: the rendered pose and the last
    /// sample stay those of the message before.
    #[test]
    fn a_non_finite_fourth_component_leaves_the_pose_as_it_was() {
        let control = renderer::test_support::fixture_control();
        control.live.write().binaural.tracking.address = Some("/rot".into());
        let send = |args: Vec<f32>| {
            let packet = OscPacket::Message(OscMessage {
                addr: "/rot".into(),
                args: args.into_iter().map(Float).collect(),
            });
            apply_head_tracking_packet(&packet, &control)
        };
        let state = || {
            let live = control.live.read();
            (live.binaural.head_pose, live.binaural.tracking.last_raw)
        };
        // A quarter turn about z, as a rotation vector (the quaternion's
        // vector part, sin 45°): not the half turn `[0, 0, 1]` would read as.
        assert!(send(vec![0.0, 0.0, std::f32::consts::FRAC_1_SQRT_2]));
        let before = state();
        for last in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(!send(vec![0.0, 0.0, 1.0, last]), "{last}");
            assert_eq!(state(), before, "{last}");
        }
    }
}

/// Apply a head-tracking packet if its address matches the configured tracking
/// address. Recurses into bundles (sensor apps often batch readings). Reads the
/// config from the live params and writes them only on a match.
/// Returns `true` if the pose was updated.
fn apply_head_tracking_packet(packet: &OscPacket, ctrl: &RendererControl) -> bool {
    match packet {
        OscPacket::Message(msg) => {
            // Most messages are not poses: leave the write lock to those
            // that are, which are checked again under it.
            if !ctrl.live.read().binaural.tracking.accepts_osc(&msg.addr) {
                return false;
            }
            let args = collect_f32(&msg.args);
            // Checked again, decoded with the format in force and committed
            // in one write section, which a change of source or format waits
            // for: no pose read the old way lands after it.
            crate::head_tracker::ingest_osc_pose(ctrl, &msg.addr, |format| {
                parse_pose(format, &args)
            })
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

/// What a pairing request made on the control port is answered with.
enum Pairing {
    /// This engine's authenticated listener.
    Desk(inbound::PairingDesk),
    /// The engine standing by that keeps the listener and relays: the request
    /// goes to its resume socket, on loopback, and its answer comes back.
    Forward { standby: u16 },
    /// None: why, told to whoever asks.
    Off(ListenerOff),
}

fn is_pairing(addr: &str) -> bool {
    matches!(
        addr,
        osc_contract::PAIR_BEGIN
            | osc_contract::PAIR_LIST
            | osc_contract::PAIR_REVOKE
            | osc_contract::PAIR_WITHDRAW
    )
}

/// A pairing answer, as the `/omniphony/pair/reply` datagram.
fn pair_reply_packet(reply: &serde_json::Value) -> Option<Vec<u8>> {
    rosc::encoder::encode(&OscPacket::Message(OscMessage {
        addr: osc_contract::PAIR_REPLY.to_string(),
        args: vec![rosc::OscType::String(reply.to_string())],
    }))
    .ok()
}

/// A pairing request waiting to be forwarded for a client, or the refusals
/// owed to it, in the order it sent them.
/// Each carries the instance of the engine that took it (its heartbeat
/// epoch), which its answer names.
enum Forwarded {
    Ask {
        msg: OscMessage,
        standby: u16,
        instance: i32,
    },
    /// This many requests came while [`FORWARDS_QUEUED_PER_CLIENT`] were
    /// waiting: each is refused, after the ones before it are answered.
    Busy { refused: u32, instance: i32 },
}

/// Requests a client may have waiting for the one being forwarded.
const FORWARDS_QUEUED_PER_CLIENT: usize = 4;

/// The clients with requests being forwarded, each with its line: one
/// worker per client takes them one after another, so its answers come back
/// in the order it asked, and a refusal for asking too much comes after the
/// answers to what it asked before. Each entry holds a
/// [`keeper::ForwardSlot`], so there are few.
static FORWARD_LINES: Mutex<Vec<(Peer, std::collections::VecDeque<Forwarded>)>> =
    Mutex::new(Vec::new());

/// A refusal from the engine of `instance`.
fn forward_refusal(error: &str, instance: i32) -> serde_json::Value {
    serde_json::json!({ "ok": false, "error": error, "instance": instance })
}

/// Why a pairing request that names another instance is refused.
const ANOTHER_INSTANCE: &str = "another engine answers on this port now: nothing was changed";

/// `msg` as the standby is asked it, for the engine of `instance` that
/// forwards it: refused when it names another instance (the engine a client
/// read before this one took the port), as this engine refuses one it
/// answers itself; else without that argument, which names this engine and
/// not the standby.
fn for_this_instance(mut msg: OscMessage, instance: i32) -> Result<OscMessage, serde_json::Value> {
    if let Some(rosc::OscType::Int(meant_for)) = msg.args.last() {
        if *meant_for != instance {
            return Err(forward_refusal(ANOTHER_INSTANCE, instance));
        }
        msg.args.pop();
    }
    Ok(msg)
}

/// The standby's answer, `datagram`, as the engine of `instance` gives it:
/// naming that engine, the one the client asked, and not the standby. An
/// answer that cannot be read as a pairing reply is refused instead.
fn answer_as(datagram: &[u8], instance: i32) -> serde_json::Value {
    let answer = match decode::decode_datagram(datagram) {
        Ok((_, OscPacket::Message(reply))) => match reply.args.first() {
            Some(rosc::OscType::String(json)) => serde_json::from_str(json).ok(),
            _ => None,
        },
        _ => None,
    };
    match answer {
        Some(serde_json::Value::Object(mut answer)) => {
            answer.insert("instance".into(), serde_json::json!(instance));
            serde_json::Value::Object(answer)
        }
        _ => forward_refusal(
            "the engine standing by on this machine gave an answer that cannot be read",
            instance,
        ),
    }
}

const FORWARDS_TOO_MANY: &str = "too many pairing requests at once: ask again in a moment";

/// Send a local client's pairing request on to the standby at `standby`,
/// off the dispatcher's thread, and its answer back to `src`, after the
/// answers to the ones it sent before. The engine forwarding it is the one
/// the client asked, of `instance`: it checks the instance the request
/// names and puts its own on the answer. `Some` is an answer to give at
/// once: no worker could take it, and none was waiting for this client.
fn forward_pairing(
    msg: OscMessage,
    standby: u16,
    instance: i32,
    src: Peer,
    socket: Arc<UdpSocket>,
) -> Option<serde_json::Value> {
    let mut lines = FORWARD_LINES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, line)) = lines.iter_mut().find(|(peer, _)| *peer == src) {
        // In line behind what it sent before, answered or refused there.
        let waiting = line
            .iter()
            .filter(|f| matches!(f, Forwarded::Ask { .. }))
            .count();
        if waiting < FORWARDS_QUEUED_PER_CLIENT {
            line.push_back(Forwarded::Ask {
                msg,
                standby,
                instance,
            });
        } else if let Some(Forwarded::Busy {
            refused,
            instance: of,
        }) = line.back_mut()
            && *of == instance
        {
            *refused = refused.saturating_add(1);
        } else {
            line.push_back(Forwarded::Busy {
                refused: 1,
                instance,
            });
        }
        return None;
    }
    // Nothing of this client's is waiting: a refusal now is in its order.
    let Some(slot) = keeper::ForwardSlot::take() else {
        return Some(forward_refusal(FORWARDS_TOO_MANY, instance));
    };
    lines.push((
        src.clone(),
        std::collections::VecDeque::from([Forwarded::Ask {
            msg,
            standby,
            instance,
        }]),
    ));
    // Started with the lines held: the worker finds its line, and a thread
    // that cannot be started leaves none behind.
    let worker = src.clone();
    let spawned = std::thread::Builder::new()
        .name("osc-pair-forward".into())
        .spawn(move || {
            let _slot = slot;
            forward_in_line(&worker, &socket);
        });
    match spawned {
        Ok(_) => None,
        Err(e) => {
            lines.retain(|(peer, _)| *peer != src);
            Some(forward_refusal(
                &format!("could not ask the engine standing by: {e}"),
                instance,
            ))
        }
    }
}

/// Forward `src`'s requests one after another, until its line is empty.
fn forward_in_line(src: &Peer, socket: &UdpSocket) {
    // A worker that panics takes its line with it: a line left without a
    // worker would hold the client's requests unanswered. Only then: a
    // worker that returns has removed its line itself, and the client may
    // already have a new one, with a worker of its own.
    struct LineGone<'a>(&'a Peer);
    impl Drop for LineGone<'_> {
        fn drop(&mut self) {
            if !std::thread::panicking() {
                return;
            }
            FORWARD_LINES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(peer, _)| peer != self.0);
        }
    }
    let _gone = LineGone(src);
    loop {
        let next = {
            let mut lines = FORWARD_LINES.lock().unwrap_or_else(|e| e.into_inner());
            let Some(at) = lines.iter().position(|(peer, _)| peer == src) else {
                return;
            };
            match lines[at].1.pop_front() {
                Some(next) => next,
                None => {
                    lines.swap_remove(at);
                    return;
                }
            }
        };
        match next {
            Forwarded::Ask {
                msg,
                standby,
                instance,
            } => {
                let answer = match for_this_instance(msg, instance) {
                    Err(refused) => refused,
                    Ok(msg) => match keeper::forward_pairing(&msg, standby) {
                        Ok(datagram) => answer_as(&datagram, instance),
                        Err(why) => {
                            forget_a_gone_standby(standby);
                            forward_refusal(&why, instance)
                        }
                    },
                };
                if let Some(bytes) = pair_reply_packet(&answer) {
                    let _ = src.send(socket, &bytes);
                }
            }
            Forwarded::Busy { refused, instance } => {
                if let Some(bytes) =
                    pair_reply_packet(&forward_refusal(FORWARDS_TOO_MANY, instance))
                {
                    for _ in 0..refused {
                        let _ = src.send(socket, &bytes);
                    }
                }
            }
        }
    }
}

/// Forget the standby at `standby` if it has stopped (a crash, or the
/// renderer service stopped): its resume port is free, and the engines this
/// process starts from now on no longer count on it (`keeper::keeper`
/// decides afresh). A standby that is merely slow still holds its port, and
/// stays. Asked when it did not answer a forwarded request, and by each
/// engine about to count on it.
fn forget_a_gone_standby(standby: u16) {
    if UdpSocket::bind((Ipv4Addr::LOCALHOST, standby)).is_err() {
        return;
    }
    let mut target = RESUME_TARGET.lock().unwrap();
    if *target == Some(standby) {
        *target = None;
        *RELAYED_BY.lock().unwrap() = None;
        log::warn!(
            "remote control: the engine standing by on resume port {standby} has stopped; \
             engines started here from now on decide afresh who keeps remote control"
        );
    }
}

/// Why an engine has no pairing desk.
struct ListenerOff {
    /// The config gives the listener no address: `render.remote_control_port`
    /// is not set, or `render.remote_control_bind` is not an IPv4 address.
    /// Otherwise the listener could not be opened, or remote control is the
    /// renderer service's.
    unconfigured: bool,
    why: String,
}

/// Why an engine that opened no listener has no pairing desk, from who
/// [`keeper::keeper`] said keeps it.
fn listener_off(keeper: keeper::Keeper) -> ListenerOff {
    match keeper {
        // The service keeps remote control here: the reason says how to
        // start it, not to give this engine's listener an address.
        keeper::Keeper::Service(why) => ListenerOff {
            unconfigured: false,
            why,
        },
        // The config gives the listener no address.
        keeper::Keeper::Nobody(why) => ListenerOff {
            unconfigured: true,
            why,
        },
        // Not reached: `keeper` says Itself only to an engine whose config
        // gives the listener an address, which opens it or says why not.
        keeper::Keeper::Itself => ListenerOff {
            unconfigured: true,
            why: "the authenticated listener is off".to_string(),
        },
        // Not reached either: pairing goes on to the standby instead.
        keeper::Keeper::Standby { relay, .. } => ListenerOff {
            unconfigured: false,
            why: format!("the engine standing by keeps the authenticated listener (port {relay})"),
        },
    }
}

/// The answer to a pairing request (`/omniphony/pair/{begin,list,revoke,withdraw}`):
/// from a client on this machine only, and only while the authenticated
/// listener runs. `Err` is why it does not, told to the one who asks. The
/// answer names this engine's instance (the heartbeat's epoch): a client
/// that asked one engine can tell an answer from the one that took the
/// control port after it.
fn pairing_reply(
    msg: &OscMessage,
    role: runtime_control::remote_policy::Role,
    desk: Result<&inbound::PairingDesk, &ListenerOff>,
    instance_epoch: i32,
) -> serde_json::Value {
    // A request that names the instance it was meant for (an integer last
    // argument) is refused by any other: a client that read one engine's
    // list never revokes or withdraws on the engine that took the port
    // since, however late its request arrives.
    let meant_for = match msg.args.last() {
        Some(rosc::OscType::Int(instance)) => Some(*instance),
        _ => None,
    };
    let mut reply = match meant_for {
        Some(meant_for)
            if meant_for != instance_epoch
                && role == runtime_control::remote_policy::Role::Local =>
        {
            serde_json::json!({ "ok": false, "error": ANOTHER_INSTANCE })
        }
        _ => pairing_answer(msg, role, desk),
    };
    reply["instance"] = serde_json::json!(instance_epoch);
    reply
}

fn pairing_answer(
    msg: &OscMessage,
    role: runtime_control::remote_policy::Role,
    desk: Result<&inbound::PairingDesk, &ListenerOff>,
) -> serde_json::Value {
    use serde_json::json;
    let refuse = |error: &str| json!({ "ok": false, "error": error });
    if role != runtime_control::remote_policy::Role::Local {
        return refuse("pairing is asked from the engine's own machine");
    }
    let desk = match desk {
        Ok(desk) => desk,
        // `listener` says what a client may advise: give the listener an
        // address in the config, or read why the engine opened none.
        Err(off) => {
            return json!({
                "ok": false,
                "error": off.why,
                "listener": if off.unconfigured { "unconfigured" } else { "failed" },
            });
        }
    };
    let text = |index: usize| match msg.args.get(index) {
        Some(rosc::OscType::String(text)) => text.trim().to_string(),
        _ => String::new(),
    };
    let clients = || -> Vec<serde_json::Value> {
        desk.auth
            .clients()
            .into_iter()
            .map(|(name, role)| json!({ "name": name, "role": role.as_str() }))
            .collect()
    };
    match msg.addr.as_str() {
        osc_contract::PAIR_BEGIN => {
            let Some(role) = runtime_control::remote_policy::Role::parse_remote(&text(1)) else {
                return refuse("role must be viewer, operator or admin");
            };
            match desk.auth.begin_code(&text(0), role) {
                Ok(issued) => json!({
                    "ok": true,
                    "code": issued.code,
                    // Whether the name was paired when the code was made,
                    // decided with it: the list a client read before may
                    // be older.
                    "replaces": issued.replaces,
                    "expiresSeconds": remote_auth::CODE_LIFETIME.as_secs(),
                    "fingerprint": desk.fingerprint,
                    "port": desk.port,
                }),
                Err(error) => refuse(&error),
            }
        }
        // The waiting code itself, never a paired client: what a code for a
        // name already paired would replace stays.
        osc_contract::PAIR_WITHDRAW => json!({
            "ok": true,
            "withdrawn": desk.auth.withdraw_code(&text(0), &text(1)),
            "clients": clients(),
        }),
        osc_contract::PAIR_REVOKE => match desk.revoke(&text(0)) {
            Ok(true) => json!({ "ok": true, "clients": clients() }),
            Ok(false) => refuse("no such client"),
            Err(error) => refuse(&error),
        },
        _ => json!({
            "ok": true,
            "clients": clients(),
            "fingerprint": desk.fingerprint,
            "port": desk.port,
            // Which engine a client on this machine is pairing others with:
            // Studio names it (#1048), since the service and a player's
            // engine take the control port in turn.
            "service": runs_as_service(),
        }),
    }
}

/// Whether this engine runs as the operating system's service: the Windows
/// service, where the service manager started it. `false` anywhere else,
/// a Linux unit included: nothing there tells the two runs apart.
fn runs_as_service() -> bool {
    #[cfg(windows)]
    {
        sys::windows::running_as_service()
    }
    #[cfg(not(windows))]
    {
        false
    }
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

    /// The ports [`free_port`] and [`free_port_on_both`] have handed out in
    /// this process. A port is released before its test binds it again, and
    /// the system may give the same number to the next caller: two tests
    /// running in parallel would then start on one port.
    static HANDED_OUT: Mutex<std::collections::BTreeSet<u16>> =
        Mutex::new(std::collections::BTreeSet::new());

    /// `true` the first time `port` is asked for in this process.
    fn first_handed_out(port: u16) -> bool {
        HANDED_OUT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(port)
    }

    /// Grab a free UDP port by binding port 0, then release it. Never the
    /// same port twice in one process.
    pub(super) fn free_port() -> u16 {
        // Kept bound until a new port comes, so the system gives another.
        let mut already_handed_out = Vec::new();
        loop {
            let s = UdpSocket::bind("127.0.0.1:0").unwrap();
            let port = s.local_addr().unwrap().port();
            if first_handed_out(port) {
                return port;
            }
            already_handed_out.push(s);
        }
    }

    /// A port that was free on both transports a moment ago, bound the way
    /// the listener binds them, then released. Never the same port twice in
    /// one process.
    ///
    /// The number comes from the stream side. Asked for a free datagram port,
    /// the system can hand out, time after time, numbers that cannot be bound
    /// for a stream: in use as a loopback connection's ephemeral end, or
    /// inside a range Windows excludes for TCP alone. Where ephemeral ports
    /// come in sequence, a run of candidates taken from the datagram side
    /// can fall in such a stretch whole: on Windows CI eight in a row had no
    /// stream side, in several tests of one run.
    pub(super) fn free_port_on_both() -> u16 {
        // Kept bound until a port passes, so the system gives another.
        let mut refused = Vec::new();
        loop {
            let stream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = stream.local_addr().unwrap().port();
            if UdpSocket::bind(("0.0.0.0", port)).is_ok() && first_handed_out(port) {
                return port;
            }
            refused.push(stream);
            assert!(
                refused.len() < 256,
                "no stream port whose datagram side is free"
            );
        }
    }

    pub(super) fn test_sender() -> OscSender {
        OscSender::new(SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 1)).unwrap()
    }

    /// A sender driving `control` whose listener is bound on both transports
    /// (datagram and stream), and its port.
    ///
    /// [`free_port_on_both`] leaves the port unclaimed until the listener
    /// binds it, and a socket bound to port 0 elsewhere (any test's client)
    /// may be given it meanwhile: the listener then misses a transport, and
    /// the next candidate is tried.
    pub(super) fn listening_sender(control: &Arc<RendererControl>) -> (OscSender, u16) {
        listening_sender_on(control, std::iter::repeat_with(free_port_on_both).take(32))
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
mod head_tracking_packet_tests {
    use super::*;
    use renderer::binaural::{HeadPose, HeadTrackingFormat, HeadTrackingSource};
    use rosc::{OscBundle, OscTime, OscType};

    fn message(addr: &str, args: &[f32]) -> OscPacket {
        OscPacket::Message(OscMessage {
            addr: addr.to_string(),
            args: args.iter().map(|v| OscType::Float(*v)).collect(),
        })
    }

    fn bundle(content: Vec<OscPacket>) -> OscPacket {
        OscPacket::Bundle(OscBundle {
            timetag: OscTime {
                seconds: 0,
                fractional: 1,
            },
            content,
        })
    }

    fn control(source: HeadTrackingSource) -> Arc<RendererControl> {
        let control = renderer::test_support::fixture_control();
        {
            let mut live = control.live.write();
            live.binaural.tracking.address = Some("/rot".into());
            live.binaural.tracking.format = HeadTrackingFormat::Quat;
            live.binaural.tracking.smoothing = 0.0;
            live.binaural.tracking.source = source;
        }
        control
    }

    /// What the packet left: the sample a capture would use, and the pose.
    fn left(control: &RendererControl) -> (bool, HeadPose) {
        let live = control.live.read();
        (
            live.binaural.tracking.last_raw.is_some(),
            live.binaural.head_pose,
        )
    }

    /// A quarter turn about the vertical, as `[x, y, z, w]`.
    const TURN: [f32; 4] = [
        0.0,
        0.0,
        std::f32::consts::FRAC_1_SQRT_2,
        std::f32::consts::FRAC_1_SQRT_2,
    ];

    /// While a helper source is selected, an OSC feed left running on the
    /// configured address neither turns the head nor gives a recenter or a
    /// calibration step a sample: alone, in a bundle, or in a nested one.
    #[test]
    fn a_helper_source_refuses_osc_poses_alone_and_in_bundles() {
        let packets = || {
            [
                message("/rot", &TURN),
                bundle(vec![message("/rot", &TURN)]),
                bundle(vec![
                    message("/other", &TURN),
                    bundle(vec![message("/rot", &TURN), message("/rot", &TURN)]),
                ]),
            ]
        };
        for source in [HeadTrackingSource::Nx, HeadTrackingSource::Sony] {
            let control = control(source);
            for (i, packet) in packets().iter().enumerate() {
                assert!(
                    !apply_head_tracking_packet(packet, &control),
                    "{source:?} packet {i}"
                );
                assert_eq!(left(&control), (false, HeadPose::identity()));
                let mut live = control.live.write();
                assert!(live.binaural.tracking.recenter().is_err());
            }
        }
        // The OSC source takes each of them.
        for (i, packet) in packets().iter().enumerate() {
            let control = control(HeadTrackingSource::Osc);
            assert!(apply_head_tracking_packet(packet, &control), "packet {i}");
            let (sampled, pose) = left(&control);
            assert!(sampled && pose != HeadPose::identity(), "packet {i}");
        }
        // And only on its address.
        let control = control(HeadTrackingSource::Osc);
        assert!(!apply_head_tracking_packet(
            &message("/other", &TURN),
            &control
        ));
        assert_eq!(left(&control), (false, HeadPose::identity()));
    }

    /// A message that carries no orientation (an empty quaternion, a value
    /// that is no number, too few values) is not a sample: it arms no
    /// capture and leaves the pose alone, where the genuine identity does
    /// count as one.
    #[test]
    fn a_message_without_an_orientation_is_no_sample() {
        let nan = f32::NAN;
        let invalid: [&[f32]; 5] = [
            &[0.0, 0.0, 0.0, 0.0],
            &[0.0, nan, 0.0, 1.0],
            &[0.0, 0.0, f32::INFINITY, 1.0],
            &[0.0, 0.0, 1.0],
            &[],
        ];
        for args in invalid {
            let control = control(HeadTrackingSource::Osc);
            for packet in [message("/rot", args), bundle(vec![message("/rot", args)])] {
                assert!(!apply_head_tracking_packet(&packet, &control), "{args:?}");
                assert_eq!(left(&control), (false, HeadPose::identity()), "{args:?}");
                let mut live = control.live.write();
                assert!(live.binaural.tracking.recenter().is_err(), "{args:?}");
            }
            // After a real sample, it neither moves the pose nor replaces it.
            assert!(apply_head_tracking_packet(
                &message("/rot", &TURN),
                &control
            ));
            let before = left(&control);
            let raw = control.live.read().binaural.tracking.last_raw;
            assert!(!apply_head_tracking_packet(
                &message("/rot", args),
                &control
            ));
            assert_eq!(left(&control), before, "{args:?}");
            assert_eq!(control.live.read().binaural.tracking.last_raw, raw);
        }
        // A non-float argument among the four leaves too few values.
        let control = control(HeadTrackingSource::Osc);
        let mixed = OscPacket::Message(OscMessage {
            addr: "/rot".to_string(),
            args: vec![
                OscType::Float(0.0),
                OscType::String("x".into()),
                OscType::Float(0.0),
                OscType::Float(1.0),
            ],
        });
        assert!(!apply_head_tracking_packet(&mixed, &control));
        assert_eq!(left(&control), (false, HeadPose::identity()));

        // The identity is an orientation: a sample, and a recenter on it.
        assert!(apply_head_tracking_packet(
            &message("/rot", &[0.0, 0.0, 0.0, 1.0]),
            &control
        ));
        assert_eq!(left(&control), (true, HeadPose::identity()));
        assert!(control.live.write().binaural.tracking.recenter().is_ok());
    }
}

/// The locality probe lives as long as an engine that advertises it: one
/// engine of the process going (a session destroyed) leaves the probe the
/// other still advertises in place.
#[cfg(test)]
mod locality_tests {
    #[test]
    fn one_engine_going_leaves_the_others_probe() {
        let first = super::test_support::test_sender();
        let second = super::test_support::test_sender();
        let (path, token) = runtime_control::locality::probe().expect("probe written");
        drop(first);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), token);
        assert_eq!(runtime_control::locality::probe().unwrap().1, token);
        drop(second);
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

    /// Where these tests hold or probe the control port: the address the
    /// listener itself binds. Not `0.0.0.0`: Windows lets a socket on one
    /// address and a socket on every address share a port, so a wildcard
    /// holder would not be in the listener's way there, as it is on Unix.
    const HELD: &str = "127.0.0.1";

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
        let holder = UdpSocket::bind((HELD, port)).unwrap();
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

        let socket = bind_rx_socket(Ipv4Addr::LOCALHOST, port, true, YIELD_REBIND_BUDGET)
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
        sender.enter_standby();

        // The taker: still on the port for a moment after its "resume".
        let taker = UdpSocket::bind((HELD, port)).expect("the standby released the port");
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(taker);
        });
        sender.resume().expect("resume");
        release.join().unwrap();

        assert!(sender.is_listening());
        // A listener started on a raised stop flag would be gone by now.
        std::thread::sleep(Duration::from_millis(600));
        assert!(
            !sender.listener_stop.load(Ordering::Relaxed),
            "the resumed listener was told to stop"
        );
        assert!(
            UdpSocket::bind((HELD, port)).is_err(),
            "the resumed listener let go of the port"
        );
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
        let _squatter = UdpSocket::bind((HELD, port)).unwrap();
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
        let ask = YieldAsk::send(Ipv4Addr::LOCALHOST, rx_port).unwrap();
        h.join().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while RESUME_TARGET.lock().unwrap().is_none() && std::time::Instant::now() < deadline {
            ask.take_replies();
            std::thread::sleep(Duration::from_millis(5));
        }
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
    }

    /// A holder busy past the first half-second answers the yield late, and
    /// still lets the port go within the budget: the engine that takes the
    /// port has the answer, and knows the standby keeps remote control.
    #[test]
    fn a_late_yield_reply_is_still_taken() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let port = free_port();
        let holder = UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
        holder
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        *LOCAL_RX_RELEASE.lock().unwrap() = None;
        *RESUME_TARGET.lock().unwrap() = None;
        *RELAYED_BY.lock().unwrap() = None;
        let h = std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            let (_, src) = holder.recv_from(&mut buf).unwrap();
            std::thread::sleep(Duration::from_millis(1_800));
            let reply = OscMessage {
                addr: STANDBY_RESUME_REPLY.to_string(),
                args: vec![rosc::OscType::Int(40_001), rosc::OscType::Int(9_031)],
            };
            let bytes = rosc::encoder::encode(&OscPacket::Message(reply)).unwrap();
            holder.send_to(&bytes, src).unwrap();
            // The port goes with the holder, after its reply.
        });
        let socket = bind_rx_socket(Ipv4Addr::LOCALHOST, port, true, YIELD_REBIND_BUDGET);
        h.join().unwrap();
        assert!(socket.is_ok(), "the port was let go within the budget");
        assert_eq!(relayed_by(), Some((40_001, 9_031)));
        *RESUME_TARGET.lock().unwrap() = None;
        *RELAYED_BY.lock().unwrap() = None;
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
        let socket = bind_rx_socket(Ipv4Addr::LOCALHOST, port, true, Duration::from_millis(200))
            .expect("free port");
        assert_eq!(socket.local_addr().unwrap().port(), port);
    }

    #[test]
    fn bind_fails_after_budget_when_holder_keeps_port_and_yield_was_sent() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let port = free_port();
        let holder = UdpSocket::bind((HELD, port)).unwrap();
        holder
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();

        let err = bind_rx_socket(Ipv4Addr::LOCALHOST, port, true, Duration::from_millis(200))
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

    /// Two engines configured with `osc_bind: 127.0.0.2`: the one that starts
    /// (the player) must ask the standby where it listens. Sent to
    /// `127.0.0.1`, the request reached nobody, the standby kept the port and
    /// the player ran without OSC control.
    #[cfg(not(target_os = "macos"))] // only 127.0.0.1 is configured there
    #[test]
    fn yield_request_reaches_a_holder_on_another_loopback_address() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let bind = Ipv4Addr::new(127, 0, 0, 2);
        let holder = UdpSocket::bind((bind, 0)).unwrap();
        holder
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let port = holder.local_addr().unwrap().port();
        // The standby: releases the port when it is asked to yield, and only
        // then.
        let h = std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            let (len, _) = holder.recv_from(&mut buf).expect("yield datagram");
            let (_, packet) = rosc::decoder::decode_udp(&buf[..len]).expect("valid OSC");
            match packet {
                OscPacket::Message(msg) => {
                    assert_eq!(msg.addr, runtime_control::osc_contract::CONTROL_YIELD_PORT)
                }
                other => panic!("expected a message, got {other:?}"),
            }
        });
        let socket = bind_rx_socket(bind, port, true, Duration::from_secs(3))
            .expect("the holder yields the port");
        assert_eq!(socket.local_addr().unwrap().port(), port);
        h.join().unwrap();
    }

    /// Replies leave from the loopback address the control port is bound
    /// to, and from any address when it is 127.0.0.1 or 0.0.0.0 or when
    /// the address cannot be bound: never a reason for the engine not to
    /// start. A monitoring target on another machine is still reached from
    /// a socket bound to 127.0.0.2, while a local client keeps hearing the
    /// engine from 127.0.0.2 (review remark 69).
    #[test]
    fn replies_leave_from_the_control_ports_address() {
        let ip = |bind| reply_socket(bind).unwrap().local_addr().unwrap().ip();
        let any = std::net::IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        assert_eq!(ip(Ipv4Addr::LOCALHOST), any);
        assert_eq!(ip(Ipv4Addr::UNSPECIFIED), any);
        // macOS has no 127.0.0.2: the engine starts all the same.
        #[cfg(target_os = "macos")]
        assert_eq!(ip(Ipv4Addr::new(127, 0, 0, 2)), any);
        #[cfg(not(target_os = "macos"))]
        {
            let bound = Ipv4Addr::new(127, 0, 0, 2);
            let socket = reply_socket(bound).unwrap();
            assert_eq!(
                socket.local_addr().unwrap().ip(),
                std::net::IpAddr::V4(bound)
            );
            // A local client hears it from 127.0.0.2.
            let client = UdpSocket::bind("127.0.0.1:0").unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            Peer::Udp(client.local_addr().unwrap())
                .send(&socket, b"local")
                .unwrap();
            let mut buf = [0u8; 16];
            let (_, from) = client.recv_from(&mut buf).unwrap();
            assert_eq!(from.ip(), std::net::IpAddr::V4(bound));
            // Another machine (a documentation address, never answered) is
            // reached wherever this machine has a route to it: the socket
            // bound to 127.0.0.2 cannot send there itself.
            let outside: SocketAddr = "192.0.2.1:9".parse().unwrap();
            let routed = UdpSocket::bind("0.0.0.0:0")
                .unwrap()
                .send_to(b"probe", outside)
                .is_ok();
            if routed {
                assert!(
                    socket.send_to(b"direct", outside).is_err(),
                    "loopback reached out"
                );
                Peer::Udp(outside)
                    .send(&socket, b"monitor")
                    .expect("sent from any address");
            }
        }
    }

    #[test]
    fn yield_request_never_leaves_the_machine() {
        assert_eq!(local_address(Ipv4Addr::UNSPECIFIED), Ipv4Addr::LOCALHOST);
        assert_eq!(local_address(Ipv4Addr::LOCALHOST), Ipv4Addr::LOCALHOST);
        assert_eq!(
            local_address(Ipv4Addr::new(127, 0, 0, 2)),
            Ipv4Addr::new(127, 0, 0, 2)
        );
    }

    #[test]
    fn negotiation_reservation_holds_the_port_until_the_listener_binds() {
        // Losing the `free_port` window makes the negotiation ask the local
        // listener to release the port: whichever one a sibling test started.
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let port = free_port();
        assert!(
            negotiate_rx_port(Ipv4Addr::LOCALHOST, port),
            "free port must negotiate"
        );
        // The reservation keeps the port held: an external bind must fail …
        assert_eq!(
            UdpSocket::bind((HELD, port)).unwrap_err().kind(),
            std::io::ErrorKind::AddrInUse
        );
        // … but this process's own listener bind releases it and succeeds.
        let socket = bind_rx_socket(Ipv4Addr::LOCALHOST, port, false, Duration::from_millis(100))
            .expect("listener bind must reuse the reserved port");
        assert_eq!(socket.local_addr().unwrap().port(), port);
    }

    #[test]
    fn bind_recovers_when_holder_yields() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let port = free_port();
        let holder = UdpSocket::bind((HELD, port)).unwrap();
        holder
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        // Holder thread: release the port upon receiving the yield request.
        let t = std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            let _ = holder.recv_from(&mut buf);
            drop(holder);
        });

        let socket = bind_rx_socket(Ipv4Addr::LOCALHOST, port, true, Duration::from_secs(5))
            .expect("port freed after yield");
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

#[cfg(test)]
mod handoff_running_profile {
    use super::*;
    use renderer::config::{Config, live_sidecar_path};
    use renderer::live_params::ProfilesInfo;

    /// A departing host hands its state over when it holds unsaved changes,
    /// and also when it runs another profile than the one the file has
    /// active, which the next instance would otherwise run instead; a clean
    /// host of the file's own profile hands over nothing.
    #[test]
    fn a_departing_host_hands_over_the_profile_it_runs() {
        let dir = renderer::test_support::TempDir::new("orender-handoff-running-profile");
        let path = dir.join("config.yaml");
        let mut file = Config {
            active_profile: Some("b".into()),
            render: Some(Default::default()),
            ..Default::default()
        };
        file.profiles.insert("a".into(), Default::default());
        file.save(&path).unwrap();
        let sidecar = live_sidecar_path(&path);
        for (running, dirty, handed_over) in
            [("a", false, true), ("b", false, false), ("b", true, true)]
        {
            let control = renderer::test_support::fixture_control();
            control.set_config_path(path.clone());
            control.set_profiles_info(ProfilesInfo {
                active: running.into(),
                names: vec!["a".into(), "b".into()],
            });
            if dirty {
                control.mark_dirty();
            }
            let mut sender = test_support::test_sender();
            sender.attach_renderer_control(control);

            sender.write_live_handoff_sidecar();

            assert_eq!(
                sidecar.exists(),
                handed_over,
                "running {running}, dirty {dirty}"
            );
            if handed_over {
                let handed = Config::load(&sidecar).unwrap();
                assert_eq!(handed.active_profile_name(), running);
                assert_eq!(handed.live_saved, !dirty);
            }
            // Its drop hands over again, as a host's quit does.
            drop(sender);
            renderer::config::discard_live_sidecar(&path);
            renderer::config::clear_live_overlay_cache(&path);
        }
    }

    /// A clean host of the file's active profile hands nothing over, and
    /// drops the overlay it consumed at its start: the next instance in the
    /// process reads the file, not that copy. A host on the fallback of a
    /// file that fails to parse keeps it: it is the last state that ran.
    #[test]
    fn a_host_that_hands_nothing_over_drops_its_consumed_overlay() {
        for parse_error in [false, true] {
            let dir = renderer::test_support::TempDir::new(&format!(
                "orender-handoff-drops-overlay-{parse_error}"
            ));
            let path = dir.join("config.yaml");
            let file = Config {
                render: Some(Default::default()),
                ..Default::default()
            };
            file.save(&path).unwrap();
            file.save_without_backup(&live_sidecar_path(&path)).unwrap();
            let _ = Config::load_or_default_with_live(&path);
            assert!(renderer::config::live_overlay_active(&path));
            let control = renderer::test_support::fixture_control();
            control.set_config_path(path.clone());
            control.set_profiles_info(Config::load(&path).unwrap().profiles_info());
            if parse_error {
                control.set_config_status(Some(
                    renderer::config::ConfigLoadStatus::ParseError
                        .as_str()
                        .into(),
                ));
            }
            let mut sender = test_support::test_sender();
            sender.attach_renderer_control(control);

            sender.write_live_handoff_sidecar();

            assert!(!live_sidecar_path(&path).exists(), "nothing handed over");
            assert_eq!(
                renderer::config::live_overlay_active(&path),
                parse_error,
                "parse error: {parse_error}"
            );
            drop(sender);
            renderer::config::clear_live_overlay_cache(&path);
        }
    }
}
