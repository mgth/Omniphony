//! OSC transport: the listener thread and the synthetic feed.
//!
//! Parsing is the Tauri host's `osc_parser.rs` reused verbatim ([`parser`]);
//! the parsed events are applied to the live model by [`dispatch`]. The
//! listener also owns the client side of the renderer protocol: register,
//! heartbeat, re-register on an unknown-client reply, and the NACK timer of
//! the chunked gain-table transfer.
//!
//! Repaint policy: after each packet that changed the model the listener calls
//! the [`Waker`] the UI gave it, coalesced so a burst of per-object messages
//! never asks for more than one frame per ~2.5 ms. When nothing arrives,
//! nothing repaints.

pub mod apply;
pub mod dispatch;
pub mod guard;
#[cfg(test)]
mod guarded_send_tests;
mod link;
#[allow(dead_code)]
pub mod parser;
mod playout;
pub mod state_sync;

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rosc::{OscBundle, OscError, OscMessage, OscPacket, OscTime, OscType, decoder, encoder};

use crate::host::runtime::{StopToken, Worker};
use dispatch::{Change, Live, apply_event};
use guard::{Bundler, Route};
pub use guard::{ControlRx, ControlTx, IssueCell, Issued, Owner, Queued, control_channel};
use link::{Backoff, Link, Received};
use parser::{CoordinateFormat, HeartbeatResponse, is_heartbeat_address, parse_osc_message};
use playout::{Offer, Playout};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
/// Re-register when no heartbeat ack came back for this long. The host's
/// `HEARTBEAT_ACK_TIMEOUT`, so both clients give up after the same delay.
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(10);
const REPAINT_COALESCE: Duration = Duration::from_micros(2500);
/// How long a receive waits when no change is waiting to be shown, so the
/// heartbeat, the snapshot requests and the control channel keep running.
const READ_TIMEOUT: Duration = Duration::from_millis(100);
/// How often the receive wakes while messages are held, to release the ones
/// the listener has reached. Fixed rather than the exact time to the next one,
/// which would change the socket's timeout (a syscall) on every pass; a
/// quarter of a 60 Hz frame is as late as a release can be.
const PLAYOUT_TICK: Duration = Duration::from_millis(4);
/// While `osc_snapshot_ready` is false, re-register this often (host value).
const SNAPSHOT_REQUEST_INTERVAL: Duration = Duration::from_secs(1);
const RECV_BUF: usize = 65_536;
/// How many packets wait for a frame to end before the listener reads no
/// more: a frame lasts milliseconds, and what a renderer sends in that time
/// is far below this.
const WAITING_MAX: usize = 1024;
/// The same in bytes received.
const WAITING_BYTES_MAX: usize = 4 * 1024 * 1024;
/// How long the listener waits for a frame to end before going on to the
/// controls to send; it is woken when the frame ends.
const GATE_PATIENCE: Duration = Duration::from_millis(2);
/// While a local renderer is reached by datagrams, how often the stream is
/// tried again: after a stream closed (the next one may already be up), and
/// for an engine that came up with the stream after this client registered.
/// A refused loopback connection costs next to nothing.
const TCP_PROBE_INTERVAL: Duration = Duration::from_secs(2);
/// Send buffer both sending sockets must have: larger than any UDP payload,
/// like [`RECV_BUF`].
const SEND_BUF: usize = 65_536;

pub type SharedLive = Arc<Mutex<Live>>;

/// Asks whoever shows the model to draw it again. The UI supplies it (egui's
/// `request_repaint` today), so the core never names the toolkit. It is called
/// from the listener thread and must be cheap and non-blocking.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// Transport state shared by panels and host commands. Only the listener
/// changes registration; drawing never guesses connectivity from frame timing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Initializing,
    Connected,
    Reconnecting,
}

pub struct OscStats {
    pub packets: AtomicU64,
    pub messages: AtomicU64,
    pub applied: AtomicU64,
    pub ignored: AtomicU64,
    pub heartbeat_acks: AtomicU64,
    pub registered: AtomicBool,
    /// Advances once per newly acknowledged registration, not per snapshot.
    pub connection_epoch: AtomicU64,
    pub listen_port: AtomicU64,
    /// Milliseconds since `start` at the last received packet.
    pub last_packet_ms: AtomicU64,
    pub start: Instant,
    /// Renderer the client is registered with (None = listen only).
    pub target: Mutex<Option<SocketAddr>>,
    /// The renderer is reached over its stream transport (TCP) right now,
    /// not by datagrams: what sizes the large transfers (#680, step 3).
    pub stream_link: AtomicBool,
    /// Bytes of large transfers (an HRTF upload) queued for the listener and
    /// not yet sent: the sender waits on it, so a file never sits whole in
    /// the control queue (see [`SendWindow`]).
    pub send_window: SendWindow,
    /// The renderer's last goodbye, for the auto-start watchdog.
    pub goodbye: Goodbye,
    /// Held by the listener while it applies what the renderer sent (on
    /// arrival or out of the playout queue) or a reconnection, and by a
    /// session-bound commit from its validation to its last queued command
    /// (`DraftContext::commit`, `SessionToken::with_current`): the profile or the session cannot change
    /// between the two. Taken before the model's lock and before the
    /// connection request's, never under either. A frontend also holds it
    /// for the length of a frame ([`ApplyGate::hold_frame`]).
    pub apply_gate: ApplyGate,
    /// What a command queued now is issued under (`guard`): the listener
    /// writes it with the model, under the gate, so a frame that holds the
    /// gate stamps its commands with the owner of the picture it drew.
    pub issue: Arc<IssueCell>,
}

/// The gate between the listener applying what the renderer sent and
/// whoever needs the session and the profile to stay what they are
/// meanwhile. One thread has it at a time and may take it again while it
/// has it: a commit made during a frame that holds the gate does not wait
/// for itself.
#[derive(Default)]
pub struct ApplyGate {
    held: Mutex<GateHeld>,
    freed: std::sync::Condvar,
}

#[derive(Default)]
struct GateHeld {
    by: Option<std::thread::ThreadId>,
    depth: usize,
    /// Whether one of `depth` is a frame's hold, which no guard gives back.
    frame: bool,
}

/// The gate, until dropped, on the thread that took it.
pub struct ApplyGuard<'a>(&'a ApplyGate, std::marker::PhantomData<*const ()>);

impl Drop for ApplyGuard<'_> {
    fn drop(&mut self) {
        self.0.give_back(false);
    }
}

impl ApplyGate {
    /// Take the gate, waiting for another thread to be done with it.
    pub fn lock(&self) -> ApplyGuard<'_> {
        self.take(false);
        ApplyGuard(self, std::marker::PhantomData)
    }

    /// The gate if no other thread has it.
    pub fn try_lock(&self) -> Option<ApplyGuard<'_>> {
        let me = std::thread::current().id();
        let mut held = self.held.lock().unwrap();
        if held.by.is_some_and(|by| by != me) {
            return None;
        }
        held.by = Some(me);
        held.depth += 1;
        Some(ApplyGuard(self, std::marker::PhantomData))
    }

    /// The gate once no other thread has it, waiting `patience` at most:
    /// woken when it is given back, so a short gap between two frames is
    /// not slept through.
    pub fn lock_within(&self, patience: Duration) -> Option<ApplyGuard<'_>> {
        let me = std::thread::current().id();
        let until = Instant::now() + patience;
        let mut held = self.held.lock().unwrap();
        while held.by.is_some_and(|by| by != me) {
            let left = until.checked_duration_since(Instant::now())?;
            held = self.freed.wait_timeout(held, left).unwrap().0;
        }
        held.by = Some(me);
        held.depth += 1;
        Some(ApplyGuard(self, std::marker::PhantomData))
    }

    /// Hold the gate for a frame: from before the frame reads its input to
    /// after it drew, the listener applies nothing, so the picture a
    /// gesture is read against, the one drawn and the one its commands are
    /// queued for are the same. Held once however often it is asked; given
    /// back by [`Self::release_frame`] on the same thread.
    pub fn hold_frame(&self) {
        self.take(true);
    }

    /// End the frame's hold, if this thread has one.
    pub fn release_frame(&self) {
        self.give_back(true);
    }

    fn take(&self, frame: bool) {
        let me = std::thread::current().id();
        let mut held = self.held.lock().unwrap();
        while held.by.is_some_and(|by| by != me) {
            held = self.freed.wait(held).unwrap();
        }
        if frame {
            if held.by == Some(me) && held.frame {
                return;
            }
            held.frame = true;
        }
        held.by = Some(me);
        held.depth += 1;
    }

    fn give_back(&self, frame: bool) {
        let mut held = self.held.lock().unwrap();
        if held.by != Some(std::thread::current().id()) {
            return;
        }
        if frame {
            if !held.frame {
                return;
            }
            held.frame = false;
        }
        held.depth -= 1;
        if held.depth == 0 {
            held.by = None;
            self.freed.notify_all();
        }
    }
}

/// When the renderer last said goodbye (`STATE_SHUTDOWN`). A renderer that
/// announced its exit is not coming back on its own and frees its port at
/// once, so the auto-start watchdog gives it a short grace instead of the
/// debounce it gives a renderer that merely went quiet. Forgotten when a
/// renderer registers again, when the target changes, and at a spawn.
#[derive(Default)]
pub struct Goodbye {
    at: Mutex<Option<Instant>>,
    /// Unparked when a goodbye is heard, so the grace starts counting down
    /// then rather than at the watchdog's next pass, up to a second later.
    waiter: Mutex<Option<std::thread::Thread>>,
}

impl Goodbye {
    pub fn at(&self) -> Option<Instant> {
        *self.at.lock().unwrap()
    }

    pub(crate) fn heard(&self, now: Instant) {
        *self.at.lock().unwrap() = Some(now);
        if let Some(waiter) = &*self.waiter.lock().unwrap() {
            waiter.unpark();
        }
    }

    pub fn forget(&self) {
        *self.at.lock().unwrap() = None;
    }

    /// Forget the goodbye heard at `seen`, but not one heard since.
    pub fn forget_if(&self, seen: Instant) {
        let mut at = self.at.lock().unwrap();
        if *at == Some(seen) {
            *at = None;
        }
    }

    /// The thread to wake on a goodbye; `None` when it stops.
    pub fn wake(&self, waiter: Option<std::thread::Thread>) {
        *self.waiter.lock().unwrap() = waiter;
    }
}

/// Flow control between a large transfer and the listener: the sender
/// reserves each chunk before queueing it ([`Control::SendCounted`]), and
/// the listener releases it once the chunk has left (or was dropped for want
/// of a target). At most [`SEND_WINDOW_BYTES`] (or one chunk) are queued at a
/// time, so a slow or stalled link slows the transfer instead of letting it
/// fill memory.
#[derive(Default)]
pub struct SendWindow {
    state: Mutex<SendWindowState>,
    freed: std::sync::Condvar,
}

#[derive(Default)]
struct SendWindowState {
    queued: usize,
    closed: bool,
}

/// Bytes a large transfer may have queued for the listener.
pub const SEND_WINDOW_BYTES: usize = 4 << 20;

impl SendWindow {
    /// Wait until `bytes` more fit (one chunk always does when nothing is
    /// queued) and count them. False when the listener is gone, or after
    /// `patience` without any progress: the caller abandons the transfer.
    pub fn reserve(&self, bytes: usize, patience: Duration) -> bool {
        let mut state = self.state.lock().unwrap();
        loop {
            if state.closed {
                return false;
            }
            if state.queued == 0 || state.queued + bytes <= SEND_WINDOW_BYTES {
                state.queued += bytes;
                return true;
            }
            let before = state.queued;
            let (next, timeout) = self.freed.wait_timeout(state, patience).unwrap();
            state = next;
            if timeout.timed_out() && state.queued >= before {
                return false;
            }
        }
    }

    pub fn release(&self, bytes: usize) {
        let mut state = self.state.lock().unwrap();
        state.queued = state.queued.saturating_sub(bytes);
        self.freed.notify_all();
    }

    /// The listener stops: nothing queued will be sent.
    fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        state.queued = 0;
        self.freed.notify_all();
    }

    /// Bytes queued and not yet sent.
    pub fn queued(&self) -> usize {
        self.state.lock().unwrap().queued
    }
}

impl OscStats {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            packets: AtomicU64::new(0),
            messages: AtomicU64::new(0),
            applied: AtomicU64::new(0),
            ignored: AtomicU64::new(0),
            heartbeat_acks: AtomicU64::new(0),
            registered: AtomicBool::new(false),
            connection_epoch: AtomicU64::new(0),
            listen_port: AtomicU64::new(0),
            last_packet_ms: AtomicU64::new(0),
            start: Instant::now(),
            target: Mutex::new(None),
            stream_link: AtomicBool::new(false),
            send_window: SendWindow::default(),
            goodbye: Goodbye::default(),
            apply_gate: ApplyGate::default(),
            issue: Arc::default(),
        })
    }

    pub fn connection_state(&self) -> ConnectionState {
        if self.registered.load(Ordering::Relaxed) {
            ConnectionState::Connected
        } else if self.target.lock().unwrap().is_some() {
            ConnectionState::Reconnecting
        } else {
            ConnectionState::Initializing
        }
    }

    pub fn since_last_packet(&self) -> Option<Duration> {
        if self.packets.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let last = Duration::from_millis(self.last_packet_ms.load(Ordering::Relaxed));
        Some(self.start.elapsed().saturating_sub(last))
    }
}

pub struct ListenerConfig {
    pub listen_port: u16,
    pub register: Option<SocketAddr>,
    /// Ask the renderer for meter streams right after registering
    /// (`/omniphony/control/metering`, the host's `osc_metering_enabled`).
    pub metering: bool,
    /// Hold what describes a block of audio until it is heard (`playout`),
    /// the user's "follow the sound" switch.
    pub playout_sync: bool,
}

