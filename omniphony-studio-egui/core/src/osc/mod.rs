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
mod link;
pub mod pairing_desk;
pub(crate) use link::LOST_PAIRING;
#[allow(dead_code)]
pub mod parser;
mod playout;
pub mod secure;
pub mod state_sync;

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rosc::{OscBundle, OscError, OscMessage, OscPacket, OscTime, OscType, decoder, encoder};

use crate::host::runtime::{StopToken, Worker};
use dispatch::{Change, Live, apply_event};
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
/// How long one turn of the listener goes on sending control messages (one
/// always goes): an upload keeps the control channel full, and a link
/// slowed down by the engine would otherwise keep the listener sending,
/// with no turn left for what it receives (the acknowledgements) or for its
/// heartbeat.
const CONTROL_TURN: Duration = Duration::from_millis(20);
/// While control messages are still queued, what is received goes first:
/// the channel is sent from only once nothing more is waiting, or after
/// this many turns that each received something.
const RECEIVE_FIRST: u32 = 64;
/// How long the listener waits on the link when control messages are still
/// queued: barely, so that they go on at the link's pace.
const CONTROL_YIELD: Duration = Duration::from_millis(1);
/// While `osc_snapshot_ready` is false, re-register this often (host value).
const SNAPSHOT_REQUEST_INTERVAL: Duration = Duration::from_secs(1);
const RECV_BUF: usize = 65_536;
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
    /// What became of the messages of the upload in progress: whether they
    /// all left on the link its `begin` left on (see [`UploadLink`]).
    pub upload_link: UploadLink,
    /// The renderer's last goodbye, for the auto-start watchdog.
    pub goodbye: Goodbye,
    /// The engines this Studio is paired with, and the authenticated
    /// session's state (`secure`).
    pub remote: secure::Remote,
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
/// reserves each chunk before queueing it ([`Control::SendUpload`]), and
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

/// Whether an upload's messages all left on one link.
///
/// The renderer binds a chunked transfer to the sender of its `begin`: the
/// source of its datagrams, or its stream connection. The listener changes
/// link on its own (it moves to the stream when the renderer on this machine
/// serves one, back to datagrams when the stream ends, to another renderer
/// on a reconnect), and only the listener knows which link a message leaves
/// on: the uploader queues its messages before they are sent. So the
/// listener holds each transfer to the link its `begin` left on, drops what
/// would leave on another instead of sending it (the renderer would refuse
/// it), and says so here; the uploader then begins again, on the link there
/// is now.
#[derive(Default)]
pub struct UploadLink {
    state: Mutex<UploadLinkState>,
    moved: std::sync::Condvar,
    /// Held while a choice takes its ticket and selects its file, and while
    /// a finished upload checks its ticket and selects: an older upload's
    /// selection never lands after a newer choice's. Taken before any other
    /// lock a selection takes, and never while one is held.
    choice: Mutex<()>,
}

/// The setting a file is chosen for: a choice supersedes earlier choices
/// for the same setting only (clearing one speaker's filter leaves another
/// speaker's upload alone).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    ObjectClip,
    CorrectionFilter(i32),
    /// The binaural source: SOFA, BRIR or a built-in one.
    Hrir,
}

/// A choice of a file for a [`Setting`] ([`UploadLink::ticket`],
/// [`UploadLink::choose`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticket {
    n: u64,
    setting: Setting,
}

impl Ticket {
    /// Its number, unique in this run.
    pub fn number(self) -> u64 {
        self.n
    }
}

#[derive(Default)]
struct UploadLinkState {
    /// The transfer in progress: the last one begun.
    transfer: u64,
    /// The setting the transfer in progress (or last done) is for.
    transfer_for: Option<Setting>,
    /// Where ticket numbers come from.
    next: u64,
    /// The last upload the user asked for ([`UploadLink::ticket`]): only it
    /// may begin a transfer (the engine takes one at a time).
    latest_ticket: u64,
    /// The last choice made for each setting: only it may select its file.
    choices: Vec<(Setting, u64)>,
    /// Its messages the listener has dealt with, sent or not.
    handled: u32,
    /// One of them was not sent on the link of its `begin`.
    lost: bool,
    /// The link its `begin` left on is a stream (as of its first message).
    stream: bool,
    closed: bool,
}

/// What became of a transfer's messages ([`UploadLink::settled`]).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum UploadFate {
    /// All of them left on one link.
    Delivered,
    /// The link changed, a message could not be sent, or there is no
    /// renderer to send to: what the renderer holds of it, if anything, is
    /// not the whole of it. Begin again.
    LinkLost,
    /// Another transfer was begun since: this one is over.
    Superseded,
    /// The listener did not get to all of them in the time given, or it is
    /// gone.
    Stalled,
}

impl UploadLink {
    /// A new upload the user asked for: from now on only it may begin a
    /// transfer ([`Self::begin_as`]), so an older one retrying never
    /// supersedes it.
    pub fn ticket(&self, setting: Setting) -> Ticket {
        let mut state = self.state.lock().unwrap();
        let ticket = Self::chosen_locked(&mut state, setting);
        state.latest_ticket = ticket.n;
        ticket
    }

    /// A new choice for `setting`: the last one for it from now on.
    fn chosen_locked(state: &mut UploadLinkState, setting: Setting) -> Ticket {
        state.next += 1;
        let n = state.next;
        match state.choices.iter_mut().find(|(s, _)| *s == setting) {
            Some(entry) => entry.1 = n,
            None => state.choices.push((setting, n)),
        }
        Ticket { n, setting }
    }

    fn is_latest_choice(state: &UploadLinkState, ticket: Ticket) -> bool {
        state
            .choices
            .iter()
            .any(|&(s, n)| s == ticket.setting && n == ticket.n)
    }

    /// A choice the user made now for `setting` that needs no upload (a
    /// path the engine reads, a built-in source, a filter cleared): `select`
    /// runs before any upload for that setting that finishes meanwhile may
    /// select its own file, and a transfer under way for it is over (an
    /// engine that activates a file on its `end` must not get it).
    pub fn choose<R>(&self, setting: Setting, select: impl FnOnce(Ticket) -> R) -> R {
        let _choice = self.choice.lock().unwrap();
        let ticket = {
            let mut state = self.state.lock().unwrap();
            let ticket = Self::chosen_locked(&mut state, setting);
            self.end_transfer_for_locked(&mut state, setting);
            ticket
        };
        select(ticket)
    }

    /// A transfer under way for `setting` is over: nothing more of it is
    /// sent, its `end` included.
    fn end_transfer_for_locked(&self, state: &mut UploadLinkState, setting: Setting) {
        if state.transfer_for == Some(setting) {
            state.transfer += 1;
            state.handled = 0;
            state.lost = false;
            self.moved.notify_all();
        }
    }