/// Messages the UI sends to the renderer through the listener's socket: the
/// control messages of the Tauri host's `OscControlMsg`, plus the debug
/// subscriptions of the energy volumes.
#[derive(Debug, Clone)]
pub enum Control {
    /// One OSC message to the registered renderer (dropped when there is no
    /// target). Every `control_*` command of the host ends up here.
    Send {
        address: String,
        args: Vec<OscType>,
    },
    /// Several messages to the registered renderer that belong together
    /// (one commit: [`ControlTx::grouped`]): one guarded bundle when the
    /// renderer checks guards, the messages in order otherwise.
    SendGroup {
        messages: Vec<OscMessage>,
    },
    /// [`Control::Send`] for a chunk of a large transfer whose `bytes` were
    /// reserved in [`OscStats::send_window`]: released once handled.
    SendCounted {
        address: String,
        args: Vec<OscType>,
        bytes: usize,
    },
    /// Point the client at another renderer: register there, request the
    /// snapshot, restate the metering choice.
    Reconnect {
        request: u64,
        target: SocketAddr,
    },
    /// Toggle the meter streams (sent now and again after every register).
    SetMetering {
        enabled: bool,
    },
    /// Follow the sound: show each block when it is heard (see `playout`).
    SetPlayoutSync {
        enabled: bool,
    },
    SubscribeGainTable {
        have_version: i32,
        speaker_index: i32,
    },
    UnsubscribeGainTable,
    /// Ask the renderer for its whole state now (`CONTROL_STATE_REFRESH`):
    /// something this client waits for is settled by nothing else, and the
    /// listener's own asking (`StateSync::refresh_due`) waits for a packet.
    RefreshState,
}

/// Resolve a `host:port` spec to the renderer's address.
///
/// A literal address takes the fast path; anything else is a hostname, and a
/// hostname means a DNS lookup that can block for as long as the resolver
/// takes. That is why it lives here: nothing on the UI's thread should be
/// waiting on a network service to answer.
pub fn resolve(target: &str) -> Option<SocketAddr> {
    let target = target.trim();
    if let Ok(addr) = target.parse::<SocketAddr>() {
        return addr.is_ipv4().then_some(addr);
    }
    use std::net::ToSocketAddrs;
    target
        .to_socket_addrs()
        .ok()?
        .find(std::net::SocketAddr::is_ipv4)
}

/// Make sure `socket` can send the largest datagram the protocol carries.
///
/// macOS and the BSDs refuse a UDP send larger than the socket's send buffer
/// (`EMSGSIZE`), and that buffer starts at `net.inet.udp.maxdgram`: 9,216
/// bytes, where a backend script runs to 60,000. The buffer is only ever
/// raised: Linux starts well above this, and setting it there would shrink it.
///
/// A failure is logged and the socket kept, since everything under the old
/// limit still goes through.
fn ensure_send_buffer(socket: &UdpSocket) {
    let socket = socket2::SockRef::from(socket);
    if socket.send_buffer_size().is_ok_and(|size| size >= SEND_BUF) {
        return;
    }
    if let Err(e) = socket.set_send_buffer_size(SEND_BUF) {
        log::warn!(
            "[osc] could not raise the send buffer to {SEND_BUF} bytes, larger messages may be refused: {e}"
        );
    }
}

/// Bind the socket and start the listener thread. Returns the bound port so a
/// `0` request can be reported (and fed by the synthetic generator).
pub fn spawn_listener(
    live: SharedLive,
    waker: Waker,
    stats: Arc<OscStats>,
    cfg: ListenerConfig,
) -> std::io::Result<(u16, ControlTx, Worker)> {
    let socket = UdpSocket::bind(("0.0.0.0", cfg.listen_port))?;
    // Every control message leaves through this socket, backend files included.
    ensure_send_buffer(&socket);
    let port = socket.local_addr()?.port();
    socket.set_read_timeout(Some(READ_TIMEOUT))?;
    stats.listen_port.store(u64::from(port), Ordering::Relaxed);
    let (tx, rx) = control_channel(stats.issue.clone());
    let worker = Worker::spawn("osc-listener", move |stop| {
        listener_loop(
            socket,
            port,
            live,
            waker,
            stats,
            cfg.register,
            cfg.metering,
            cfg.playout_sync,
            rx,
            stop,
        )
    })?;
    Ok((port, tx, worker))
}

#[allow(clippy::too_many_arguments)]
fn listener_loop(
    socket: UdpSocket,
    port: u16,
    live: SharedLive,
    waker: Waker,
    stats: Arc<OscStats>,
    register: Option<SocketAddr>,
    metering: bool,
    playout_sync: bool,
    control: ControlRx,
    stop: StopToken,
) {
    let mut buf = vec![0u8; RECV_BUF];
    let mut playout = Playout::new(playout_sync);
    let mut last_heartbeat = Instant::now();
    let mut last_ack = Instant::now();
    let mut last_repaint = Instant::now() - REPAINT_COALESCE;
    // A change applied to the model but not yet handed to the waker, because
    // it landed inside the coalescing window. While one is waiting, the socket
    // waits no longer than the window, so the last packet of a burst still gets
    // its frame when nothing follows it.
    let mut repaint_pending = false;
    // What arrived while a frame held its picture, to apply in order once
    // it ended. `None` is the stream's close, kept in its place: what
    // arrived before it (a last ack among them) must not register again a
    // client whose registration it ended. With each, the link generation
    // it arrived on.
    let mut waiting: std::collections::VecDeque<(Option<OscPacket>, Instant, usize, u64)> =
        Default::default();
    // Advanced when the stream closes: what was received before is of a
    // connection that is no more.
    let mut link_generation = 0u64;
    let mut waiting_bytes = 0usize;
    // The stream's close waits in `waiting`: the registration it ends is
    // still the one published, while the link is already being made anew
    // to whatever answers. Nothing is sent until it is applied.
    let mut close_waits = false;
    // Commands taken off the channel to look behind a reconnection, still to
    // be handled in their turn.
    let mut kept: std::collections::VecDeque<Queued> = Default::default();
    let mut read_timeout = READ_TIMEOUT;
    let mut last_snapshot_request = Instant::now();
    let mut register = register;
    let mut metering = metering;
    *stats.target.lock().unwrap() = register;
    // The way to the renderer: a stream when it is on this machine and
    // serves one, datagrams otherwise (see `link`).
    let mut link = Link::Datagram;
    let mut backoff = Backoff::default();
    let mut bundler = Bundler::default();
    // Commands issued before what answers said what it is (`Route::Held`).
    let mut held: std::collections::VecDeque<(Instant, Queued)> = std::collections::VecDeque::new();
    let mut stale_object_test: Option<Vec<OscType>> = None;
    let mut next_tcp_probe = Instant::now() + TCP_PROBE_INTERVAL;

    if let Some(addr) = register {
        register_with(&mut link, &backoff, &socket, addr, port, metering);
    }

    loop {
        let stream_packet: Vec<u8>;
        // With as much waiting as may wait, nothing more is read (a stream
        // then holds its sender back, datagrams are the socket's to drop):
        // the pass goes on to the controls to send, and the wait is the one
        // on the frame's gate below.
        let full = waiting.len() >= WAITING_MAX || waiting_bytes >= WAITING_BYTES_MAX;
        let received = if full {
            Ok(Received::Timeout)
        } else {
            link.receive(&socket, &mut buf, read_timeout, &mut backoff)
        };
        let incoming = match received {
            Ok(Received::Datagram(n, from)) => Some((&buf[..n], from)),
            Ok(Received::Packet(packet, from)) => {
                stream_packet = packet;
                Some((&stream_packet[..], from))
            }
            Ok(Received::Timeout) => None,
            Ok(Received::StreamClosed) => {
                // The renderer went away, or the port was not an engine's:
                // register again, which tries the stream again when allowed.
                // Under the gate from the flag on: a commit sees the
                // registration ended only together with its context. After
                // what arrived before the close, when some of it waits.
                if waiting.is_empty() {
                    let _applying = stats.apply_gate.lock();
                    if stats.registered.swap(false, Ordering::Relaxed) {
                        let mut model = live.lock().unwrap();
                        end_registration(&mut model);
                        publish_issue(&stats, &model);
                    }
                } else {
                    waiting.push_back((None, Instant::now(), 0, link_generation));
                    close_waits = true;
                }
                repaint_pending = true;
                // What still waits came over the connection that closed.
                // It is applied all the same (the renderer's goodbye, a
                // file it was sending), save an acknowledgement, which
                // would say registered again of a registration nobody
                // answered.
                link_generation += 1;
                if let Some(addr) = register {
                    register_with(&mut link, &backoff, &socket, addr, port, metering);
                }
                None
            }
            Err(e) => {
                log::error!("[osc] recv failed: {e}");
                std::thread::sleep(Duration::from_millis(50));
                None
            }
        };
        match incoming {
            // Replies use a separate ephemeral socket; reject other IPs
            // without starving control draining or shutdown below.
            Some((packet, from)) if accepts_sender(register, from) => {
                let n = packet.len();
                stats.packets.fetch_add(1, Ordering::Relaxed);
                stats
                    .last_packet_ms
                    .store(stats.start.elapsed().as_millis() as u64, Ordering::Relaxed);
                match decode_datagram(packet) {
                    // With when it arrived, not when a frame in progress
                    // let it through.
                    Ok(packet) => {
                        waiting_bytes += n;
                        waiting.push_back((Some(packet), Instant::now(), n, link_generation));
                    }
                    Err(e) => log::debug!("[osc] undecodable packet ({n} bytes): {e:?}"),
                }
            }
            Some(_) | None => {}
        }

        // What arrived goes into the model, in order, unless a frame is
        // holding its picture: it then waits here, and the listener goes
        // on to what does not touch the model (the controls to send, a
        // test's STOP among them, the heartbeat), instead of waiting with
        // it. At `WAITING_MAX` or `WAITING_BYTES_MAX` it reads no more.
        while !waiting.is_empty() {
            // Woken when the frame ends, and no longer than a control may
            // wait to leave.
            let Some(applying) = stats.apply_gate.lock_within(GATE_PATIENCE) else {
                break;
            };
            let Some((packet, arrived, size, generation)) = waiting.pop_front() else {
                break;
            };
            waiting_bytes -= size;
            let Some(packet) = packet else {
                // The stream's close, in its place (see `Received::StreamClosed`).
                close_waits = false;
                if stats.registered.swap(false, Ordering::Relaxed) {
                    let mut model = live.lock().unwrap();
                    end_registration(&mut model);
                    publish_issue(&stats, &model);
                }
                drop(applying);
                repaint_pending = true;
                continue;
            };
            let mut outcome = PacketOutcome {
                closed_link: generation != link_generation,
                ..Default::default()
            };
            {
                let mut model = live.lock().unwrap();
                handle_packet(
                    &packet,
                    &mut model,
                    &stats,
                    &mut outcome,
                    &mut playout,
                    arrived,
                );
                if outcome.producer_changed {
                    playout.reset();
                }
                if let Some(args) = outcome
                    .stale_object_test
                    .take()
                    .or_else(|| model.stale_object_test.take())
                {
                    stale_object_test = Some(args);
                }
                model.playout_delay = playout.delay(Instant::now());
                // Asked here, where the model is locked anyway:
                // packets keep coming (meters, the heartbeat
                // acks), so a lost reply is asked again soon.
                outcome.refresh = model.state_sync.refresh_due(Instant::now());
                publish_issue(&stats, &model);
            }
            drop(applying);
            // A state update went missing, or a wait asked for the state
            // (`StateSync::ask`): the snapshot again, and nothing else.
            if outcome.refresh
                && let Some(addr) = register
            {
                log::debug!("[osc] state generation fell behind, asking for a refresh");
                send_int(
                    &mut link,
                    &socket,
                    addr,
                    crate::osc_contract::CONTROL_STATE_REFRESH,
                    i32::from(port),
                );
            }
            if outcome.reregister
                && let Some(addr) = register
            {
                if outcome.lost_registration {
                    // Once per episode, on the transition: the
                    // unknown-client reply keeps arriving on the
                    // renderer's own heartbeat cadence, so logging
                    // every one of them at `warn` would repeat
                    // indefinitely.
                    log::warn!("[osc] renderer does not know this client; re-registering");
                } else {
                    log::debug!("[osc] renderer does not know this client; re-registering");
                }
                register_with(&mut link, &backoff, &socket, addr, port, metering);
            }
            if outcome.ack {
                last_ack = Instant::now();
            }
            if outcome.change != Change::None {
                repaint_pending = true;
            }
        }

        // What the listener has now reached, out of the queue and into the
        // model.
        let now = Instant::now();
        // (Not ahead of what still waits, nor into a frame's picture: the
        // next pass tries again.)
        if playout.next_due_in(now) == Some(Duration::ZERO)
            && waiting.is_empty()
            && let Some(_applying) = stats.apply_gate.try_lock()
        {
            let mut outcome = PacketOutcome::default();
            {
                let mut model = live.lock().unwrap();
                playout.release_due(now, |m| {
                    handle_message(&m, &mut model, &stats, &mut outcome);
                });
                model.playout_delay = playout.delay(now);
                publish_issue(&stats, &model);
            }
            if outcome.change != Change::None {
                repaint_pending = true;
            }
        }

        if repaint_pending && last_repaint.elapsed() >= REPAINT_COALESCE {
            repaint_pending = false;
            last_repaint = Instant::now();
            waker();
        }
        let mut wanted = if repaint_pending {
            REPAINT_COALESCE
        } else {
            READ_TIMEOUT
        };
        // Wake for the held messages, not only for the next packet.
        if playout.next_due_in(Instant::now()).is_some() {
            wanted = wanted.min(PLAYOUT_TICK);
        }
        // What waits is waited for on the gate, not on the socket.
        if !waiting.is_empty() {
            wanted = wanted.min(Duration::from_millis(1));
        }
        if wanted != read_timeout {
            match socket.set_read_timeout(Some(wanted)) {
                Ok(()) => read_timeout = wanted,
                Err(e) => log::debug!("[osc] set_read_timeout({wanted:?}): {e}"),
            }
        }

        // Asked to stop, as seen before the drain: what was queued before
        // the asking (the stops sent as the application exits) is then
        // taken off below, and sent, before this returns.
        let stopping = stop.cancelled();
        // Drain the control channel. `Reconnect` works without a target;
        // everything else needs one and is dropped otherwise (the host does
        // the same: no socket target, no send).
        // What was held, now that what answers may have said what it is;
        // before anything queued since, which was issued after it.
        for _ in 0..held.len() {
            let Some((since, queued)) = held.pop_front() else {
                break;
            };
            if since.elapsed() > HELD_FOR {
                // Asked of a renderer that was not there: not done, later,
                // to whichever comes.
                give_up(queued, &stats);
                continue;
            }
            if let Some(still) = send_queued(
                &mut link,
                &socket,
                register,
                &mut bundler,
                &stats,
                close_waits,
                queued,
            ) {
                held.push_back((since, still));
            }
        }
        while let Some(queued) = kept.pop_front().or_else(|| control.try_recv_queued().ok()) {
            let msg = match queued.control {
                Control::Send { .. } | Control::SendGroup { .. } | Control::SendCounted { .. } => {
                    // A parting command ends the operations on the renderer
                    // connected to, which is being left: what is still held
                    // for it was issued before, and is not to follow the
                    // stop that ends it (a test's start held since the
                    // registration ended, say, sent after its stop to the
                    // same renderer come back). It is given up.
                    if queued.issued == Issued::Parting {
                        for (_, before) in held.drain(..) {
                            give_up(before, &stats);
                        }
                    }
                    if let Some(kept) = send_queued(
                        &mut link,
                        &socket,
                        register,
                        &mut bundler,
                        &stats,
                        close_waits,
                        queued,
                    ) {
                        hold(&mut held, kept, &stats);
                    }
                    continue;
                }
                other => other,
            };
            match msg {
                Control::Reconnect { target, request } => {
                    register = Some(target);
                    *stats.target.lock().unwrap() = register;
                    stats.registered.store(false, Ordering::Relaxed);
                    // A goodbye from the old target says nothing of the new.
                    stats.goodbye.forget();
                    last_ack = Instant::now();
                    last_snapshot_request = Instant::now();
                    playout.reset();
                    // What still waits is the renderer of before's, and so is
                    // a test to end on one that came back at its address.
                    stale_object_test = None;
                    waiting.clear();
                    close_waits = false;
                    waiting_bytes = 0;
                    {
                        let _applying = stats.apply_gate.lock();
                        let fresh = {
                            let mut model = live.lock().unwrap();
                            apply_connection_reset(&mut model, request);
                            publish_issue(&stats, &model);
                            model.issued
                        };
                        // What was queued behind it was issued before the model
                        // said so (no frame is in progress here: the gate is
                        // held, and until all of it is taken off), on the
                        // picture of the renderer of before:
                        // a menu chosen, a test started, a value dragged while
                        // the connection was being made. None of it is for the
                        // renderer of after. Its stamp says so of each: one
                        // issued since the model was made anew, by a thread
                        // that waits for no frame, carries the new one and
                        // keeps its turn. What is not a command to a renderer
                        // (this listener's own settings, a later reconnection)
                        // keeps its turn too, and so does a quit: a renderer
                        // told to quit is the one connected to, whichever it
                        // is, and it is sent as soon as this is done, plain
                        // (`guard::unstamped`).
                        let mut dropped = 0usize;
                        // (What an earlier reconnection kept is behind this
                        // one too. What is held was issued before either, not
                        // behind: its stamp decides, as for any command.)
                        let behind = std::mem::take(&mut kept)
                            .into_iter()
                            .chain(std::iter::from_fn(|| control.try_recv_queued().ok()));
                        for behind in behind {
                            if behind.issued == fresh {
                                kept.push_back(behind);
                                continue;
                            }
                            match behind.control {
                                Control::Send { ref address, .. } if guard::unstamped(address) => {
                                    kept.push_back(behind);
                                }
                                Control::Send { .. } => dropped += 1,
                                Control::SendGroup { ref messages } => dropped += messages.len(),
                                Control::SendCounted { bytes, .. } => {
                                    stats.send_window.release(bytes);
                                    dropped += 1;
                                }
                                _ => kept.push_back(behind),
                            }
                        }
                        if dropped > 0 {
                            log::info!(
                                "[osc] {dropped} command(s) issued for the renderer of before, not sent"
                            );
                        }
                    }
                    repaint_pending = true;
                    // Another renderer: its own stream, if it serves one.
                    link.close();
                    backoff.reset();
                    register_with(&mut link, &backoff, &socket, target, port, metering);
                }
                Control::SetMetering { enabled } => {
                    metering = enabled;
                    if let Some(addr) = register {
                        send_ints(
                            &mut link,
                            &socket,
                            addr,
                            "/omniphony/control/metering",
                            &[i32::from(enabled)],
                        );
                    }
                }
                Control::SetPlayoutSync { enabled } => playout.set_enabled(enabled),
                // Sent above.
                Control::Send { .. } | Control::SendGroup { .. } | Control::SendCounted { .. } => {}
                Control::SubscribeGainTable {
                    have_version,
                    speaker_index,
                } => {
                    if let Some(addr) = register {
                        send_ints(
                            &mut link,
                            &socket,
                            addr,
                            "/omniphony/control/debug/speaker_gaintable/subscribe",
                            &[have_version, speaker_index],
                        );
                    }
                }
                Control::RefreshState => {
                    if let Some(addr) = register {
                        send_int(
                            &mut link,
                            &socket,
                            addr,
                            crate::osc_contract::CONTROL_STATE_REFRESH,
                            i32::from(port),
                        );
                    }
                }
                Control::UnsubscribeGainTable => {
                    if let Some(addr) = register {
                        send_ints(
                            &mut link,
                            &socket,
                            addr,
                            "/omniphony/control/debug/speaker_gaintable/unsubscribe",
                            &[],
                        );
                    }
                }
            }
        }

        stats.stream_link.store(link.is_stream(), Ordering::Relaxed);
        // After the controls of this pass: whatever moved the test before
        // the renderer was known to be another one was queued by then (the
        // view is refused from the moment the model is reset), so this is
        // the last the renderer hears of it.
        //
        // A stop, and nothing else can end that test: a parting command
        // (`Issued::Parting`), plain to the renderer that came back,
        // which has said nothing of itself yet, and never held. (What is
        // held is left as it is: it was issued for the renderer of
        // before, and this one refuses or is not sent it.)
        if let Some(mut args) = stale_object_test.take()
            && register.is_some()
        {
            args[0] = OscType::Int(0);
            let _ = send_queued(
                &mut link,
                &socket,
                register,
                &mut bundler,
                &stats,
                close_waits,
                Queued {
                    issued: Issued::Parting,
                    control: Control::Send {
                        address: crate::osc_contract::CONTROL_OBJECT_TEST.to_owned(),
                        args,
                    },
                },
            );
        }
        if stopping {
            stats.registered.store(false, Ordering::Relaxed);
            stats.stream_link.store(false, Ordering::Relaxed);
            stats.send_window.close();
            link.close();
            return;
        }
        if let Some(addr) = register {
            let now = Instant::now();
            // On datagrams with a renderer on this machine: try the stream
            // again on a timer of its own. Nothing else would once the
            // session is up, since a healthy datagram session never needs to
            // register again.
            if !link.is_stream() && now >= next_tcp_probe {
                next_tcp_probe = now + TCP_PROBE_INTERVAL;
                if link.prepare(addr, &backoff) {
                    last_snapshot_request = now;
                    register_with(&mut link, &backoff, &socket, addr, port, metering);
                }
            }
            // Until the renderer's state bundle has fully arrived, keep asking
            // for it (the host's `SNAPSHOT_REQUEST_INTERVAL`).
            // (Not while what arrived still waits for a frame to end: the
            // bundle may be there.)
            if now.duration_since(last_snapshot_request) >= SNAPSHOT_REQUEST_INTERVAL
                && waiting.is_empty()
                && !live.lock().unwrap().app.osc_snapshot_ready
            {
                last_snapshot_request = now;
                log::debug!("[osc] snapshot not ready yet, re-requesting the live state bundle");
                register_with(&mut link, &backoff, &socket, addr, port, metering);
            }
            if now.duration_since(last_heartbeat) >= HEARTBEAT_INTERVAL {
                last_heartbeat = now;
                send_int(
                    &mut link,
                    &socket,
                    addr,
                    "/omniphony/heartbeat",
                    i32::from(port),
                );
            }
            // On every pass, not on the heartbeat's tick only: a pass that
            // skipped it would put it off by a whole interval. (An ack may be
            // among what waits for a frame to end.)
            if stats.registered.load(Ordering::Relaxed)
                && waiting.is_empty()
                && now.duration_since(last_ack) >= HEARTBEAT_TIMEOUT
            {
                log::warn!("[osc] heartbeat timeout, re-registering");
                {
                    // As above: the flag and the context end together.
                    let _applying = stats.apply_gate.lock();
                    stats.registered.store(false, Ordering::Relaxed);
                    let mut model = live.lock().unwrap();
                    end_registration(&mut model);
                    publish_issue(&stats, &model);
                }
                repaint_pending = true;
                // A stream that stopped answering is dead too.
                link.close();
                register_with(&mut link, &backoff, &socket, addr, port, metering);
            }
            // Recover lost gain-table chunks (remote renderer case).
            for (version, missing) in apply::gaintable_check_nack(now) {
                log::debug!(
                    "[osc] gaintable {version}: re-requesting {} chunks",
                    missing.len()
                );
                for args in apply::gaintable_nack_messages(version, &missing) {
                    send_args(
                        &mut link,
                        &socket,
                        addr,
                        "/omniphony/control/debug/speaker_gaintable/nack",
                        args,
                    );
                }
            }
        }
    }
}

fn accepts_sender(target: Option<SocketAddr>, sender: SocketAddr) -> bool {
    target.is_none_or(|target| target.ip() == sender.ip())
}

/// Decode a datagram the listener accepted: `rosc`'s decoder, refusing first
/// what nests deeper than the contract allows.
///
/// `rosc` decodes nested bundles by recursion and frees nested arrays by
/// recursion, and [`RECV_BUF`] holds thousands of levels of either. Decoded,
/// one such datagram overflows the listener thread's stack, which aborts the
/// whole Studio. The contract's walk reads the nesting off the raw bytes
/// instead, without recursing, as the engine's listener has it do.
fn decode_datagram(datagram: &[u8]) -> Result<OscPacket, OscError> {
    crate::osc_contract::nesting::check(datagram).map_err(OscError::BadPacket)?;
    decoder::decode_udp(datagram).map(|(_, packet)| packet)
}

/// The registration ended (a goodbye, a renderer that no longer knows this
/// client, a stream closed, no answer to the heartbeat): what was typed or
/// chosen for it is for no one now, and what the fields show is not known to
/// be what answers next until its snapshot is in, so commits and profile
/// actions are held until then (`ProfileSettle`).
fn end_registration(live: &mut Live) {
    live.layout_context_generation = live.layout_context_generation.wrapping_add(1);
    live.profile_settle.registration_ended(Instant::now());
    // What answers next says again what it speaks (another engine can take
    // the port), and counts its state from its own snapshot.
    live.engine_revision = None;
    live.said = false;
    live.state_sync = Default::default();
}

#[cfg(test)]
pub(crate) fn reset_connection_model_for_test(model: &mut Live) {
    reset_connection_model(model);
}

fn apply_connection_reset(model: &mut Live, request: u64) {
    reset_connection_model(model);
    if model.queued_connection_request == Some(request) {
        model.queued_connection_request = None;
    }
}

pub(super) fn reset_connection_model(model: &mut Live) {
    // Keep local choices and logs. Every measurement, test run and fetched
    // schema belongs to the old producer.
    model.app.reset_runtime_state();
    let app = std::mem::replace(
        &mut model.app,
        crate::model::app_state::AppState::new(Vec::new()),
    );
    let mut fresh = Live::new(app);
    // Terminal outcomes must survive until the view consumes them, even if
    // several producers come and go while the window is hidden.
    fresh.backend_file_error = model
        .backend_file_pending
        .take()
        .map(crate::host::services::backend_files::interrupted)
        .or_else(|| model.backend_file_error.take())
        .or_else(|| {
            model
                .backend_file_content
                .take()
                .map(|file| dispatch::BackendFileError {
                    backend: file.backend,
                    key: file.key,
                    failure: dispatch::BackendFileFailure::ConnectionChanged,
                })
        });
    fresh.overlay_prefs = model.overlay_prefs.take();
    fresh.interests = std::mem::take(&mut model.interests);
    fresh.diagnostics = std::mem::take(&mut model.diagnostics);
    fresh.diagnostics.restart();
    fresh.resampling = std::mem::take(&mut model.resampling);
    fresh.resampling.restart();
    fresh.resample_wanted = model.resample_wanted;
    fresh.log = std::mem::take(&mut model.log);
    fresh.snapshot_epoch = model.snapshot_epoch.wrapping_add(1);
    fresh.layout_context_generation = model.layout_context_generation.wrapping_add(1);
    // Another model: what was issued for the one of before, and could not
    // be guarded, is not for what this one will show (`guard::route`).
    fresh.session = model.session.wrapping_add(1);
    fresh.issued = Issued::Unknown {
        session: fresh.session,
    };
    // What the fields show from here on is not this renderer's until its
    // snapshot is in.
    fresh.profile_settle.await_values(Instant::now());
    fresh.pending_connection_request = model.pending_connection_request;
    fresh.queued_connection_request = model.queued_connection_request;
    // Counts, not state of the renderer of before: what compares against
    // them must not see them start again.
    // A test the renderer of before was playing is not playing on this
    // one: the view's transport is told.
    fresh.object_test_ended = model.object_test_ended.wrapping_add(u64::from(
        model.object_test_on.is_some() || model.object_test_marker.playing,
    ));
    fresh.hrtf_upload_serial = model.hrtf_upload_serial;
    *model = fresh;
}

#[derive(Default)]
struct PacketOutcome {
    change: Change,
    ack: bool,
    reregister: bool,
    /// The unknown-client reply that set `reregister` ended a registered
    /// episode (as opposed to repeating while one is already lost).
    lost_registration: bool,
    /// Another renderer answers now: nothing held is about its stream.
    producer_changed: bool,
    /// The state generation fell behind: ask for the snapshot.
    refresh: bool,
    /// Said by the caller: the packet came over a connection closed since.
    /// An acknowledgement in it acknowledges nothing any more.
    closed_link: bool,
    /// The object test as the renderer of before was last told, when
    /// another renderer answers: to be turned off on this one.
    stale_object_test: Option<Vec<OscType>>,
}

impl Default for Change {
    fn default() -> Self {
        Change::None
    }
}

/// Recurses into bundles, which [`decode_datagram`] lets through no deeper
/// than the contract's `MAX_NESTING`.
fn handle_packet(
    packet: &OscPacket,
    live: &mut Live,
    stats: &OscStats,
    out: &mut PacketOutcome,
    playout: &mut Playout,
    now: Instant,
) {
    match packet {
        OscPacket::Bundle(OscBundle { content, .. }) => {
            for p in content {
                handle_packet(p, live, stats, out, playout, now);
            }
        }
        OscPacket::Message(m) => match playout.offer(m, now) {
            Offer::Apply => handle_message(m, live, stats, out),
            // Counted when released, if it is held.
            Offer::Taken => {}
        },
    }
}