    /// A choice made earlier (a download chosen then) whose file needs no
    /// upload, made effective now: as [`Self::choose`], if it is still the
    /// last choice for its setting. Whether `select` ran.
    pub fn enact(&self, ticket: Ticket, select: impl FnOnce()) -> bool {
        let _choice = self.choice.lock().unwrap();
        {
            let mut state = self.state.lock().unwrap();
            if !Self::is_latest_choice(&state, ticket) {
                return false;
            }
            self.end_transfer_for_locked(&mut state, ticket.setting);
        }
        select();
        true
    }

    /// A choice for `setting` made now whose file is not there yet (a
    /// download): it supersedes earlier choices for the setting, and begins
    /// nothing until [`Self::renew`]ed.
    pub fn reserve(&self, setting: Setting) -> Ticket {
        Self::chosen_locked(&mut self.state.lock().unwrap(), setting)
    }

    /// A choice taken earlier (a download chosen then, done now) that is
    /// still the last for its setting becomes an upload asked for now: it
    /// may begin a transfer. `None` once chosen over.
    pub fn renew(&self, ticket: Ticket) -> Option<Ticket> {
        let mut state = self.state.lock().unwrap();
        if !Self::is_latest_choice(&state, ticket) {
            return None;
        }
        let renewed = Self::chosen_locked(&mut state, ticket.setting);
        state.latest_ticket = renewed.n;
        Some(renewed)
    }

    /// Run `select` if `ticket` is still the last choice made for its
    /// setting, and say whether it ran. No newer choice can be made while it
    /// runs.
    pub fn select_if_latest(&self, ticket: Ticket, select: impl FnOnce()) -> bool {
        let _choice = self.choice.lock().unwrap();
        if !Self::is_latest_choice(&self.state.lock().unwrap(), ticket) {
            return false;
        }
        select();
        true
    }

    /// The pairing the transfer in progress was sent under is forgotten: it
    /// is over, and no upload asked for before may begin again (over a link
    /// in the clear, it would resend the whole file there).
    pub(crate) fn revoke(&self) {
        // Not while a finished upload selects: one that passed its check
        // before the revocation has queued its selection before Forget's.
        let _choice = self.choice.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        state.next += 1;
        state.latest_ticket = state.next;
        state.choices.clear();
        state.transfer += 1;
        state.handled = 0;
        state.lost = false;
        self.moved.notify_all();
    }

    /// Begin a transfer for upload `ticket`, if it is still the latest one
    /// asked for: the number its messages carry. `None` once a newer upload
    /// was asked for. Checked and begun under one lock.
    /// Nor once another choice was made for its setting.
    pub fn begin_as(&self, ticket: Ticket) -> Option<u64> {
        let mut state = self.state.lock().unwrap();
        if state.latest_ticket != ticket.n || !Self::is_latest_choice(&state, ticket) {
            return None;
        }
        state.transfer_for = Some(ticket.setting);
        Some(Self::begin_locked(&mut state, &self.moved))
    }

    /// Begin a transfer for a new upload: the number its messages carry.
    /// Ticket and transfer are taken under one lock: no newer upload asked
    /// for meanwhile is superseded by it.
    pub fn begin(&self) -> u64 {
        let mut state = self.state.lock().unwrap();
        state.next += 1;
        state.latest_ticket = state.next;
        state.transfer_for = None;
        Self::begin_locked(&mut state, &self.moved)
    }

    fn begin_locked(state: &mut UploadLinkState, moved: &std::sync::Condvar) -> u64 {
        state.transfer += 1;
        state.handled = 0;
        state.lost = false;
        state.stream = false;
        moved.notify_all();
        state.transfer
    }

    /// Wait for the listener to have sent the `begin` of `transfer`, and say
    /// whether it left on a stream: what sizes its chunks. Only the listener
    /// knows, and only then. An `Err` is what became of the transfer
    /// instead (never [`UploadFate::Delivered`]).
    pub fn begun(&self, transfer: u64, patience: Duration) -> Result<bool, UploadFate> {
        match self.settled(transfer, 1, patience) {
            UploadFate::Delivered => Ok(self.state.lock().unwrap().stream),
            fate => Err(fate),
        }
    }

    /// Whether `transfer` is the one in progress: the listener sends
    /// nothing of one that another has replaced.
    fn is_current(&self, transfer: u64) -> bool {
        self.state.lock().unwrap().transfer == transfer
    }

    /// Whether `transfer` may go on: false once one of its messages was
    /// lost to a change of link, another transfer was begun, or the
    /// listener is gone. Sending more of it would be for nothing.
    pub fn steady(&self, transfer: u64) -> bool {
        let state = self.state.lock().unwrap();
        state.transfer == transfer && !state.lost && !state.closed
    }

    /// Wait for the listener to have dealt with the `queued` messages of
    /// `transfer`, and say what became of them. `patience` is how long it
    /// may go without dealing with one more.
    pub fn settled(&self, transfer: u64, queued: u32, patience: Duration) -> UploadFate {
        let mut state = self.state.lock().unwrap();
        loop {
            if state.transfer != transfer {
                return UploadFate::Superseded;
            }
            if state.lost {
                return UploadFate::LinkLost;
            }
            if state.closed {
                return UploadFate::Stalled;
            }
            if state.handled >= queued {
                return UploadFate::Delivered;
            }
            let before = state.handled;
            let (next, timeout) = self.moved.wait_timeout(state, patience).unwrap();
            state = next;
            if timeout.timed_out() && state.transfer == transfer && state.handled == before {
                return UploadFate::Stalled;
            }
        }
    }

    /// The listener dealt with one message of `transfer`: `sent` on the
    /// link of its `begin`, or not. `stream` is what the link was then.
    pub(crate) fn handled(&self, transfer: u64, sent: bool, stream: bool) {
        let mut state = self.state.lock().unwrap();
        if state.transfer != transfer {
            return;
        }
        if state.handled == 0 {
            state.stream = stream;
        }
        state.handled = state.handled.saturating_add(1);
        state.lost |= !sent;
        self.moved.notify_all();
    }