fn handle_message(m: &OscMessage, live: &mut Live, stats: &OscStats, out: &mut PacketOutcome) {
    let empty = live.app.live_layout_empty;
    apply_message(m, live, stats, out);
    // The renderer's layout lost its last speaker, or got one again: the
    // row followed is another one either way, whether or not a field was
    // drawn (and following) meanwhile.
    if live.app.live_layout_empty != empty {
        live.speaker_row_epoch += 1;
        if live.speaker_rename.take().is_some() {
            live.speaker_rename_ended = true;
        }
    }
    // Message by message: two of them between two frames are two states.
    // Asked of what can change the speakers only, not of every meter.
    if live.speaker_rename.is_some() && out.change == Change::Snapshot {
        live.follow_speaker_rename();
    }
}

fn apply_message(m: &OscMessage, live: &mut Live, stats: &OscStats, out: &mut PacketOutcome) {
    stats.messages.fetch_add(1, Ordering::Relaxed);
    if m.addr == crate::osc_contract::STATE_SHUTDOWN {
        if stats.registered.swap(false, Ordering::Relaxed) {
            end_registration(live);
        }
        // After the registration is dropped: the watchdog it wakes must find
        // the link down.
        stats.goodbye.heard(Instant::now());
        live.app.osc_snapshot_ready = false;
        out.change = out.change.max(Change::Snapshot);
        return;
    }
    match is_heartbeat_address(&m.addr) {
        HeartbeatResponse::Ack if out.closed_link => return,
        HeartbeatResponse::Ack => {
            // `[epoch, state_generation]`; an engine older than contract
            // revision 1 sends the epoch alone.
            let mut ints = m.args.iter().filter_map(|arg| match arg {
                OscType::Int(value) => Some(*value),
                _ => None,
            });
            let epoch = ints.next();
            let generation = ints.next();
            if let Some(epoch) = epoch {
                let changed = live
                    .app
                    .producer_epoch
                    .is_some_and(|previous| previous != epoch);
                if changed {
                    // An object test the renderer of before was playing:
                    // this one may have been told to move it before it was
                    // known to be another one, and so be playing it.
                    out.stale_object_test = live.object_test_on.clone();
                    reset_connection_model(live);
                    out.producer_changed = true;
                    stats.registered.store(false, Ordering::Relaxed);
                    out.reregister = true;
                    out.change = out.change.max(Change::Snapshot);
                }
                live.app.producer_epoch = Some(epoch);
            }
            if let Some(generation) = generation {
                live.state_sync.on_ack(generation);
            }
            if !stats.registered.swap(true, Ordering::Relaxed) {
                // A renderer answers again: whatever said goodbye before is
                // not what the next outage will be about.
                stats.goodbye.forget();
                stats.connection_epoch.fetch_add(1, Ordering::Relaxed);
                out.change = out.change.max(Change::Snapshot);
            }
            stats.heartbeat_acks.fetch_add(1, Ordering::Relaxed);
            out.ack = true;
            return;
        }
        HeartbeatResponse::Unknown => {
            // Remember whether this reply ends a registered episode, so the
            // loop logs the transition once and the retries at `debug`.
            out.lost_registration = stats.registered.swap(false, Ordering::Relaxed);
            if out.lost_registration {
                end_registration(live);
            }
            out.reregister = true;
            out.change = out.change.max(Change::Snapshot);
            return;
        }
        HeartbeatResponse::None => {}
    }
    let format = if live.app.current_coordinate_format == 1 {
        CoordinateFormat::Polar
    } else {
        CoordinateFormat::Cartesian
    };
    match parse_osc_message(&m.addr, &m.args, format) {
        Some(ev) => {
            stats.applied.fetch_add(1, Ordering::Relaxed);
            let change = apply_event(live, ev);
            out.change = out.change.max(change);
        }
        None => {
            stats.ignored.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Register with a renderer: `/omniphony/register <listen_port>` followed by
/// the metering choice, exactly like the host's `send_register` +
/// `send_metering_enabled` pair.
/// (Re)register with `to`, over a stream when one can be opened (see
/// [`Link::prepare`]). On a stream, a heartbeat follows at once: its ack is
/// what marks the client connected, and a stream has no reason to wait the
/// heartbeat interval for it.
fn register_with(
    link: &mut Link,
    backoff: &Backoff,
    socket: &UdpSocket,
    to: SocketAddr,
    listen_port: u16,
    metering: bool,
) {
    link.prepare(to, backoff);
    send_register(link, socket, to, listen_port, metering);
    if link.is_stream() {
        send_int(
            link,
            socket,
            to,
            "/omniphony/heartbeat",
            i32::from(listen_port),
        );
    }
}

fn send_register(
    link: &mut Link,
    socket: &UdpSocket,
    to: SocketAddr,
    listen_port: u16,
    metering: bool,
) {
    send_int(
        link,
        socket,
        to,
        "/omniphony/register",
        i32::from(listen_port),
    );
    send_int(
        link,
        socket,
        to,
        "/omniphony/control/metering",
        i32::from(metering),
    );
    // `debug`, not `info`: the snapshot-retry timer re-registers every
    // SNAPSHOT_REQUEST_INTERVAL until the state bundle has arrived, so at
    // `info` this line alone streams for as long as no renderer answers - the
    // normal standalone state.
    log::debug!("[osc] register sent to {to} (listen_port={listen_port}, metering={metering})");
}

fn send_int(link: &mut Link, socket: &UdpSocket, to: SocketAddr, addr: &str, value: i32) {
    send_ints(link, socket, to, addr, &[value]);
}

fn send_ints(link: &mut Link, socket: &UdpSocket, to: SocketAddr, addr: &str, values: &[i32]) {
    send_args(
        link,
        socket,
        to,
        addr,
        values.iter().map(|v| OscType::Int(*v)).collect(),
    );
}

fn send_args(link: &mut Link, socket: &UdpSocket, to: SocketAddr, addr: &str, args: Vec<OscType>) {
    let msg = OscPacket::Message(OscMessage {
        addr: addr.to_owned(),
        args,
    });
    match encoder::encode(&msg) {
        Ok(bytes) => {
            if let Err(e) = link.send(socket, to, &bytes) {
                log::warn!("[osc] send {addr} to {to} failed: {e}");
            }
        }
        Err(e) => log::warn!("[osc] encode {addr} failed: {e:?}"),
    }
}

/// The largest OSC packet a datagram carries (a UDP payload over IPv4).
const MAX_DATAGRAM: usize = 65_507;

/// Commands kept while what answers has not said what it is. Past it the
/// oldest is given up: a renderer that never says is not owed a backlog.
const HELD_MAX: usize = 256;

/// How long a command is kept for a renderer that has not said what it is:
/// the time of a registration and its snapshot, not of a renderer being
/// started. Past it the command is given up, as one sent to a closed port
/// always was.
const HELD_FOR: Duration = Duration::from_secs(5);

/// What a command issued now is issued under, from the model: written
/// where the model changed, under the gate. Only when it moved: this runs
/// for every packet.
fn publish_issue(stats: &OscStats, model: &Live) {
    let now = (model.issued, model.session, model.said);
    if stats.issue.now() != now {
        stats.issue.publish(now.0, now.1, now.2);
    }
}

/// Keep `queued` for later, giving up the oldest past [`HELD_MAX`].
fn hold(
    held: &mut std::collections::VecDeque<(Instant, Queued)>,
    queued: Queued,
    stats: &OscStats,
) {
    if held.len() >= HELD_MAX
        && let Some((_, oldest)) = held.pop_front()
    {
        give_up(oldest, stats);
    }
    held.push_back((Instant::now(), queued));
}

/// A held command is not sent after all.
fn give_up(queued: Queued, stats: &OscStats) {
    log::warn!("[osc] a command was given up: the renderer has not said what it is");
    if let Control::SendCounted { bytes, .. } = queued.control {
        stats.send_window.release(bytes);
    }
}

/// Send what a command queued (`Send`, `SendGroup`, `SendCounted`): the one
/// place a command of the Studio becomes bytes for the renderer. Issued
/// under an engine that checks guards, it leaves as guarded bundles
/// carrying the owner of its issue, whatever is registered with now, and
/// never as a plain message (`guard::route`). Returns it when it is to be
/// kept for later: what answers has not said what it is.
///
/// A quit is the exception to all of it (`guard::unstamped`): it is sent
/// here and now, plain, to the renderer connected to, whatever it was
/// issued under, whatever that renderer has said, and never kept.
///
/// A parting command (`Issued::Parting`: what ends an operation on the
/// renderer being left, queued ahead of the reconnection or as the
/// application exits) is sent plain too, whatever that renderer has said:
/// `guard::route`.
///
/// Without a target it is dropped, as it always was.
fn send_queued(
    link: &mut Link,
    socket: &UdpSocket,
    to: Option<SocketAddr>,
    bundler: &mut Bundler,
    stats: &OscStats,
    close_waits: bool,
    queued: Queued,
) -> Option<Queued> {
    let queued = match queued.control {
        Control::Send { address, args } if guard::unstamped(&address) => {
            if let Some(to) = to {
                send_args(link, socket, to, &address, args);
            }
            return None;
        }
        control => Queued {
            issued: queued.issued,
            control,
        },
    };
    let (now, session, said) = stats.issue.now();
    // A close not applied yet: what is published is the registration it
    // ends, and what answers now has said nothing.
    let said = said && !close_waits;
    let issued = match &queued.control {
        Control::Send { address, .. } => guard::stamp_for(address, queued.issued, now),
        _ => queued.issued,
    };
    let route = match to {
        Some(_) => guard::route(issued, now, session, said),
        None => Route::Dropped,
    };
    if route == Route::Held {
        return Some(queued);
    }
    let mut counted = 0;
    if let Some(to) = to {
        match route {
            Route::Guarded(owner) => {
                let limit = if link.is_stream() {
                    crate::osc_contract::stream::MAX_PACKET
                } else {
                    MAX_DATAGRAM
                };
                let emit = |bytes: &[u8]| {
                    if let Err(e) = link.send(socket, to, bytes) {
                        log::warn!("[osc] send of a guarded bundle to {to} failed: {e}");
                    }
                };
                match queued.control {
                    Control::Send { address, args } => {
                        let message = OscMessage {
                            addr: address,
                            args,
                        };
                        bundler.send(owner, [message], limit, emit);
                    }
                    Control::SendCounted {
                        address,
                        args,
                        bytes,
                    } => {
                        counted = bytes;
                        let message = OscMessage {
                            addr: address,
                            args,
                        };
                        bundler.send(owner, [message], limit, emit);
                    }
                    Control::SendGroup { messages } => bundler.send(owner, messages, limit, emit),
                    _ => {}
                }
            }
            Route::Plain => match queued.control {
                Control::Send { address, args } => send_args(link, socket, to, &address, args),
                Control::SendCounted {
                    address,
                    args,
                    bytes,
                } => {
                    counted = bytes;
                    send_args(link, socket, to, &address, args);
                }
                Control::SendGroup { messages } => {
                    for OscMessage { addr, args } in messages {
                        send_args(link, socket, to, &addr, args);
                    }
                }
                _ => {}
            },
            Route::Dropped | Route::Held => {
                if let Control::SendCounted { bytes, .. } = &queued.control {
                    counted = *bytes;
                }
                log::warn!(
                    "[osc] a command was not sent: the renderer registered with now is not \
                     the one it was issued for"
                );
            }
        }
    } else if let Control::SendCounted { bytes, .. } = &queued.control {
        counted = *bytes;
    }
    if counted > 0 {
        stats.send_window.release(counted);
    }
    None
}

// ---------------------------------------------------------------------------
// Synthetic feed
// ---------------------------------------------------------------------------

/// Object names cycled by the synthetic feed. Half of them are CJK on purpose:
/// the labels are the CJK-rendering gate.
const SYNTH_NAMES: &[&str] = &[
    "dialogue",
    "音楽",
    "ambience_rain",
    "効果音",
    "helicopter",
    "环境声",
    "score",
    "对白",
    "footsteps",
    "音效",
];

/// Send `count` moving objects at `rate_hz` to the listener over loopback,
/// as one OSC bundle per tick using the renderer's `xyz` payload layout, plus
/// a `meta` message per object at start so kinds and labels are exercised.
pub fn spawn_synthetic(
    count: u32,
    rate_hz: f32,
    target_port: u16,
    stop_after: Option<Duration>,
) -> std::io::Result<Worker> {
    let socket = UdpSocket::bind(("127.0.0.1", 0))?;
    // One bundle per tick: past some fifty objects it outgrows the default
    // send buffer of macOS.
    ensure_send_buffer(&socket);
    socket.connect(("127.0.0.1", target_port))?;
    let period = Duration::from_secs_f32(1.0 / rate_hz.max(1.0));
    Worker::spawn("osc-synthetic", move |stop| {
        let start = Instant::now();
        let mut next = start;
        let mut generation: i64 = 0;
        let mut tick: u64 = 0;
        log::info!("[synthetic] {count} objects at {rate_hz} Hz to udp/{target_port}");
        while !stop.cancelled() {
            if let Some(limit) = stop_after
                && start.elapsed() >= limit
            {
                log::info!("[synthetic] stopped after {:.1} s", limit.as_secs_f32());
                return;
            }
            let t = start.elapsed().as_secs_f32();
            let mut content: Vec<OscPacket> = Vec::with_capacity(count as usize + 2);
            content.push(OscPacket::Message(OscMessage {
                addr: "/omniphony/spatial/frame".into(),
                args: vec![
                    OscType::Long((t * 48_000.0) as i64),
                    OscType::Long(1),
                    OscType::Int(count as i32),
                    OscType::Int(0),
                ],
            }));
            for i in 0..count {
                let phase = i as f32 * std::f32::consts::TAU / count.max(1) as f32;
                let x = 0.9 * (0.7 * t + phase).sin();
                let y = 0.9 * (0.5 * t + 1.3 * phase).cos();
                let z = 0.45 + 0.45 * (0.3 * t + 0.7 * phase).sin();
                let name = SYNTH_NAMES[i as usize % SYNTH_NAMES.len()];
                if tick == 0 {
                    // Every fourth object is a bed channel, every fifth a
                    // height object, to exercise the kind colouring.
                    let fixed = i % 4 == 0;
                    let kind = if i % 5 == 0 { "height" } else { "" };
                    content.push(OscPacket::Message(OscMessage {
                        addr: format!("/omniphony/object/{i}/meta"),
                        args: vec![
                            OscType::Int(i32::from(fixed)),
                            OscType::String(format!("{name} {i}")),
                            OscType::Long(1),
                            OscType::String(kind.to_owned()),
                        ],
                    }));
                }
                content.push(OscPacket::Message(OscMessage {
                    addr: format!("/omniphony/object/{i}/xyz"),
                    args: vec![
                        OscType::Float(x),
                        OscType::Float(y),
                        OscType::Float(z),
                        OscType::Int(-1),
                        OscType::Int(0),
                        OscType::Int(0),
                        OscType::Int(0),
                        OscType::Long(generation),
                        OscType::String(format!("{name} {i}")),
                    ],
                }));
                // A slow level sweep so meter-driven visuals move.
                let level = -40.0 + 30.0 * (0.9 * t + phase).sin().abs();
                content.push(OscPacket::Message(OscMessage {
                    addr: format!("/omniphony/meter/object/{i}"),
                    args: vec![OscType::Float(level), OscType::Float(level - 6.0)],
                }));
            }
            generation += 1;
            tick += 1;
            let bundle = OscPacket::Bundle(OscBundle {
                timetag: OscTime {
                    seconds: 0,
                    fractional: 1,
                },
                content,
            });
            match encoder::encode(&bundle) {
                Ok(bytes) => {
                    if let Err(e) = socket.send(&bytes) {
                        log::warn!("[synthetic] send failed: {e}");
                    }
                }
                Err(e) => log::warn!("[synthetic] encode failed: {e:?}"),
            }
            next += period;
            let now = Instant::now();
            if next > now {
                stop.wait(Some(next - now));
            } else {
                // Fell behind (e.g. suspended); resync instead of bursting.
                next = now;
            }
        }
    })
}

/// The contract's bound on nesting, where the Studio's datagrams arrive.
#[cfg(test)]
mod nesting_tests {
    use super::*;
    use crate::osc_contract::nesting::{MAX_NESTING, nested_arrays, nested_bundles};

    #[test]
    fn the_decoder_refuses_what_nests_past_the_contracts_limit() {
        for nested in [nested_bundles, nested_arrays] {
            assert!(decode_datagram(&nested(MAX_NESTING)).is_ok());
            let refused = decode_datagram(&nested(MAX_NESTING + 1)).unwrap_err();
            assert!(refused.to_string().contains("nested too deep"), "{refused}");
        }
    }

    /// Datagrams nested thousands of levels deep, in bundles and in arrays,
    /// are dropped and the listener goes on listening. Decoded, either one
    /// overflows the listener thread's stack, which aborts the whole process.
    /// A datagram one level past the limit is dropped the same way; one at
    /// the limit is decoded and its message handled.
    #[test]
    fn a_deeply_nested_datagram_does_not_take_the_listener_down() {
        let renderer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let stats = OscStats::new();
        let (port, _control, mut worker) = spawn_listener(
            Arc::new(Mutex::new(Live::new(
                crate::model::app_state::AppState::new(Vec::new()),
            ))),
            Arc::new(|| {}),
            stats.clone(),
            ListenerConfig {
                listen_port: 0,
                register: Some(renderer.local_addr().unwrap()),
                metering: false,
                playout_sync: false,
            },
        )
        .unwrap();

        // Any socket at the renderer's address is listened to.
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        // The two large datagrams have the same send limit to get past as
        // the Studio's own.
        ensure_send_buffer(&sender);
        let awaited = |what: &str, counter: &AtomicU64, count: u64| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while counter.load(Ordering::Relaxed) != count {
                assert!(Instant::now() < deadline, "{what}");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        // One at a time, so that none waits in the socket's buffer behind
        // another and all of them reach the decoder.
        let mut sent = 0;
        let mut send = |datagram: &[u8]| {
            sender.send_to(datagram, ("127.0.0.1", port)).unwrap();
            sent += 1;
            awaited("the listener receives the datagram", &stats.packets, sent);
        };

        for nested in [nested_bundles(3_000), nested_arrays(30_000)] {
            assert_eq!(nested.len(), 60_008);
            send(&nested);
        }
        send(&nested_bundles(MAX_NESTING + 1));
        send(&nested_arrays(MAX_NESTING + 1));
        send(&nested_bundles(MAX_NESTING));
        send(&nested_arrays(MAX_NESTING));
        let ack = encoder::encode(&OscPacket::Message(OscMessage {
            addr: crate::osc_contract::HEARTBEAT_ACK.into(),
            args: vec![],
        }))
        .unwrap();
        send(&ack);

        awaited("the ack is handled", &stats.heartbeat_acks, 1);
        // The one message of each datagram at the limit, and the ack: nothing
        // of the four refused ones was handled.
        assert_eq!(stats.messages.load(Ordering::Relaxed), 3);
        worker.shutdown();
    }
}

#[cfg(test)]
mod connection_tests {
    use super::*;

    /// A registration that ends (a goodbye, a renderer that no longer knows
    /// this client) ends what was typed or chosen for it and holds commits
    /// until the next one's snapshot. The listener's two other ends (a
    /// stream closed, a heartbeat unanswered) call the same
    /// `end_registration`.
    #[test]
    fn the_end_of_a_registration_ends_what_was_for_it() {
        for end in [
            crate::osc_contract::STATE_SHUTDOWN,
            crate::osc_contract::HEARTBEAT_UNKNOWN,
        ] {
            let stats = OscStats::new();
            *stats.target.lock().unwrap() = Some("127.0.0.1:9000".parse().unwrap());
            let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
            let handle = |live: &mut Live, addr: &str| {
                handle_message(
                    &OscMessage {
                        addr: addr.into(),
                        args: vec![],
                    },
                    live,
                    &stats,
                    &mut PacketOutcome::default(),
                )
            };
            handle(&mut live, crate::osc_contract::HEARTBEAT_ACK);
            live.engine_revision = Some(crate::osc_contract::CONTRACT_REVISION);
            let context = live.layout_context_generation;
            assert!(!live.profile_settle.waited());
            handle(&mut live, end);
            assert_ne!(live.layout_context_generation, context, "{end}");
            // Held until the next registration's snapshot, which also says
            // again what that renderer speaks.
            assert!(live.profile_settle.values_awaited(), "{end}");
            assert_eq!(live.engine_revision, None, "{end}");
            // Said again while unregistered: nothing more ends.
            let again = live.layout_context_generation;
            handle(&mut live, end);
            assert_eq!(live.layout_context_generation, again, "{end}");
        }
    }

    #[test]
    fn listener_shutdown_flushes_final_commands_and_releases_its_port() {
        for _ in 0..4 {
            let renderer = UdpSocket::bind("127.0.0.1:0").unwrap();
            renderer
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let live = Arc::new(Mutex::new(Live::new(
                crate::model::app_state::AppState::new(Vec::new()),
            )));
            let stats = OscStats::new();
            // An older renderer, which has said so: its commands go plain,
            // without waiting for it to say what it is.
            stats.issue.set(Issued::Plain { session: 0 }, 0);
            let (port, tx, mut worker) = spawn_listener(
                live.clone(),
                Arc::new(|| {}),
                stats,
                ListenerConfig {
                    listen_port: 0,
                    register: Some(renderer.local_addr().unwrap()),
                    metering: false,
                    playout_sync: true,
                },
            )
            .unwrap();
            tx.send(Control::Send {
                address: "/test/final-stop".into(),
                args: vec![],
            })
            .unwrap();
            worker.shutdown();
            let mut observed = false;
            let mut buffer = [0; 2048];
            // Two registration messages precede the final command.
            for _ in 0..3 {
                let (size, _) = renderer.recv_from(&mut buffer).unwrap();
                if let Ok((_, OscPacket::Message(message))) = decoder::decode_udp(&buffer[..size]) {
                    observed |= message.addr == "/test/final-stop";
                }
            }
            assert!(observed);
            assert_eq!(Arc::strong_count(&live), 1);
            let rebound = UdpSocket::bind(("0.0.0.0", port)).unwrap();
            drop(rebound);
        }
    }

    /// A frame holding its picture holds what arrives, not what leaves: a
    /// control queued meanwhile (a test's STOP at its deadline) is sent
    /// while the packet that arrived first still waits, and that packet is
    /// applied once the frame ended.
    #[test]
    fn controls_leave_while_a_frame_holds_what_arrived() {
        // Plain to an older renderer, in its guarded bundle to one that
        // checks guards: neither waits for the frame. (The stamp is read
        // from a cell of its own, not under the gate.)
        let owner = Owner {
            instance_epoch: 7,
            profile_generation: 3,
        };
        for issued in [Issued::Plain { session: 0 }, Issued::Guarded(owner)] {
            controls_leave_while_a_frame_holds(issued);
        }
    }

    fn controls_leave_while_a_frame_holds(issued: Issued) {
        const STOP: &str = crate::osc_contract::CONTROL_ROOM_RATIO_REAR;
        let renderer = UdpSocket::bind("127.0.0.1:0").unwrap();
        renderer
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let live = Arc::new(Mutex::new(Live::new(
            crate::model::app_state::AppState::new(Vec::new()),
        )));
        let stats = OscStats::new();
        // The renderer has said what it is.
        stats.issue.set(issued, 0);
        let (port, tx, mut worker) = spawn_listener(
            live.clone(),
            Arc::new(|| {}),
            stats.clone(),
            ListenerConfig {
                listen_port: 0,
                register: Some(renderer.local_addr().unwrap()),
                metering: false,
                playout_sync: false,
            },
        )
        .unwrap();
        let target = || live.lock().unwrap().app.latency.latency_target_ms;
        let until = |what: &dyn Fn() -> bool| {
            let started = Instant::now();
            while !what() && started.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(2));
            }
            what()
        };
        stats.apply_gate.hold_frame();
        let packet = encoder::encode(&OscPacket::Message(OscMessage {
            addr: "/omniphony/state/latency_target".into(),
            args: vec![OscType::Float(333.0)],
        }))
        .unwrap();
        renderer.send_to(&packet, ("127.0.0.1", port)).unwrap();
        assert!(until(&|| stats.packets.load(Ordering::Relaxed) >= 1));
        tx.send(Control::Send {
            address: STOP.into(),
            args: vec![OscType::Float(1.0)],
        })
        .unwrap();
        let mut observed = false;
        let mut buffer = [0; 2048];
        // The registration messages precede it.
        for _ in 0..8 {
            let Ok((size, _)) = renderer.recv_from(&mut buffer) else {
                break;
            };
            let sent = match decoder::decode_udp(&buffer[..size]) {
                Ok((_, OscPacket::Message(message))) => {
                    matches!(issued, Issued::Plain { .. }).then_some(message)
                }
                Ok((_, OscPacket::Bundle(bundle))) => {
                    assert!(matches!(issued, Issued::Guarded(_)));
                    match bundle.content.into_iter().nth(1) {
                        Some(OscPacket::Message(message)) => Some(message),
                        other => panic!("{other:?}"),
                    }
                }
                Err(_) => None,
            };
            if sent.is_some_and(|message| message.addr == STOP) {
                observed = true;
                break;
            }
        }
        assert!(observed, "the control waited for the frame");
        assert_eq!(target(), None, "applied into the frame's picture");
        stats.apply_gate.release_frame();
        assert!(until(&|| target() == Some(333)));
        worker.shutdown();
    }

    /// With as much waiting for a frame as may wait, the listener reads no
    /// more and still sends what it is asked to; what it did not read is read
    /// once the frame is over, nothing of it lost.
    #[test]
    fn a_full_wait_for_a_frame_stops_the_reads_and_not_the_controls() {
        let renderer = UdpSocket::bind("127.0.0.1:0").unwrap();
        renderer
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let live = Arc::new(Mutex::new(Live::new(
            crate::model::app_state::AppState::new(Vec::new()),
        )));
        let stats = OscStats::new();
        // The renderer has said what it is: an older one.
        stats.issue.set(Issued::Plain { session: 0 }, 0);
        let (port, tx, mut worker) = spawn_listener(
            live.clone(),
            Arc::new(|| {}),
            stats.clone(),
            ListenerConfig {
                listen_port: 0,
                register: Some(renderer.local_addr().unwrap()),
                metering: false,
                playout_sync: false,
            },
        )
        .unwrap();
        let target = || live.lock().unwrap().app.latency.latency_target_ms;
        let until = |what: &dyn Fn() -> bool| {
            let started = Instant::now();
            while !what() && started.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_micros(200));
            }
            what()
        };
        stats.apply_gate.hold_frame();
        let surplus = 16;
        let sent = WAITING_MAX + surplus;
        for value in 1..=sent {
            let packet = encoder::encode(&OscPacket::Message(OscMessage {
                addr: "/omniphony/state/latency_target".into(),
                args: vec![OscType::Float(value as f32)],
            }))
            .unwrap();
            renderer.send_to(&packet, ("127.0.0.1", port)).unwrap();
            // No faster than it is read (a packet per wait on the gate),
            // or the socket drops what it cannot hold.
            if value <= WAITING_MAX {
                assert!(until(
                    &|| stats.packets.load(Ordering::Relaxed) >= value as u64
                ));
            }
        }
        assert!(until(
            &|| stats.packets.load(Ordering::Relaxed) >= WAITING_MAX as u64
        ));
        tx.send(Control::Send {
            address: "/test/stop".into(),
            args: vec![],
        })
        .unwrap();
        // A quit too, whatever it was issued under.
        tx.send_as(
            Issued::Unknown { session: 9 },
            Control::Send {
                address: crate::osc_contract::CONTROL_QUIT.into(),
                args: vec![],
            },
        )
        .unwrap();
        let mut observed = false;
        let mut quit = false;
        let mut buffer = [0; 2048];
        for _ in 0..8 {
            let Ok((size, _)) = renderer.recv_from(&mut buffer) else {
                break;
            };
            if let Ok((_, OscPacket::Message(message))) = decoder::decode_udp(&buffer[..size]) {
                observed |= message.addr == "/test/stop";
                quit |= message.addr == crate::osc_contract::CONTROL_QUIT;
            }
            if observed && quit {
                break;
            }
        }
        assert!(observed, "the control waited for the frame");
        assert!(quit, "the quit waited for the frame");
        assert_eq!(
            stats.packets.load(Ordering::Relaxed),
            WAITING_MAX as u64,
            "read past what may wait"
        );
        assert_eq!(target(), None, "applied into the frame's picture");
        stats.apply_gate.release_frame();
        assert!(
            until(&|| target() == Some(sent as i64)),
            "what was not read was lost: {:?}",
            target()
        );
        worker.shutdown();
    }

    /// A command queued behind a reconnection was issued on the picture of
    /// the renderer of before (the model is reset when the reconnection is
    /// taken off the queue): the renderer of after does not get it. One
    /// issued after the reset does.
    #[test]
    fn a_command_queued_behind_a_reconnection_is_not_sent_to_the_new_renderer() {
        let before = UdpSocket::bind("127.0.0.1:0").unwrap();
        let after = UdpSocket::bind("127.0.0.1:0").unwrap();
        after
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let live = Arc::new(Mutex::new(Live::new(
            crate::model::app_state::AppState::new(Vec::new()),
        )));
        let stats = OscStats::new();
        let (port, tx, mut worker) = spawn_listener(
            live.clone(),
            Arc::new(|| {}),
            stats.clone(),
            ListenerConfig {
                listen_port: 0,
                register: Some(before.local_addr().unwrap()),
                metering: false,
                playout_sync: false,
            },
        )
        .unwrap();
        let send = |address: &str| {
            tx.send(Control::Send {
                address: address.into(),
                args: vec![],
            })
            .unwrap();
        };
        // A frame in progress: the reconnection waits for it, with the
        // command of that frame behind it.
        stats.apply_gate.hold_frame();
        tx.send(Control::Reconnect {
            target: after.local_addr().unwrap(),
            request: 1,
        })
        .unwrap();
        send("/test/behind");
        std::thread::sleep(Duration::from_millis(50));
        stats.apply_gate.release_frame();
        let mut seen = Vec::new();
        let mut buffer = [0; 2048];
        let mut next = |seen: &mut Vec<String>| {
            let (size, _) = after.recv_from(&mut buffer).unwrap();
            if let Ok((_, OscPacket::Message(message))) = decoder::decode_udp(&buffer[..size]) {
                seen.push(message.addr);
            }
        };
        // Registered with the renderer of after: the reset is applied.
        next(&mut seen);
        // It says what it is (an older one), and what is issued from then
        // on is for it.
        let caps = encoder::encode(&OscPacket::Message(OscMessage {
            addr: crate::osc_contract::STATE_CAPABILITIES.into(),
            args: vec![OscType::String(r#"{"contractRevision":11}"#.into())],
        }))
        .unwrap();
        after.send_to(&caps, ("127.0.0.1", port)).unwrap();
        let said = Instant::now();
        while stats.issue.get() != (Issued::Plain { session: 1 }) {
            assert!(said.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(2));
        }
        send("/test/after");
        let asked = Instant::now();
        while !seen.iter().any(|address| address == "/test/after") {
            assert!(asked.elapsed() < Duration::from_secs(5), "{seen:?}");
            next(&mut seen);
        }
        assert!(
            !seen.iter().any(|address| address == "/test/behind"),
            "{seen:?}"
        );
        worker.shutdown();
    }

    #[test]
    fn replies_from_a_separate_renderer_socket_are_accepted() {
        let control = UdpSocket::bind("127.0.0.1:0").unwrap();
        let replies = UdpSocket::bind("127.0.0.1:0").unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        replies
            .send_to(b"reply", client.local_addr().unwrap())
            .unwrap();
        let (_, sender) = client.recv_from(&mut [0; 64]).unwrap();
        assert_ne!(control.local_addr().unwrap().port(), sender.port());
        assert!(accepts_sender(Some(control.local_addr().unwrap()), sender));
        assert!(!accepts_sender(
            Some("127.0.0.2:9000".parse().unwrap()),
            sender
        ));
        assert!(accepts_sender(None, sender));
    }

    /// An acknowledgement received over a connection closed since, and
    /// applied after it (it waited for a frame to end), registers nothing:
    /// the registration sent meanwhile has had no answer. The rest of what
    /// came over that connection is applied.
    #[test]
    fn an_acknowledgement_from_a_closed_connection_registers_nothing() {
        let stats = OscStats::new();
        let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
        *stats.target.lock().unwrap() = Some("127.0.0.1:9000".parse().unwrap());
        let ack = OscMessage {
            addr: "/omniphony/heartbeat/ack".into(),
            args: vec![OscType::Int(1)],
        };
        let mut closed = PacketOutcome {
            closed_link: true,
            ..Default::default()
        };
        handle_message(&ack, &mut live, &stats, &mut closed);
        assert_eq!(stats.connection_state(), ConnectionState::Reconnecting);
        assert_eq!(stats.connection_epoch.load(Ordering::Relaxed), 0);
        assert!(!closed.ack);
        let target = OscMessage {
            addr: "/omniphony/state/latency_target".into(),
            args: vec![OscType::Float(333.0)],
        };
        handle_message(&target, &mut live, &stats, &mut closed);
        assert_eq!(live.app.latency.latency_target_ms, Some(333));
        handle_message(&ack, &mut live, &stats, &mut PacketOutcome::default());
        assert_eq!(stats.connection_state(), ConnectionState::Connected);
    }

    #[test]
    fn registration_epochs_ignore_repeated_acks_and_track_producer_swaps() {
        let stats = OscStats::new();
        let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
        assert_eq!(stats.connection_state(), ConnectionState::Initializing);
        *stats.target.lock().unwrap() = Some("127.0.0.1:9000".parse().unwrap());
        assert_eq!(stats.connection_state(), ConnectionState::Reconnecting);
        let ack = |epoch| OscMessage {
            addr: "/omniphony/heartbeat/ack".into(),
            args: vec![OscType::Int(epoch)],
        };
        handle_message(&ack(1), &mut live, &stats, &mut PacketOutcome::default());
        assert_eq!(stats.connection_state(), ConnectionState::Connected);
        assert_eq!(stats.connection_epoch.load(Ordering::Relaxed), 1);
        let mut unchanged = PacketOutcome::default();
        handle_message(&ack(1), &mut live, &stats, &mut unchanged);
        assert_eq!(unchanged.change, Change::None);
        assert_eq!(stats.connection_epoch.load(Ordering::Relaxed), 1);
        live.app.orender_input_pipe = Some("stale".into());
        let mut swapped = PacketOutcome::default();
        handle_message(&ack(2), &mut live, &stats, &mut swapped);
        assert!(swapped.reregister);
        assert!(live.app.orender_input_pipe.is_none());
        assert_eq!(live.app.producer_epoch, Some(2));
        assert_eq!(stats.connection_epoch.load(Ordering::Relaxed), 2);
        handle_message(
            &OscMessage {
                addr: "/omniphony/heartbeat/unknown".into(),
                args: vec![],
            },
            &mut live,
            &stats,
            &mut PacketOutcome::default(),
        );
        assert_eq!(stats.connection_state(), ConnectionState::Reconnecting);
    }

    /// The review's loss case, through the real parser and dispatch: the
    /// first datagram of a two-part snapshot is lost and the last one arrives,
    /// `snapshot_complete` and all. The acknowledgement that follows reports
    /// the snapshot's generation, and the client still asks again, and is
    /// current once the refresh is in.
    #[test]
    fn a_split_snapshot_missing_its_first_part_is_asked_again() {
        use crate::osc_contract;
        let stats = OscStats::new();
        *stats.target.lock().unwrap() = Some("127.0.0.1:9000".parse().unwrap());
        let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
        let message = |addr: &str, args: Vec<OscType>| OscMessage {
            addr: addr.into(),
            args,
        };
        let generation = |part, parts| {
            message(
                osc_contract::STATE_GENERATION,
                vec![
                    OscType::Int(4),
                    OscType::Int(1),
                    OscType::Int(part),
                    OscType::Int(parts),
                ],
            )
        };
        let handle = |m: &OscMessage, live: &mut Live| {
            handle_message(m, live, &stats, &mut PacketOutcome::default())
        };
        // Part 0 of 2, carrying the log level, never arrives.
        handle(&generation(1, 2), &mut live);
        handle(
            &message(osc_contract::STATE_SNAPSHOT_COMPLETE, vec![OscType::Int(1)]),
            &mut live,
        );
        handle(
            &message(
                osc_contract::HEARTBEAT_ACK,
                vec![OscType::Int(7), OscType::Int(4)],
            ),
            &mut live,
        );
        assert!(live.app.osc_snapshot_ready);
        assert_ne!(
            live.app.log_level.as_deref(),
            Some("debug"),
            "the lost part's state is missing"
        );
        assert!(
            live.state_sync.refresh_due(Instant::now()),
            "and the client knows it"
        );

        // The refresh: the same generation, whole.
        for m in [
            generation(0, 1),
            message(
                osc_contract::STATE_LOG_LEVEL,
                vec![OscType::String("debug".into())],
            ),
            message(osc_contract::STATE_SNAPSHOT_COMPLETE, vec![OscType::Int(1)]),
        ] {
            handle(&m, &mut live);
        }
        assert_eq!(live.app.log_level.as_deref(), Some("debug"));
        assert!(!live.state_sync.is_stale());
    }

    #[test]
    fn graceful_shutdown_disconnects_immediately_after_a_fresh_ack() {
        let stats = OscStats::new();
        *stats.target.lock().unwrap() = Some("127.0.0.1:9000".parse().unwrap());
        let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
        handle_message(
            &OscMessage {
                addr: "/omniphony/heartbeat/ack".into(),
                args: vec![],
            },
            &mut live,
            &stats,
            &mut PacketOutcome::default(),
        );
        let mut outcome = PacketOutcome::default();
        handle_message(
            &OscMessage {
                addr: crate::osc_contract::STATE_SHUTDOWN.into(),
                args: vec![],
            },
            &mut live,
            &stats,
            &mut outcome,
        );
        assert_eq!(stats.connection_state(), ConnectionState::Reconnecting);
        assert_eq!(outcome.change, Change::Snapshot);
    }

    #[test]
    fn a_goodbye_is_kept_for_the_watchdog_until_a_renderer_registers_again() {
        let stats = OscStats::new();
        *stats.target.lock().unwrap() = Some("127.0.0.1:9000".parse().unwrap());
        let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
        let mut handle = |addr: &str| {
            handle_message(
                &OscMessage {
                    addr: addr.into(),
                    args: vec![],
                },
                &mut live,
                &stats,
                &mut PacketOutcome::default(),
            )
        };
        let ack = crate::osc_contract::HEARTBEAT_ACK;
        handle(ack);
        assert_eq!(stats.goodbye.at(), None, "a registration is no goodbye");
        let before = Instant::now();
        handle(crate::osc_contract::STATE_SHUTDOWN);
        let heard = stats.goodbye.at().expect("the goodbye is recorded");
        assert!(heard >= before);
        // The watchdog thread, parked on its next pass, is woken for it.
        let woken = Arc::new(AtomicBool::new(false));
        let waiter = std::thread::spawn({
            let woken = woken.clone();
            move || {
                std::thread::park();
                woken.store(true, Ordering::Relaxed);
            }
        });
        stats.goodbye.wake(Some(waiter.thread().clone()));
        handle(crate::osc_contract::STATE_SHUTDOWN);
        waiter.join().unwrap();
        assert!(woken.load(Ordering::Relaxed));
        stats.goodbye.wake(None);
        // A renderer answers again: the goodbye is forgotten.
        handle(ack);
        assert_eq!(stats.connection_state(), ConnectionState::Connected);
        assert_eq!(stats.goodbye.at(), None);
    }

    #[test]
    fn a_goodbye_forgotten_by_the_watchdog_is_only_the_one_it_saw() {
        let goodbye = Goodbye::default();
        let first = Instant::now();
        goodbye.heard(first);
        let second = first + Duration::from_millis(10);
        goodbye.heard(second);
        goodbye.forget_if(first);
        assert_eq!(goodbye.at(), Some(second));
        goodbye.forget_if(second);
        assert_eq!(goodbye.at(), None);
    }

    #[test]
    fn input_pipe_is_applied_and_repaints_only_on_change() {
        let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
        let event = || parser::OscEvent::StateInputPipe {
            value: "input.pipe".into(),
        };
        assert_eq!(apply_event(&mut live, event()), Change::Snapshot);
        assert_eq!(live.app.orender_input_pipe.as_deref(), Some("input.pipe"));
        assert_eq!(apply_event(&mut live, event()), Change::None);
    }
    #[test]
    fn native_file_choices_wait_for_the_matching_transport_transition() {
        use crate::host::commands::{app, layout_io::SessionToken};
        let state = crate::host::commands::tests::state();
        app::connect_to(&state, "127.0.0.1", 9000).unwrap();
        let request = state.read().queued_connection_request.unwrap();
        let queued_choice = SessionToken::new(&state);
        assert!(!queued_choice.is_current(&state));
        apply_connection_reset(&mut state.inner.lock().unwrap(), request);
        assert!(!queued_choice.is_current(&state));
        assert!(SessionToken::new(&state).is_current(&state));

        app::connect_to(&state, "127.0.0.2", 9000).unwrap();
        let queued = state.read().queued_connection_request.unwrap();
        let dns = app::begin_connection(&state);
        // A producer restart on the old endpoint cannot finish either phase.
        reset_connection_model(&mut state.inner.lock().unwrap());
        assert_eq!(state.read().pending_connection_request, Some(dns));
        assert_eq!(state.read().queued_connection_request, Some(queued));
        apply_connection_reset(&mut state.inner.lock().unwrap(), queued);
        assert_eq!(state.read().queued_connection_request, None);
        assert_eq!(state.read().pending_connection_request, Some(dns));
        assert!(!SessionToken::new(&state).is_current(&state));
    }

    #[test]
    fn draining_an_old_reconnect_does_not_release_a_newer_queued_transition() {
        use crate::host::commands::{app, layout_io::SessionToken};
        let state = crate::host::commands::tests::state();
        app::connect_to(&state, "127.0.0.1", 9000).unwrap();
        let first = state.read().queued_connection_request.unwrap();
        app::connect_to(&state, "127.0.0.2", 9000).unwrap();
        let last = state.read().queued_connection_request.unwrap();
        apply_connection_reset(&mut state.inner.lock().unwrap(), first);
        assert_eq!(state.read().queued_connection_request, Some(last));
        assert!(!SessionToken::new(&state).is_current(&state));
        apply_connection_reset(&mut state.inner.lock().unwrap(), last);
        assert!(SessionToken::new(&state).is_current(&state));
    }

    #[test]
    fn transport_reset_invalidates_native_file_choices_before_new_ack() {
        let state = crate::host::commands::tests::state();
        crate::host::commands::app::begin_connection(&state);
        let token = crate::host::commands::layout_io::SessionToken::new(&state);
        reset_connection_model(&mut state.inner.lock().unwrap());
        assert!(!token.is_current(&state));
    }
    #[test]
    fn resampler_arrivals_survive_no_frames_and_reconnect_resets_the_trace() {
        let state = crate::host::commands::tests::state();
        crate::host::diagnostics::select_resample(&state, true);
        let mut trace = crate::host::diagnostics::Trace::default();
        {
            let mut live = state.inner.lock().unwrap();
            for value in [10.0, 20.0, 30.0] {
                apply_event(&mut live, parser::OscEvent::StateLatencyInstant { value });
            }
            apply_event(
                &mut live,
                parser::OscEvent::StateResampleRatio { value: 1.001 },
            );
            live.resampling.copy_to(&mut trace);
            live.resampling.copy_to(&mut trace);
            assert_eq!(trace.series["latency"].len(), 3);
            assert_eq!(trace.series["ppm"].len(), 1);
            reset_connection_model(&mut live);
            apply_event(
                &mut live,
                parser::OscEvent::StateLatencyInstant { value: 40.0 },
            );
            live.resampling.copy_to(&mut trace);
            assert_eq!(trace.series["latency"].len(), 1);
            assert_eq!(trace.series["latency"][0].1, 40.0);
            assert!(trace.series["ppm"].is_empty());
        }
        crate::host::diagnostics::select_resample(&state, false);
        crate::host::diagnostics::select_resample(&state, true);
        state.read().resampling.copy_to(&mut trace);
        assert!(trace.series.values().all(|samples| samples.is_empty()));
    }

    #[test]
    fn reconnect_keeps_diagnostic_selection_without_a_ui_frame() {
        let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
        live.diagnostics
            .select(&std::collections::BTreeSet::from(["x".into()]));
        apply_event(
            &mut live,
            parser::OscEvent::StateDiagValues {
                value: "{\"x\":1}".into(),
            },
        );
        let mut trace = crate::host::diagnostics::Trace::default();
        live.diagnostics.copy_to(&mut trace);
        reset_connection_model(&mut live);
        apply_event(
            &mut live,
            parser::OscEvent::StateDiagValues {
                value: "{\"x\":2}".into(),
            },
        );
        live.diagnostics.copy_to(&mut trace);
        assert_eq!(trace.series["x"].len(), 1);
        assert_eq!(trace.series["x"][0].1, 2.0);
    }
    #[test]
    fn file_request_outcomes_survive_repeated_resets_until_consumed() {
        use crate::host::{commands::app, services::backend_files};
        use dispatch::BackendFileFailure;
        for complete in 0..3 {
            let state = crate::host::commands::tests::state();
            backend_files::begin(&state, "script", "file");
            if complete == 1 {
                let due = state.read().backend_file_pending.as_ref().unwrap().due;
                backend_files::tick(&state, due);
            } else if complete == 2 {
                apply_event(
                    &mut state.inner.lock().unwrap(),
                    parser::OscEvent::StateBackendFileContent {
                        backend: "script".into(),
                        key: "file".into(),
                        name: "file.lua".into(),
                        content: "saved".into(),
                        request_id: None,
                    },
                );
            }
            reset_connection_model(&mut state.inner.lock().unwrap());
            reset_connection_model(&mut state.inner.lock().unwrap());
            let failure = app::take_backend_file_error(&state, "script", "file").unwrap();
            assert!(matches!(
                (complete, failure),
                (1, BackendFileFailure::TimedOut) | (0 | 2, BackendFileFailure::ConnectionChanged)
            ));
            assert!(app::take_backend_file_error(&state, "script", "file").is_none());
        }
    }
}

/// What the two sending sockets must get past the operating system. macOS and
/// the BSDs refuse a UDP send larger than the socket's send buffer, which
/// starts at 9,216 bytes there, so these only pass on them when the socket has
/// had it raised.
#[cfg(test)]
mod send_size_tests {
    use super::*;

    /// The largest file the renderer accepts in a `backend/file/put` (its
    /// `BACKEND_FILE_MAX_BYTES`).
    const LARGEST_BACKEND_FILE: usize = 60_000;
    /// `net.inet.udp.maxdgram` as macOS ships it.
    const MACOS_DEFAULT_SEND_BUFFER: usize = 9_216;

    fn send_buffer(socket: &UdpSocket) -> usize {
        socket2::SockRef::from(socket).send_buffer_size().unwrap()
    }

    fn socket_with_send_buffer(size: usize) -> UdpSocket {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket2::SockRef::from(&socket)
            .set_send_buffer_size(size)
            .unwrap();
        socket
    }

    /// "At least", since Linux reports twice what it was asked for.
    #[test]
    fn a_small_send_buffer_is_raised() {
        let socket = socket_with_send_buffer(8_192);
        assert!(send_buffer(&socket) < SEND_BUF);
        ensure_send_buffer(&socket);
        assert!(send_buffer(&socket) >= SEND_BUF);
    }

    /// Asking for the minimum on a socket already past it would shrink it,
    /// which is what a plain `set` does to the Linux default.
    #[test]
    fn a_large_send_buffer_is_left_alone() {
        let socket = socket_with_send_buffer(2 * SEND_BUF);
        let before = send_buffer(&socket);
        assert!(before > SEND_BUF);
        ensure_send_buffer(&socket);
        assert_eq!(send_buffer(&socket), before);
    }

    /// The largest put leaves the socket plain, to an older renderer, and
    /// in its guarded bundle, to one that checks guards: the guard's 64
    /// bytes still fit the datagram.
    #[test]
    fn a_maximum_size_backend_file_put_leaves_the_listener_socket() {
        let owner = Owner {
            instance_epoch: 7,
            profile_generation: 3,
        };
        for issued in [Issued::Plain { session: 0 }, Issued::Guarded(owner)] {
            let renderer = UdpSocket::bind("127.0.0.1:0").unwrap();
            renderer
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let live = Arc::new(Mutex::new(Live::new(
                crate::model::app_state::AppState::new(Vec::new()),
            )));
            let stats = OscStats::new();
            // The renderer has said what it is.
            stats.issue.set(issued, 0);
            let (_, tx, mut worker) = spawn_listener(
                live,
                Arc::new(|| {}),
                stats,
                ListenerConfig {
                    listen_port: 0,
                    register: Some(renderer.local_addr().unwrap()),
                    metering: false,
                    playout_sync: true,
                },
            )
            .unwrap();
            let content = "x".repeat(LARGEST_BACKEND_FILE);
            tx.send(Control::Send {
                address: crate::osc_contract::CONTROL_BACKEND_FILE_PUT.into(),
                args: vec![
                    OscType::String("script".into()),
                    OscType::String("file".into()),
                    OscType::String("big.lua".into()),
                    OscType::String(content.clone()),
                    OscType::String("request".into()),
                ],
            })
            .unwrap();
            // Shutting down sends what is still queued.
            worker.shutdown();

            let mut buf = vec![0u8; RECV_BUF];
            let mut sent = None;
            // The registration messages come first.
            while let Ok(len) = renderer.recv(&mut buf) {
                let message = match decoder::decode_udp(&buf[..len]) {
                    Ok((_, OscPacket::Message(message))) => {
                        assert!(
                            matches!(issued, Issued::Plain { .. }) || {
                                message.addr != crate::osc_contract::CONTROL_BACKEND_FILE_PUT
                            }
                        );
                        message
                    }
                    Ok((_, OscPacket::Bundle(bundle))) => {
                        assert_eq!(issued, Issued::Guarded(owner));
                        match bundle.content.into_iter().nth(1) {
                            Some(OscPacket::Message(message)) => message,
                            other => panic!("{other:?}"),
                        }
                    }
                    Err(_) => continue,
                };
                if message.addr == crate::osc_contract::CONTROL_BACKEND_FILE_PUT {
                    sent = Some(message);
                    break;
                }
            }
            let sent = sent.expect("the put reaches the renderer");
            assert_eq!(sent.args.get(3), Some(&OscType::String(content)));
        }
    }

    #[test]
    fn a_synthetic_bundle_over_the_default_send_buffer_leaves_the_feed_socket() {
        // Every tick's bundle is then several times that default, and still
        // one datagram.
        const OBJECTS: u32 = 256;
        let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
        listener
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut worker = spawn_synthetic(OBJECTS, 50.0, port, None).unwrap();

        let mut buf = vec![0u8; RECV_BUF];
        let received = listener.recv(&mut buf);
        worker.shutdown();

        let len = received.expect("a bundle reaches the listener");
        let Ok((_, OscPacket::Bundle(bundle))) = decoder::decode_udp(&buf[..len]) else {
            panic!("the feed sends bundles");
        };
        let positions = bundle
            .content
            .iter()
            .filter(|packet| matches!(packet, OscPacket::Message(m) if m.addr.ends_with("/xyz")))
            .count();
        assert_eq!(positions, OBJECTS as usize);
        assert!(len > 2 * MACOS_DEFAULT_SEND_BUFFER, "only {len} bytes");
    }
}

/// The stream transport from Studio's side (#680, step 2), against a fake
/// engine: a UDP socket and, when the test wants one, a TCP listener on the
/// same port number.
#[cfg(test)]
mod stream_link_tests {
    use super::*;
    use crate::osc_contract::stream::{MAX_PACKET, frame, read_frame};
    use std::net::{TcpListener, TcpStream};

    struct FakeEngine {
        udp: UdpSocket,
        tcp: Option<TcpListener>,
    }

    impl FakeEngine {
        /// A UDP socket and, with `stream`, a TCP listener on its port number
        /// (another port is taken when that number is busy over UDP).
        ///
        /// A port free over both protocols is looked for three ways in turn,
        /// because Windows reserves ranges of ports per protocol (Hyper-V,
        /// WinNAT) inside the range it hands out, and a run of ephemeral
        /// ports of one protocol can sit entirely in a range reserved for
        /// the other: a UDP port refused over TCP 16 times in a row on CI,
        /// then a TCP port refused over UDP 64 times in a row. So: the port
        /// TCP picks, the port UDP picks, and one drawn below the range the
        /// system hands out, where nothing is reserved.
        fn new(stream: bool) -> Self {
            let timed = |udp: UdpSocket| {
                udp.set_read_timeout(Some(Duration::from_millis(100)))
                    .unwrap();
                udp
            };
            if !stream {
                return Self {
                    udp: timed(UdpSocket::bind("127.0.0.1:0").unwrap()),
                    tcp: None,
                };
            }
            let seed = std::process::id()
                ^ std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.subsec_nanos());
            let mut last_error = None;
            for attempt in 0..96u32 {
                let (tcp, udp) = match attempt % 3 {
                    0 => {
                        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
                        let port = tcp.local_addr().unwrap().port();
                        (Ok(tcp), UdpSocket::bind(("127.0.0.1", port)))
                    }
                    1 => {
                        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
                        let port = udp.local_addr().unwrap().port();
                        (TcpListener::bind(("127.0.0.1", port)), Ok(udp))
                    }
                    _ => {
                        let drawn = seed.wrapping_add(attempt.wrapping_mul(7919)) % 25_000;
                        let port = 20_000 + drawn as u16;
                        (
                            TcpListener::bind(("127.0.0.1", port)),
                            UdpSocket::bind(("127.0.0.1", port)),
                        )
                    }
                };
                match (tcp, udp) {
                    (Ok(tcp), Ok(udp)) => {
                        return Self {
                            udp: timed(udp),
                            tcp: Some(tcp),
                        };
                    }
                    (Err(e), _) | (_, Err(e)) => last_error = Some(e),
                }
            }
            panic!("no port free over both TCP and UDP; last refusal: {last_error:?}");
        }

        fn addr(&self) -> SocketAddr {
            self.udp.local_addr().unwrap()
        }

        fn accept(&self, within: Duration) -> Option<TcpStream> {
            let tcp = self.tcp.as_ref()?;
            tcp.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + within;
            while Instant::now() < deadline {
                if let Ok((stream, _)) = tcp.accept() {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    return Some(stream);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            None
        }

        /// The address of the next datagram that arrives within `within`.
        fn datagram(&self, within: Duration) -> Option<String> {
            let deadline = Instant::now() + within;
            let mut buf = [0u8; 4096];
            while Instant::now() < deadline {
                if let Ok((n, _)) = self.udp.recv_from(&mut buf) {
                    if let Ok((_, OscPacket::Message(m))) = decoder::decode_udp(&buf[..n]) {
                        return Some(m.addr);
                    }
                }
            }
            None
        }
    }

    fn read_message(stream: &mut TcpStream) -> Option<OscMessage> {
        let packet = read_frame(stream, MAX_PACKET).ok()??;
        match decoder::decode_udp(&packet).ok()?.1 {
            OscPacket::Message(m) => Some(m),
            OscPacket::Bundle(_) => None,
        }
    }

    fn send_message(stream: &mut TcpStream, addr: &str, args: Vec<OscType>) {
        let bytes = encoder::encode(&OscPacket::Message(OscMessage {
            addr: addr.into(),
            args,
        }))
        .unwrap();
        stream.write_all(&frame(&bytes).unwrap()).unwrap();
    }

    fn start(engine: &FakeEngine) -> (Arc<OscStats>, ControlTx, Worker) {
        let (stats, tx, worker, _) = start_with_model(engine);
        (stats, tx, worker)
    }

    fn start_with_model(engine: &FakeEngine) -> (Arc<OscStats>, ControlTx, Worker, SharedLive) {
        let stats = OscStats::new();
        let live: SharedLive = Arc::new(Mutex::new(Live::new(
            crate::model::app_state::AppState::new(Vec::new()),
        )));
        let (_, tx, worker) = spawn_listener(
            live.clone(),
            Arc::new(|| {}),
            stats.clone(),
            ListenerConfig {
                listen_port: 0,
                register: Some(engine.addr()),
                metering: false,
                playout_sync: false,
            },
        )
        .unwrap();
        (stats, tx, worker, live)
    }

    fn wait_for(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    use std::io::Write;

    /// An engine on this machine that serves the stream gets the
    /// registration, the heartbeat and the controls over TCP, and nothing
    /// over UDP; its heartbeat ack marks the client connected at once.
    #[test]
    fn a_local_engine_with_a_stream_is_reached_over_tcp() {
        let engine = FakeEngine::new(true);
        let (stats, tx, mut worker) = start(&engine);
        let mut stream = engine
            .accept(Duration::from_secs(5))
            .expect("Studio connects over TCP");
        let first: Vec<_> = (0..3)
            .map(|_| read_message(&mut stream).expect("a framed message").addr)
            .collect();
        assert_eq!(
            first,
            [
                crate::osc_contract::REGISTER,
                crate::osc_contract::CONTROL_METERING,
                crate::osc_contract::HEARTBEAT,
            ]
        );
        send_message(
            &mut stream,
            crate::osc_contract::HEARTBEAT_ACK,
            vec![OscType::Int(7), OscType::Int(0)],
        );
        wait_for("the ack over TCP registers the client", || {
            stats.registered.load(Ordering::Relaxed)
        });

        // An older renderer, which has said so.
        stats.issue.set(Issued::Plain { session: 0 }, 0);
        tx.send(Control::Send {
            address: "/test/over-the-stream".into(),
            args: vec![],
        })
        .unwrap();
        let mut seen = false;
        for _ in 0..16 {
            match read_message(&mut stream) {
                Some(m) if m.addr == "/test/over-the-stream" => {
                    seen = true;
                    break;
                }
                Some(_) => {}
                None => break,
            }
        }
        assert!(seen, "controls go over the stream");
        assert_eq!(
            engine.datagram(Duration::from_millis(300)),
            None,
            "nothing by UDP"
        );
        worker.shutdown();
    }

    /// No stream at the engine's port: datagrams, as before revision 2.
    #[test]
    fn an_engine_without_a_stream_is_reached_by_datagrams() {
        let engine = FakeEngine::new(false);
        let (_stats, _tx, mut worker) = start(&engine);
        assert_eq!(
            engine.datagram(Duration::from_secs(2)).as_deref(),
            Some(crate::osc_contract::REGISTER)
        );
        worker.shutdown();
    }

    /// The engine closes the stream (a restart, a handoff): the client is no
    /// longer connected, and it connects again.
    #[test]
    fn a_closed_stream_is_opened_again() {
        let engine = FakeEngine::new(true);
        let (stats, _tx, mut worker) = start(&engine);
        let mut stream = engine.accept(Duration::from_secs(5)).unwrap();
        let _ = read_message(&mut stream);
        send_message(
            &mut stream,
            crate::osc_contract::HEARTBEAT_ACK,
            vec![OscType::Int(7), OscType::Int(0)],
        );
        wait_for("registered", || stats.registered.load(Ordering::Relaxed));
        drop(stream);
        wait_for("the close is noticed", || {
            !stats.registered.load(Ordering::Relaxed)
        });
        let mut again = engine
            .accept(Duration::from_secs(5))
            .expect("Studio connects again");
        assert_eq!(
            read_message(&mut again).map(|m| m.addr).as_deref(),
            Some(crate::osc_contract::REGISTER)
        );
        worker.shutdown();
    }

    /// The stream closes while a frame holds what arrived before the close,
    /// the renderer's last ack among it: the ack is applied first and the
    /// close after it, so the registration ends and stays ended (an ack
    /// applied after the close would mark the client registered again, its
    /// fields waiting on a renderer that is gone, until the heartbeat timed
    /// out).
    #[test]
    fn a_close_after_a_waiting_ack_ends_the_registration() {
        let engine = FakeEngine::new(true);
        let (stats, _tx, mut worker) = start(&engine);
        let mut stream = engine.accept(Duration::from_secs(5)).unwrap();
        let _ = read_message(&mut stream);
        let ack = |stream: &mut TcpStream| {
            send_message(
                stream,
                crate::osc_contract::HEARTBEAT_ACK,
                vec![OscType::Int(7), OscType::Int(0)],
            )
        };
        ack(&mut stream);
        wait_for("registered", || stats.registered.load(Ordering::Relaxed));
        stats.apply_gate.hold_frame();
        ack(&mut stream);
        // Received and queued behind the frame before the close.
        std::thread::sleep(Duration::from_millis(100));
        drop(stream);
        // Connecting again does not wait for the frame.
        let _again = engine
            .accept(Duration::from_secs(5))
            .expect("Studio connects again");
        assert!(
            stats.registered.load(Ordering::Relaxed),
            "the close waits behind the ack"
        );
        stats.apply_gate.release_frame();
        wait_for("the close is applied", || {
            !stats.registered.load(Ordering::Relaxed)
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !stats.registered.load(Ordering::Relaxed),
            "nothing from before the close registers the client again"
        );
        worker.shutdown();
    }

    /// The stream closes behind a frame, and the link is made anew at once:
    /// what is published is still the registration the close ends, while
    /// whatever answers the new link has said nothing. A command queued
    /// meanwhile is not sent to it; a quit is, as always.
    #[test]
    fn nothing_is_sent_while_a_close_waits_behind_a_frame() {
        let engine = FakeEngine::new(true);
        let (stats, tx, mut worker) = start(&engine);
        let mut stream = engine.accept(Duration::from_secs(5)).unwrap();
        let _ = read_message(&mut stream);
        let ack = |stream: &mut TcpStream| {
            send_message(
                stream,
                crate::osc_contract::HEARTBEAT_ACK,
                vec![OscType::Int(7), OscType::Int(0)],
            )
        };
        ack(&mut stream);
        send_message(
            &mut stream,
            crate::osc_contract::STATE_CAPABILITIES,
            vec![OscType::String(r#"{"contractRevision":11}"#.into())],
        );
        wait_for("the renderer said what it speaks", || {
            stats.registered.load(Ordering::Relaxed)
                && stats.issue.now() == (Issued::Plain { session: 0 }, 0, true)
        });
        stats.apply_gate.hold_frame();
        ack(&mut stream);
        // Received and queued behind the frame before the close.
        std::thread::sleep(Duration::from_millis(100));
        drop(stream);
        let mut again = engine
            .accept(Duration::from_secs(5))
            .expect("Studio connects again");
        tx.send(Control::Send {
            address: crate::osc_contract::CONTROL_ROOM_RATIO_REAR.into(),
            args: vec![OscType::Float(1.0)],
        })
        .unwrap();
        tx.send(Control::Send {
            address: crate::osc_contract::CONTROL_QUIT.into(),
            args: vec![],
        })
        .unwrap();
        // Sent plain in its turn, whatever is known: what arrives before it
        // was sent before it.
        tx.send(Control::RefreshState).unwrap();
        let session = [
            crate::osc_contract::REGISTER,
            crate::osc_contract::HEARTBEAT,
            crate::osc_contract::CONTROL_METERING,
        ];
        let got: Vec<String> = std::iter::from_fn(|| read_message(&mut again))
            .filter(|m| !session.contains(&m.addr.as_str()))
            .map(|m| m.addr)
            .take(2)
            .collect();
        assert_eq!(
            got,
            [
                crate::osc_contract::CONTROL_QUIT,
                crate::osc_contract::CONTROL_STATE_REFRESH
            ],
            "the quit, and the command not sent ahead of the close"
        );
        stats.apply_gate.release_frame();
        worker.shutdown();
    }

    /// Something that is not an engine owns the port number over TCP: it
    /// accepts and never speaks OSC. Studio gives up on it and registers by
    /// datagrams.
    #[test]
    fn a_silent_stream_is_left_for_datagrams() {
        let engine = FakeEngine::new(true);
        let (_stats, _tx, mut worker) = start(&engine);
        let _held = engine.accept(Duration::from_secs(5)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut registered_by_udp = false;
        while !registered_by_udp && Instant::now() < deadline {
            registered_by_udp = engine.datagram(Duration::from_millis(200)).as_deref()
                == Some(crate::osc_contract::REGISTER);
        }
        assert!(registered_by_udp, "datagrams once the stream proved silent");
        worker.shutdown();
    }

    /// A session that was fully up over TCP (snapshot complete) loses its
    /// stream and carries on over datagrams, answered there: nothing about
    /// that session asks to register again, yet the stream is tried again
    /// and taken back.
    #[test]
    fn an_initialized_session_goes_back_to_the_stream() {
        let engine = FakeEngine::new(true);
        let (stats, _tx, mut worker, live) = start_with_model(&engine);
        let mut stream = engine.accept(Duration::from_secs(5)).unwrap();
        let _ = read_message(&mut stream);
        send_message(
            &mut stream,
            crate::osc_contract::HEARTBEAT_ACK,
            vec![OscType::Int(7), OscType::Int(0)],
        );
        send_message(
            &mut stream,
            crate::osc_contract::STATE_SNAPSHOT_COMPLETE,
            vec![],
        );
        wait_for("registered with the snapshot", || {
            stats.registered.load(Ordering::Relaxed) && live.lock().unwrap().app.osc_snapshot_ready
        });
        drop(stream);

        // The engine answers by datagrams from now on: every heartbeat or
        // registration gets an ack and the snapshot's end, so the datagram
        // session is healthy.
        let udp = engine.udp.try_clone().unwrap();
        let answering = Arc::new(AtomicBool::new(true));
        let answer = {
            let answering = answering.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                let reply = |addr: &str, args: Vec<OscType>| {
                    encoder::encode(&OscPacket::Message(OscMessage {
                        addr: addr.into(),
                        args,
                    }))
                    .unwrap()
                };
                while answering.load(Ordering::Relaxed) {
                    if let Ok((_, from)) = udp.recv_from(&mut buf) {
                        let ack = reply(
                            crate::osc_contract::HEARTBEAT_ACK,
                            vec![OscType::Int(7), OscType::Int(0)],
                        );
                        let done = reply(crate::osc_contract::STATE_SNAPSHOT_COMPLETE, vec![]);
                        let _ = udp.send_to(&ack, from);
                        let _ = udp.send_to(&done, from);
                    }
                }
            })
        };
        let again = engine.accept(Duration::from_secs(8));
        answering.store(false, Ordering::Relaxed);
        answer.join().unwrap();
        assert!(again.is_some(), "the stream is taken back");
        worker.shutdown();
    }
}

#[cfg(test)]
mod empty_layout_tests {
    use super::*;
    use crate::host::commands::speakers::{
        name_field, speaker_correction_filter_chosen, speaker_row,
    };

    /// A layout the renderer says empty has no speaker at the place
    /// followed, though the layout shown is kept: the text typed for the
    /// speaker that was there and a file being chosen for it end with it,
    /// nothing is typed or chosen while it lasts, and none of it is for a
    /// speaker of the same name that comes after.
    #[test]
    fn a_layout_said_empty_takes_the_speaker_followed_with_it() {
        let (state, rx) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        let layout = |json: &str| {
            let mut live = state.inner.lock().unwrap();
            handle_message(
                &OscMessage {
                    addr: crate::osc_contract::STATE_LAYOUT.into(),
                    args: vec![OscType::String(json.into())],
                },
                &mut live,
                &state.stats,
                &mut PacketOutcome::default(),
            );
        };
        let chosen =
            |row| speaker_correction_filter_chosen(&state, 0, "Left", row, "/f.wav".to_owned());
        let left = r#"{"speakers":[{"name":"Left","azimuth":-30}]}"#;
        let other_left = r#"{"speakers":[{"name":"Left","azimuth":30}]}"#;
        let empty = r#"{"speakers":[]}"#;
        layout(left);
        assert_eq!(name_field(&state, 0, "Left"), ("Left".into(), false));
        let before = speaker_row(&state);

        // Empty, frames drawn meanwhile (the layout of before is still
        // shown), then another Left at the same place.
        layout(empty);
        assert_eq!(name_field(&state, 0, "Left"), ("Left".into(), true));
        let during = speaker_row(&state);
        assert_ne!(during, before);
        // Each frame while it lasts: what is typed does not stay, a press
        // is not released on the row it began on, a file is not chosen.
        assert_eq!(name_field(&state, 0, "Left"), ("Left".into(), true));
        assert_ne!(speaker_row(&state), during);
        let during = speaker_row(&state);
        assert!(!chosen(during));
        layout(other_left);
        assert_ne!(speaker_row(&state), during);
        assert!(!chosen(before));
        assert!(!chosen(during));
        assert_eq!(rx.try_iter().count(), 0);
        // The one that came is followed as any other.
        assert_eq!(name_field(&state, 0, "Left"), ("Left".into(), false));
        let after = speaker_row(&state);
        assert!(chosen(after));
        assert_eq!(rx.try_iter().count(), 1);

        // Empty then another Left with no frame between them.
        layout(empty);
        layout(left);
        assert_eq!(name_field(&state, 0, "Left"), ("Left".into(), true));
        assert_ne!(speaker_row(&state), after);
        assert!(!chosen(after));

        // A layout that does not say its speakers says nothing of them.
        assert_eq!(name_field(&state, 0, "Left"), ("Left".into(), false));
        let row = speaker_row(&state);
        layout(r#"{"name":"x"}"#);
        assert_eq!(name_field(&state, 0, "Left"), ("Left".into(), false));
        assert_eq!(speaker_row(&state), row);

        // A layout of this machine selected while the renderer's is empty
        // is not the one that lost its speakers.
        layout(empty);
        {
            let mut live = state.inner.lock().unwrap();
            let mut local = live.app.layouts[0].clone();
            local.key = "local".into();
            live.app.layouts.push(local);
            live.app.selected_layout_key = Some("local".into());
        }
        assert_eq!(name_field(&state, 0, "Left"), ("Left".into(), true));
        assert_eq!(name_field(&state, 0, "Left"), ("Left".into(), false));
    }
}

#[cfg(test)]
mod stale_object_test_tests {
    use super::*;

    /// A renderer that came back on the same address may have been told to
    /// move an object test before it was known to be another one, and so
    /// be playing it: the test is ended for the view, and what the renderer
    /// of before was last told is handed to the listener to turn off.
    #[test]
    fn a_renderer_that_came_back_is_told_to_stop_the_object_test_of_before() {
        let stats = OscStats::new();
        let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
        let ack = |epoch: i32| OscMessage {
            addr: "/omniphony/heartbeat/ack".into(),
            args: vec![OscType::Int(epoch), OscType::Int(0)],
        };
        let mut out = PacketOutcome::default();
        handle_message(&ack(1), &mut live, &stats, &mut out);
        assert!(out.stale_object_test.is_none());
        let told = vec![OscType::Int(1), OscType::Float(0.5)];
        live.object_test_on = Some(told.clone());
        // The same renderer again: nothing.
        let mut out = PacketOutcome::default();
        handle_message(&ack(1), &mut live, &stats, &mut out);
        assert!(out.stale_object_test.is_none());
        assert_eq!(live.object_test_ended, 0);
        // Another one.
        let mut out = PacketOutcome::default();
        handle_message(&ack(2), &mut live, &stats, &mut out);
        assert_eq!(out.stale_object_test, Some(told));
        assert!(live.object_test_on.is_none());
        assert_eq!(live.object_test_ended, 1);
        // And no test playing: nothing to stop.
        let mut out = PacketOutcome::default();
        handle_message(&ack(3), &mut live, &stats, &mut out);
        assert!(out.stale_object_test.is_none());
        assert_eq!(live.object_test_ended, 1);
    }
}