    /// The listener stops: nothing queued will be sent.
    fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.moved.notify_all();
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
            upload_link: UploadLink::default(),
            goodbye: Goodbye::default(),
            remote: secure::Remote::default(),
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
    /// [`Control::Send`] for one message of the chunked upload `transfer`
    /// (numbered by [`UploadLink::begin`]). Its `begin` is its `first`
    /// message and fixes the link of the transfer: a later one is sent only
    /// if the link is still that one, and reported to
    /// [`OscStats::upload_link`] either way. `bytes` were reserved in
    /// [`OscStats::send_window`] (0 for a message that reserved none):
    /// released once handled.
    SendUpload {
        transfer: u64,
        first: bool,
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
    /// A pairing was forgotten: lift the holds on `release`. Queued behind
    /// every control the user gave before Forget, so all of them meet the
    /// engine still held (offline, or its revoked stream: nothing goes in
    /// the clear), and only what follows Forget may reach it without
    /// authentication.
    Forgotten {
        release: Vec<SocketAddr>,
    },
}

pub type ControlTx = Sender<Control>;

/// What the listener does with [`Control::Forgotten`]: the holds go.
pub(crate) fn forgotten(stats: &OscStats, release: &[SocketAddr]) {
    for addr in release {
        stats.remote.release(*addr);
    }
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
    let socket = UdpSocket::bind((listen_address(cfg.register), cfg.listen_port))?;
    // Every control message leaves through this socket, backend files included.
    ensure_send_buffer(&socket);
    let port = socket.local_addr()?.port();
    socket.set_read_timeout(Some(READ_TIMEOUT))?;
    stats.listen_port.store(u64::from(port), Ordering::Relaxed);
    let (tx, rx) = mpsc::channel();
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
    mut socket: UdpSocket,
    mut port: u16,
    live: SharedLive,
    waker: Waker,
    stats: Arc<OscStats>,
    register: Option<SocketAddr>,
    metering: bool,
    playout_sync: bool,
    control: Receiver<Control>,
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
    let mut read_timeout = READ_TIMEOUT;
    let mut last_snapshot_request = Instant::now();
    let mut register = register;
    let mut metering = metering;
    *stats.target.lock().unwrap() = register;
    // The way to the renderer: a stream when it is on this machine and
    // serves one, datagrams otherwise (see `link`).
    let mut link = Link::Datagram;
    let mut backoff = Backoff::default();
    let mut next_tcp_probe = Instant::now() + TCP_PROBE_INTERVAL;
    // The upload in progress and where its `begin` went: the transfer, the
    // link (`Link::id`) and the renderer. See `UploadLink`.
    let mut upload_on: Option<(u64, u64, SocketAddr)> = None;
    // An authenticated stream was closed for its forgotten pairing: the
    // controls queued until the next drain were queued under it (or right
    // after Forget, before the listener saw it), and none of them is sent,
    // in the clear or otherwise.
    let mut drop_queued_sends = false;
    // Control messages left in the channel by the last turn's burst, and
    // the turns since one was sent from.
    let mut control_backlog = false;
    let mut turns_without_control = 0u32;

    if let Some(addr) = register {
        register_with(
            &mut link,
            &mut backoff,
            &stats.remote,
            &socket,
            addr,
            port,
            metering,
        );
    }

    loop {
        let stream_packet: Vec<u8>;
        let incoming = match link.receive(&socket, &mut buf, read_timeout, &mut backoff) {
            Ok(Received::Datagram(n, from)) => Some((&buf[..n], from)),
            Ok(Received::Packet(packet, from)) => {
                stream_packet = packet;
                Some((&stream_packet[..], from))
            }
            Ok(Received::Timeout) => None,
            Ok(closed @ (Received::StreamClosed | Received::Revoked)) => {
                if matches!(closed, Received::Revoked) {
                    drop_queued_sends = true;
                    // Nor is an upload begun again after it.
                    stats.upload_link.revoke();
                }
                // The renderer went away, or the port was not an engine's:
                // register again, which tries the stream again when allowed.
                stats.registered.store(false, Ordering::Relaxed);
                repaint_pending = true;
                if let Some(addr) = register {
                    register_with(
                        &mut link,
                        &mut backoff,
                        &stats.remote,
                        &socket,
                        addr,
                        port,
                        metering,
                    );
                }
                None
            }
            Err(e) => {
                log::error!("[osc] recv failed: {e}");
                std::thread::sleep(Duration::from_millis(50));
                None
            }
        };
        // Only the engine's packets go before the control channel: anyone
        // else's (dropped below) must not hold it back.
        let received = incoming.is_some_and(|(_, from)| accepts_sender(register, from));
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
                    Ok(packet) => {
                        let mut outcome = PacketOutcome::default();
                        {
                            let mut model = live.lock().unwrap();
                            handle_packet(
                                &packet,
                                &mut model,
                                &stats,
                                &mut outcome,
                                &mut playout,
                                Instant::now(),
                            );
                            if outcome.producer_changed {
                                playout.reset();
                            }
                            model.playout_delay = playout.delay(Instant::now());
                            // Asked here, where the model is locked anyway:
                            // packets keep coming (meters, the heartbeat
                            // acks), so a lost reply is asked again soon.
                            outcome.refresh = model.state_sync.refresh_due(Instant::now());
                        }
                        // A state update went missing: the snapshot again,
                        // and nothing else.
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
                                log::warn!(
                                    "[osc] renderer does not know this client; re-registering"
                                );
                            } else {
                                log::debug!(
                                    "[osc] renderer does not know this client; re-registering"
                                );
                            }
                            register_with(
                                &mut link,
                                &mut backoff,
                                &stats.remote,
                                &socket,
                                addr,
                                port,
                                metering,
                            );
                        }
                        if outcome.ack {
                            last_ack = Instant::now();
                        }
                        if outcome.change != Change::None {
                            repaint_pending = true;
                        }
                    }
                    Err(e) => log::debug!("[osc] undecodable packet ({n} bytes): {e:?}"),
                }
            }
            Some(_) | None => {}
        }

        // What the listener has now reached, out of the queue and into the
        // model.
        let now = Instant::now();
        if playout.next_due_in(now) == Some(Duration::ZERO) {
            let mut outcome = PacketOutcome::default();
            {
                let mut model = live.lock().unwrap();
                playout.release_due(now, |m| {
                    handle_message(&m, &mut model, &stats, &mut outcome);
                });
                model.playout_delay = playout.delay(now);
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
        if control_backlog {
            wanted = wanted.min(CONTROL_YIELD);
        }
        if wanted != read_timeout {
            match socket.set_read_timeout(Some(wanted)) {
                Ok(()) => read_timeout = wanted,
                Err(e) => log::debug!("[osc] set_read_timeout({wanted:?}): {e}"),
            }
        }

        // Drain the control channel. `Reconnect` works without a target;
        // everything else needs one and is dropped otherwise (the host does
        // the same: no socket target, no send). A burst at a time, so that
        // what is received and the heartbeat get their turn; but all of it
        // when it is dropped (a revoked stream's queue), which is quick and
        // must not reach the next link.
        let turn = Instant::now();
        // Closing: whatever is queued goes first, all of it (a last stop of
        // the test signal among it), as before the turns were bounded.
        let stopping = stop.cancelled();
        let send_now = !control_backlog
            || stopping
            || drop_queued_sends
            || !received
            || turns_without_control + 1 >= RECEIVE_FIRST;
        let mut next_control = if send_now {
            turns_without_control = 0;
            control_backlog = false;
            control.try_recv().ok()
        } else {
            turns_without_control += 1;
            None
        };
        while let Some(msg) = next_control.take() {
            match msg {
                Control::Reconnect { target, request } => {
                    // What follows is for the engine now chosen.
                    drop_queued_sends = false;
                    // An upload does not go on across a registration.
                    upload_on = None;
                    register = Some(target);
                    *stats.target.lock().unwrap() = register;
                    stats.registered.store(false, Ordering::Relaxed);
                    // A goodbye from the old target says nothing of the new.
                    stats.goodbye.forget();
                    last_ack = Instant::now();
                    last_snapshot_request = Instant::now();
                    playout.reset();
                    {
                        let mut model = live.lock().unwrap();
                        apply_connection_reset(&mut model, request);
                    }
                    repaint_pending = true;
                    // Another renderer: its own stream, if it serves one.
                    link.close();
                    backoff.reset();
                    // And its own reach: a renderer on another machine
                    // cannot answer a socket bound to loopback.
                    port = rebind_for_target(&mut socket, target, port, read_timeout);
                    stats.listen_port.store(u64::from(port), Ordering::Relaxed);
                    register_with(
                        &mut link,
                        &mut backoff,
                        &stats.remote,
                        &socket,
                        target,
                        port,
                        metering,
                    );
                }
                Control::SetMetering { enabled } => {
                    metering = enabled;
                    if let Some(addr) = register.filter(|_| !drop_queued_sends) {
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
                Control::Forgotten { release } => {
                    forgotten(&stats, &release);
                    // What follows Forget was given after it: sent.
                    drop_queued_sends = false;
                    // Reached as the user now chose: register again, on
                    // whatever link its pairing (or none) gives it. Until
                    // that link acknowledges and sends its state, Studio is
                    // not connected: the stream that answered is gone.
                    upload_on = None;
                    if let Some(addr) = register {
                        stats.registered.store(false, Ordering::Relaxed);
                        live.lock().unwrap().app.osc_snapshot_ready = false;
                        last_snapshot_request = Instant::now();
                        repaint_pending = true;
                        link.close();
                        backoff.reset();
                        register_with(
                            &mut link,
                            &mut backoff,
                            &stats.remote,
                            &socket,
                            addr,
                            port,
                            metering,
                        );
                    }
                }
                Control::Send { address, args } => {
                    if let Some(addr) = register.filter(|_| !drop_queued_sends) {
                        send_args(&mut link, &socket, addr, &address, args);
                    }
                }
                Control::SendUpload {
                    transfer,
                    first,
                    address,
                    args,
                    bytes,
                } => {
                    let on_stream = link.is_stream();
                    let mut refused_by_stream = false;
                    let sent = match register.filter(|_| !drop_queued_sends) {
                        // Nothing of a transfer another one has replaced.
                        Some(addr) if stats.upload_link.is_current(transfer) => {
                            let here = (transfer, link.id(), addr);
                            if first {
                                upload_on = Some(here);
                            }
                            // Not on another link than its `begin`: the
                            // renderer would take it for another sender's.
                            let sent = upload_on == Some(here) && {
                                let taken = send_args(&mut link, &socket, addr, &address, args);
                                refused_by_stream = on_stream && !taken;
                                taken
                            };
                            // A transfer with a message missing is over:
                            // the rest of it is not sent either.
                            if !sent {
                                upload_on = None;
                            }
                            sent
                        }
                        _ => false,
                    };
                    stats.send_window.release(bytes);
                    stats.upload_link.handled(transfer, sent, on_stream);
                    // A stream that refused a message is closed, and stays
                    // the link until the next wait on it says so: go and
                    // wait, so the transfer begun again does not go to it.
                    if refused_by_stream {
                        break;
                    }
                }
                Control::SubscribeGainTable {
                    have_version,
                    speaker_index,
                } => {
                    if let Some(addr) = register.filter(|_| !drop_queued_sends) {
                        send_ints(
                            &mut link,
                            &socket,
                            addr,
                            "/omniphony/control/debug/speaker_gaintable/subscribe",
                            &[have_version, speaker_index],
                        );
                    }
                }
                Control::UnsubscribeGainTable => {
                    if let Some(addr) = register.filter(|_| !drop_queued_sends) {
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
            if turn.elapsed() >= CONTROL_TURN && !drop_queued_sends && !stopping {
                control_backlog = true;
                break;
            }
            next_control = control.try_recv().ok();
        }
        if control_backlog && read_timeout > CONTROL_YIELD {
            match socket.set_read_timeout(Some(CONTROL_YIELD)) {
                Ok(()) => read_timeout = CONTROL_YIELD,
                Err(e) => log::debug!("[osc] set_read_timeout({CONTROL_YIELD:?}): {e}"),
            }
        }
        // The queue as it was when the revoked stream closed is gone.
        drop_queued_sends = false;

        stats.stream_link.store(link.is_stream(), Ordering::Relaxed);
        // Closing with messages left by a turn bounded before it knew: one
        // more turn sends them.
        if stop.cancelled() && !control_backlog {
            stats.registered.store(false, Ordering::Relaxed);
            stats.stream_link.store(false, Ordering::Relaxed);
            stats.send_window.close();
            stats.upload_link.close();
            link.close();
            return;
        }
        // The turn left to a closing listener only sends what is queued.
        if let Some(addr) = register.filter(|_| !stop.cancelled()) {
            let now = Instant::now();
            // On datagrams with a renderer on this machine: try the stream
            // again on a timer of its own. Nothing else would once the
            // session is up, since a healthy datagram session never needs to
            // register again.
            if !link.is_stream() && now >= next_tcp_probe {
                next_tcp_probe = now + TCP_PROBE_INTERVAL;
                if link.prepare(addr, &mut backoff, &stats.remote) {
                    last_snapshot_request = now;
                    register_with(
                        &mut link,
                        &mut backoff,
                        &stats.remote,
                        &socket,
                        addr,
                        port,
                        metering,
                    );
                }
            }
            // Until the renderer's state bundle has fully arrived, keep asking
            // for it (the host's `SNAPSHOT_REQUEST_INTERVAL`).
            if now.duration_since(last_snapshot_request) >= SNAPSHOT_REQUEST_INTERVAL
                && !live.lock().unwrap().app.osc_snapshot_ready
            {
                last_snapshot_request = now;
                log::debug!("[osc] snapshot not ready yet, re-requesting the live state bundle");
                register_with(
                    &mut link,
                    &mut backoff,
                    &stats.remote,
                    &socket,
                    addr,
                    port,
                    metering,
                );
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
                if stats.registered.load(Ordering::Relaxed)
                    && now.duration_since(last_ack) >= HEARTBEAT_TIMEOUT
                {
                    log::warn!("[osc] heartbeat timeout, re-registering");
                    stats.registered.store(false, Ordering::Relaxed);
                    repaint_pending = true;
                    // A stream that stopped answering is dead too.
                    link.close();
                    register_with(
                        &mut link,
                        &mut backoff,
                        &stats.remote,
                        &socket,
                        addr,
                        port,
                        metering,
                    );
                }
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

/// Where the listener binds: loopback when the renderer it talks to is on
/// this machine, so nothing from the network reaches the parser at all;
/// every interface for a renderer elsewhere, or none named (listen-only),
/// where datagrams may come from another machine. Only the sender's address
/// is checked then ([`accepts_sender`]): the renderer replies from a port of
/// its own choosing, not the one it listens on.
fn listen_address(target: Option<SocketAddr>) -> std::net::IpAddr {
    match target {
        Some(target) if target.ip().is_loopback() => std::net::Ipv4Addr::LOCALHOST.into(),
        _ => std::net::Ipv4Addr::UNSPECIFIED.into(),
    }
}

/// Move the listener to the address its new target calls for
/// ([`listen_address`]), on the same port: opened for a renderer on this
/// machine it is bound to loopback, where a renderer elsewhere can send it
/// nothing, and back on a local renderer it must stop hearing the network.
/// Returns the port it listens on, the one registered with the renderer.
///
/// The two addresses cannot hold one port together, so the old socket is
/// closed before the new one is bound; a spare socket stands in between, and
/// stays if neither address can be bound again, on a port of its own, which
/// is then the one returned. What waited in the old socket is lost with it:
/// it came from the renderer being left.
fn rebind_for_target(
    socket: &mut UdpSocket,
    target: SocketAddr,
    port: u16,
    read_timeout: Duration,
) -> u16 {
    let wanted = listen_address(Some(target));
    let current = match socket.local_addr() {
        Ok(addr) if addr.ip() != wanted => addr.ip(),
        _ => return port,
    };
    let spare = match UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0)) {
        Ok(spare) => spare,
        Err(e) => {
            log::warn!("[osc] could not move the listener to {wanted}: {e}");
            return port;
        }
    };
    drop(std::mem::replace(socket, spare));
    match UdpSocket::bind((wanted, port)).or_else(|e| {
        log::warn!("[osc] could not listen on {wanted}:{port} ({e}); staying on {current}");
        UdpSocket::bind((current, port))
    }) {
        Ok(rebound) => *socket = rebound,
        Err(e) => log::warn!("[osc] port {port} was lost ({e}); listening on another one"),
    }
    ensure_send_buffer(socket);
    if let Err(e) = socket.set_read_timeout(Some(read_timeout)) {
        log::debug!("[osc] set_read_timeout({read_timeout:?}): {e}");
    }
    let port = socket.local_addr().map_or(port, |addr| addr.port());
    log::info!("[osc] listening on {wanted}:{port} for {target}");
    port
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

fn apply_connection_reset(model: &mut Live, request: u64) {
    reset_connection_model(model);
    if model.queued_connection_request == Some(request) {
        model.queued_connection_request = None;
    }
}

fn reset_connection_model(model: &mut Live) {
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
    fresh.pending_connection_request = model.pending_connection_request;
    fresh.queued_connection_request = model.queued_connection_request;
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
    stats.messages.fetch_add(1, Ordering::Relaxed);
    if m.addr == crate::osc_contract::STATE_SHUTDOWN {
        stats.registered.store(false, Ordering::Relaxed);
        // After the registration is dropped: the watchdog it wakes must find
        // the link down.
        stats.goodbye.heard(Instant::now());
        live.app.osc_snapshot_ready = false;
        out.change = out.change.max(Change::Snapshot);
        return;
    }
    match is_heartbeat_address(&m.addr) {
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
    backoff: &mut Backoff,
    remote: &secure::Remote,
    socket: &UdpSocket,
    to: SocketAddr,
    listen_port: u16,
    metering: bool,
) {
    link.prepare(to, backoff, remote);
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

/// Send one message, and say whether the link took it (which, for a
/// datagram, is not whether it arrived).
fn send_args(
    link: &mut Link,
    socket: &UdpSocket,
    to: SocketAddr,
    addr: &str,
    args: Vec<OscType>,
) -> bool {
    let msg = OscPacket::Message(OscMessage {
        addr: addr.to_owned(),
        args,
    });
    match encoder::encode(&msg) {
        Ok(bytes) => match link.send(socket, to, &bytes) {
            Ok(()) => true,
            Err(e) => {
                log::warn!("[osc] send {addr} to {to} failed: {e}");
                false
            }
        },
        Err(e) => {
            log::warn!("[osc] encode {addr} failed: {e:?}");
            false
        }
    }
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

/// Test fixtures shared by the listener's tests.
#[cfg(test)]
pub(crate) mod test_ports {
    use std::net::UdpSocket;

    /// A renderer on 127.0.0.1 over datagrams only: its UDP socket, and the
    /// same port number held over TCP without listening, so Studio's stream
    /// attempt to it is refused rather than reaching another test's
    /// listener. Kept alive for as long as the renderer is needed.
    ///
    /// A port free over both protocols is looked for three ways in turn,
    /// as `stream_link_tests::FakeEngine` does: Windows reserves ranges of
    /// ports per protocol inside the range it hands out. So: the port TCP
    /// picks, the port UDP picks, and one drawn below that range.
    pub(crate) fn datagram_renderer() -> (UdpSocket, socket2::Socket) {
        let tcp_socket = || {
            socket2::Socket::new(
                socket2::Domain::IPV4,
                socket2::Type::STREAM,
                Some(socket2::Protocol::TCP),
            )
            .unwrap()
        };
        let at = |port: u16| std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let seed = std::process::id()
            ^ std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos());
        for attempt in 0..96u32 {
            let tcp = tcp_socket();
            let pair = match attempt % 3 {
                0 => tcp
                    .bind(&at(0).into())
                    .ok()
                    .and_then(|()| tcp.local_addr().ok()?.as_socket())
                    .and_then(|addr| UdpSocket::bind(addr).ok()),
                1 => {
                    let udp = UdpSocket::bind(at(0)).unwrap();
                    let addr = udp.local_addr().unwrap();
                    tcp.bind(&addr.into()).ok().map(|()| udp)
                }
                _ => {
                    let drawn = seed.wrapping_add(attempt.wrapping_mul(7919)) % 25_000;
                    let addr = at(20_000 + drawn as u16);
                    UdpSocket::bind(addr)
                        .ok()
                        .filter(|_| tcp.bind(&addr.into()).is_ok())
                }
            };
            if let Some(udp) = pair {
                return (udp, tcp);
            }
        }
        panic!("no port free over both UDP and TCP");
    }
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
        let (renderer, _tcp) = super::test_ports::datagram_renderer();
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

    #[test]
    fn listener_shutdown_flushes_final_commands_and_releases_its_port() {
        for _ in 0..4 {
            let (renderer, _tcp) = super::test_ports::datagram_renderer();
            renderer
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let live = Arc::new(Mutex::new(Live::new(
                crate::model::app_state::AppState::new(Vec::new()),
            )));
            let (port, tx, mut worker) = spawn_listener(
                live.clone(),
                Arc::new(|| {}),
                OscStats::new(),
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

    /// Local, then a renderer on another machine, then local again, in one
    /// session: the socket follows, on the same port. Bound to loopback for
    /// good, it never heard the remote renderer's telemetry.
    #[test]
    fn the_listener_follows_its_target_between_local_and_remote() {
        use std::net::{IpAddr, Ipv4Addr};
        let local: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        let remote: SocketAddr = "192.0.2.7:9000".parse().unwrap();
        let mut socket = UdpSocket::bind((listen_address(Some(local)), 0)).unwrap();
        let port = socket.local_addr().unwrap().port();
        let bound = |socket: &UdpSocket| socket.local_addr().unwrap();

        // Same kind of target: the socket is left alone.
        assert_eq!(
            rebind_for_target(&mut socket, local, port, READ_TIMEOUT),
            port
        );
        assert_eq!(
            bound(&socket),
            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port)
        );

        assert_eq!(
            rebind_for_target(&mut socket, remote, port, READ_TIMEOUT),
            port
        );
        assert_eq!(
            bound(&socket),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port)
        );
        assert_eq!(socket.read_timeout().unwrap(), Some(READ_TIMEOUT));

        assert_eq!(
            rebind_for_target(&mut socket, local, port, READ_TIMEOUT),
            port
        );
        assert_eq!(
            bound(&socket),
            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port)
        );
    }

    /// The same through the running listener: a Reconnect to a remote target
    /// opens the port to every interface, one back to a local renderer
    /// closes it again and registers there. Seen from outside through
    /// `127.0.0.2`, which a socket on `0.0.0.0` holds and one on `127.0.0.1`
    /// does not.
    ///
    /// Not on macOS, where only 127.0.0.1 is configured, nor on Windows,
    /// where a socket on one address and a socket on every address share a
    /// port, so the probe binds either way. The test above checks the
    /// address the socket is bound to, on every platform.
    #[cfg(not(any(target_os = "macos", windows)))]
    #[test]
    fn a_reconnect_reopens_the_socket_for_the_new_target() {
        let (renderer, _tcp) = super::test_ports::datagram_renderer();
        renderer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let local = renderer.local_addr().unwrap();
        let live = Arc::new(Mutex::new(Live::new(
            crate::model::app_state::AppState::new(Vec::new()),
        )));
        let stats = OscStats::new();
        let (port, tx, mut worker) = spawn_listener(
            live,
            Arc::new(|| {}),
            stats.clone(),
            ListenerConfig {
                listen_port: 0,
                register: Some(local),
                metering: false,
                playout_sync: true,
            },
        )
        .unwrap();
        let hears_the_network = || UdpSocket::bind(("127.0.0.2", port)).is_err();
        let settles = |open: bool| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while hears_the_network() != open {
                assert!(Instant::now() < deadline, "the listener never moved");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        assert!(!hears_the_network(), "a local renderer: loopback only");

        tx.send(Control::Reconnect {
            request: 1,
            target: "192.0.2.7:9000".parse().unwrap(),
        })
        .unwrap();
        settles(true);

        // Drain what the first registration sent, then come back.
        let mut buffer = [0; 2048];
        renderer
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        while renderer.recv_from(&mut buffer).is_ok() {}
        renderer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        tx.send(Control::Reconnect {
            request: 2,
            target: local,
        })
        .unwrap();
        settles(false);
        let (_, from) = renderer.recv_from(&mut buffer).expect("registered again");
        assert_eq!(from.port(), port, "from the same port as before");
        assert_eq!(stats.listen_port.load(Ordering::Relaxed), u64::from(port));
        worker.shutdown();
    }

    /// An upload that finishes after a newer choice does not select its
    /// file, and a choice made while one selects lands after it.
    #[test]
    fn a_stale_upload_never_selects_over_a_newer_choice() {
        let link = Arc::new(UploadLink::default());
        let older = link.ticket(Setting::Hrir);
        let newer = link.choose(Setting::Hrir, |ticket| ticket);
        assert!(!link.select_if_latest(older, || panic!("stale selection")));
        let order = Arc::new(Mutex::new(Vec::new()));
        let (entered, go) = (mpsc::channel(), mpsc::channel::<()>());
        let worker = {
            let (link, order) = (link.clone(), order.clone());
            let (entered, go) = (entered.0, go.1);
            std::thread::spawn(move || {
                link.select_if_latest(newer, || {
                    entered.send(()).unwrap();
                    go.recv().unwrap();
                    order.lock().unwrap().push("upload");
                })
            })
        };
        entered.1.recv().unwrap();
        let chooser = {
            let (link, order) = (link.clone(), order.clone());
            std::thread::spawn(move || {
                link.choose(Setting::Hrir, |_| order.lock().unwrap().push("choice"))
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        go.0.send(()).unwrap();
        assert!(worker.join().unwrap());
        chooser.join().unwrap();
        assert_eq!(*order.lock().unwrap(), ["upload", "choice"]);
    }

    /// A choice supersedes only the choices for its own setting: clearing
    /// speaker 1's filter leaves speaker 0's upload to select its file. And
    /// it ends a transfer under way for that setting (an engine that
    /// activates a file on its `end` must not get it), not another's.
    #[test]
    fn a_choice_supersedes_its_own_setting_only() {
        let link = UploadLink::default();
        let speaker0 = link.ticket(Setting::CorrectionFilter(0));
        let transfer = link.begin_as(speaker0).unwrap();
        link.choose(Setting::CorrectionFilter(1), |_| ());
        link.choose(Setting::Hrir, |_| ());
        assert!(link.steady(transfer), "another setting's transfer goes on");
        assert!(link.select_if_latest(speaker0, || ()));

        let sofa = link.ticket(Setting::Hrir);
        let transfer = link.begin_as(sofa).unwrap();
        link.choose(Setting::Hrir, |_| ());
        assert_eq!(
            link.settled(transfer, 1, Duration::from_millis(10)),
            UploadFate::Superseded
        );
        assert!(!link.select_if_latest(sofa, || panic!("chosen over")));

        // A download reserved, chosen over before it arrives: it never
        // becomes an upload. Not chosen over: it does.
        let download = link.reserve(Setting::Hrir);
        link.choose(Setting::Hrir, |_| ());
        assert_eq!(link.renew(download), None);
        let download = link.reserve(Setting::Hrir);
        let upload = link.renew(download).expect("still the last choice");
        assert!(link.begin_as(upload).is_some());

        // An upload under way, then a download chosen that arrives on a
        // path the engine reads: made effective, it ends that transfer.
        let older = link.ticket(Setting::Hrir);
        let transfer = link.begin_as(older).unwrap();
        let download = link.reserve(Setting::Hrir);
        assert!(link.enact(download, || ()));
        assert_eq!(
            link.settled(transfer, 1, Duration::from_millis(10)),
            UploadFate::Superseded
        );
        assert!(!link.select_if_latest(older, || panic!("chosen over")));
    }

    /// Forget while the engine is held offline (no stream to revoke): what
    /// was queued before Forget, metering included, never reaches it in the
    /// clear; what follows does, once the holds are lifted in queue order.
    #[test]
    fn controls_queued_before_forget_are_not_sent_in_the_clear() {
        // The TCP port held too, not listening: Studio's stream attempt is
        // refused, never taken by a parallel test's listener.
        let (renderer, _tcp) = super::test_ports::datagram_renderer();
        let local = renderer.local_addr().unwrap();
        let stats = OscStats::new();
        // Paired once, its pairing gone: held, offline.
        stats.remote.hold(local);
        let live = Arc::new(Mutex::new(Live::new(
            crate::model::app_state::AppState::new(Vec::new()),
        )));
        let (_, tx, mut worker) = spawn_listener(
            live.clone(),
            Arc::new(|| {}),
            stats.clone(),
            ListenerConfig {
                listen_port: 0,
                register: Some(local),
                metering: false,
                playout_sync: true,
            },
        )
        .unwrap();
        let send = |address: &str| Control::Send {
            address: address.into(),
            args: Vec::new(),
        };
        tx.send(send("/before/forget")).unwrap();
        tx.send(Control::SetMetering { enabled: true }).unwrap();
        // As if the stream Forget closes had been connected and ready: it
        // is not, once Forget has closed it.
        stats.registered.store(true, Ordering::Relaxed);
        live.lock().unwrap().app.osc_snapshot_ready = true;
        tx.send(Control::Forgotten {
            release: vec![local],
        })
        .unwrap();
        tx.send(send("/after/forget")).unwrap();
        renderer
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut heard: Vec<Vec<u8>> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut buf = [0; 4096];
        while Instant::now() < deadline {
            if let Ok((n, _)) = renderer.recv_from(&mut buf) {
                heard.push(buf[..n].to_vec());
            }
            let has = |needle: &[u8]| {
                heard
                    .iter()
                    .any(|p| p.windows(needle.len()).any(|w| w == needle))
            };
            if has(b"/after/forget") {
                break;
            }
        }
        // Read while the listener runs: its shutdown clears `registered`
        // itself.
        let registered = stats.registered.load(Ordering::Relaxed);
        let snapshot_ready = live.lock().unwrap().app.osc_snapshot_ready;
        worker.shutdown();
        let has = |needle: &[u8]| {
            heard
                .iter()
                .any(|p| p.windows(needle.len()).any(|w| w == needle))
        };
        assert!(has(b"/after/forget"), "what follows Forget reaches it");
        assert!(!has(b"/before/forget"), "nothing queued before Forget");
        assert!(!stats.remote.secure_only(local));
        assert!(!registered, "no longer connected");
        assert!(!snapshot_ready, "its state is asked for again");
    }

    /// A legacy HRTF transfer superseded after its `begin` sends nothing
    /// more to the renderer: none of its chunks, no `end`, and no abort.
    /// 0.7.0 through early revision 12 have one ownerless upload slot,
    /// which another Studio's transfer may hold by then (a client cannot
    /// tell those from later revision-12 builds): any `end` from this one
    /// would discard that transfer (or, from the old code, activate this
    /// one's stale file).
    #[test]
    fn a_superseded_legacy_transfer_sends_nothing_more() {
        use crate::osc_contract::{
            CONTROL_BINAURAL_HRTF_UPLOAD_BEGIN as BEGIN,
            CONTROL_BINAURAL_HRTF_UPLOAD_CHUNK as CHUNK, CONTROL_BINAURAL_HRTF_UPLOAD_END as END,
        };
        let (renderer, _tcp) = super::test_ports::datagram_renderer();
        renderer
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let local = renderer.local_addr().unwrap();
        let stats = OscStats::new();
        let (_, tx, mut worker) = spawn_listener(
            Arc::new(Mutex::new(Live::new(
                crate::model::app_state::AppState::new(Vec::new()),
            ))),
            Arc::new(|| {}),
            stats.clone(),
            ListenerConfig {
                listen_port: 0,
                register: Some(local),
                metering: false,
                playout_sync: true,
            },
        )
        .unwrap();
        let ticket = stats.upload_link.ticket(Setting::Hrir);
        let transfer = stats.upload_link.begin_as(ticket).unwrap();
        let upload = |first: bool, address: &str, args: Vec<OscType>| Control::SendUpload {
            transfer,
            first,
            address: address.into(),
            args,
            bytes: 0,
        };
        tx.send(upload(
            true,
            BEGIN,
            vec![OscType::String("a.sofa".into()), OscType::Int(8)],
        ))
        .unwrap();
        let mut buf = [0; 4096];
        let mut next = |within: Duration| {
            let deadline = Instant::now() + within;
            while Instant::now() < deadline {
                let Ok((n, _)) = renderer.recv_from(&mut buf) else {
                    continue;
                };
                if let Ok((_, rosc::OscPacket::Message(m))) = rosc::decoder::decode_udp(&buf[..n]) {
                    if m.addr
                        .starts_with("/omniphony/control/binaural/hrtf_upload")
                    {
                        return Some(m);
                    }
                }
            }
            None
        };
        assert_eq!(
            next(Duration::from_secs(3)).map(|m| m.addr),
            Some(BEGIN.to_string())
        );
        // A built-in source chosen while it is under way; the rest of it was
        // already queued.
        stats.upload_link.choose(Setting::Hrir, |_| ());
        tx.send(upload(
            false,
            CHUNK,
            vec![OscType::Int(0), OscType::Blob(vec![0; 8])],
        ))
        .unwrap();
        tx.send(upload(false, END, vec![OscType::Int(1)])).unwrap();
        let after = next(Duration::from_millis(600));
        worker.shutdown();
        assert!(after.is_none(), "sent after it was superseded: {after:?}");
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

    /// A renderer on this machine: the listener is not on the network at all.
    #[test]
    fn the_listener_binds_loopback_for_a_local_renderer() {
        use std::net::{IpAddr, Ipv4Addr};
        let local: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        let remote: SocketAddr = "192.168.1.20:9000".parse().unwrap();
        assert_eq!(listen_address(Some(local)), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(
            listen_address(Some(remote)),
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        );
        assert_eq!(listen_address(None), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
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
        let mut handle = |m: &OscMessage, live: &mut Live| {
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

    #[test]
    fn a_maximum_size_backend_file_put_leaves_the_listener_socket() {
        let (renderer, _tcp) = super::test_ports::datagram_renderer();
        renderer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let live = Arc::new(Mutex::new(Live::new(
            crate::model::app_state::AppState::new(Vec::new()),
        )));
        let (_, tx, mut worker) = spawn_listener(
            live,
            Arc::new(|| {}),
            OscStats::new(),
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
            if let Ok((_, OscPacket::Message(message))) = decoder::decode_udp(&buf[..len])
                && message.addr == crate::osc_contract::CONTROL_BACKEND_FILE_PUT
            {
                sent = Some(message);
                break;
            }
        }
        let sent = sent.expect("the put reaches the renderer");
        assert_eq!(sent.args.get(3), Some(&OscType::String(content)));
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
        /// Without `stream`: the TCP side of the port, held and not
        /// listening, so a stream attempt is refused.
        _reserved: Option<socket2::Socket>,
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
                let (udp, reserved) = super::test_ports::datagram_renderer();
                return Self {
                    udp: timed(udp),
                    tcp: None,
                    _reserved: Some(reserved),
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
                            _reserved: None,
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

    /// A link the engine reads slowly, with the control channel kept full
    /// (an upload): the listener still takes its turns at what it receives,
    /// rather than sending until the channel is empty (it never is), which
    /// left the engine's acknowledgements unread until its heartbeat timed
    /// out (review remark 60).
    #[test]
    fn a_slow_link_with_a_full_channel_still_hears_the_engine() {
        let engine = FakeEngine::new(true);
        let (stats, tx, mut worker) = start(&engine);
        let mut stream = engine.accept(Duration::from_secs(5)).unwrap();
        for _ in 0..3 {
            read_message(&mut stream).expect("the session opens");
        }
        send_message(
            &mut stream,
            crate::osc_contract::HEARTBEAT_ACK,
            vec![OscType::Int(7), OscType::Int(0)],
        );
        wait_for("registered", || stats.registered.load(Ordering::Relaxed));

        // More than the socket buffers hold, all queued at once.
        const MESSAGES: usize = 400;
        const CHATTER: usize = 50;
        let blob = vec![0u8; 128 * 1024];
        for _ in 0..MESSAGES {
            tx.send(Control::Send {
                address: "/test/bulk".into(),
                args: vec![OscType::Blob(blob.clone())],
            })
            .unwrap();
        }
        // The engine reads slowly, and says something early on.
        let mut writer = stream.try_clone().unwrap();
        let heard_before = stats.packets.load(Ordering::Relaxed);
        let mut read = 0;
        let mut heard_at = None;
        while read < MESSAGES {
            let Some(message) = read_message(&mut stream) else {
                break;
            };
            if message.addr != "/test/bulk" {
                continue;
            }
            read += 1;
            // A burst of state, then the acknowledgement behind it: all of
            // it is taken while the transfer goes on, not one per turn.
            if read == 8 {
                for _ in 0..CHATTER {
                    send_message(&mut writer, "/test/chatter", vec![]);
                }
                send_message(
                    &mut writer,
                    crate::osc_contract::HEARTBEAT_ACK,
                    vec![OscType::Int(8), OscType::Int(0)],
                );
            }
            if heard_at.is_none()
                && stats.packets.load(Ordering::Relaxed) > heard_before + CHATTER as u64
            {
                heard_at = Some(read);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(read, MESSAGES, "everything is sent");
        let heard_at = heard_at.expect("the engine is heard during the transfer");
        assert!(
            heard_at < MESSAGES / 2,
            "heard after {heard_at} of {MESSAGES} messages"
        );
        worker.shutdown();
    }

    /// Closing while a slowed link still has messages queued: they all go
    /// before the link is closed, the last one (a stop of the test signal)
    /// included, as before the turns were bounded (review remark 62).
    #[test]
    fn closing_sends_what_is_still_queued() {
        let engine = FakeEngine::new(true);
        let (stats, tx, mut worker) = start(&engine);
        let mut stream = engine.accept(Duration::from_secs(5)).unwrap();
        for _ in 0..3 {
            read_message(&mut stream).expect("the session opens");
        }
        send_message(
            &mut stream,
            crate::osc_contract::HEARTBEAT_ACK,
            vec![OscType::Int(7), OscType::Int(0)],
        );
        wait_for("registered", || stats.registered.load(Ordering::Relaxed));

        const MESSAGES: usize = 200;
        let blob = vec![0u8; 128 * 1024];
        for _ in 0..MESSAGES {
            tx.send(Control::Send {
                address: "/test/bulk".into(),
                args: vec![OscType::Blob(blob.clone())],
            })
            .unwrap();
        }
        tx.send(Control::Send {
            address: "/test/last".into(),
            args: vec![],
        })
        .unwrap();
        // The engine reads nothing for a while: the listener's turns end
        // with messages left, then it is told to close.
        std::thread::sleep(Duration::from_millis(300));
        let closing = std::thread::spawn(move || worker.shutdown());
        let mut bulk = 0;
        let mut last = false;
        while let Some(message) = read_message(&mut stream) {
            match message.addr.as_str() {
                "/test/bulk" => bulk += 1,
                "/test/last" => {
                    last = true;
                    break;
                }
                _ => {}
            }
        }
        closing.join().unwrap();
        assert_eq!(bulk, MESSAGES, "what came before");
        assert!(last, "the last message goes before the link is closed");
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
