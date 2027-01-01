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
pub mod gain_table;
pub(crate) mod issued;
mod link;
pub mod pairing_desk;
pub(crate) use link::LOST_PAIRING;
#[allow(dead_code)]
pub mod parser;
mod playout;
pub mod secure;
mod state_leaf;
pub mod state_sync;

use std::borrow::Cow;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rosc::{OscBundle, OscError, OscMessage, OscPacket, OscTime, OscType, decoder, encoder};

use crate::host::runtime::{StopToken, Worker};
use crate::model::engine_files::{BackendFileError, BackendFileFailure};
use crate::model::live::Live;
use dispatch::{Change, apply_event};
pub use issued::{ControlTx, Outbox, control_queue};
use issued::{Encoder, Queued, Sending};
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
/// control messages of the Tauri host's `OscControlMsg`.
#[derive(Debug, Clone)]
pub enum Control {
    /// One OSC message to the registered renderer, sent for the owner it was
    /// issued under (see [`issued`]), or not sent. Every `control_*` command of
    /// the host ends up here. The address is a constant of the contract, taken
    /// as it is, or one put together for an object or a family.
    Send {
        address: Cow<'static, str>,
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
        address: &'static str,
        args: Vec<OscType>,
        bytes: usize,
    },
    /// Point the client at another renderer: register there, request the
    /// snapshot, restate the metering choice.
    Reconnect { request: u64, target: SocketAddr },
    /// Toggle the meter streams (sent now and again after every register).
    SetMetering { enabled: bool },
    /// Follow the sound: show each block when it is heard (see `playout`).
    SetPlayoutSync { enabled: bool },
    /// A pairing was forgotten: lift the holds on `release`. Queued behind
    /// every control the user gave before Forget, so all of them meet the
    /// engine still held (offline, or its revoked stream: nothing goes in
    /// the clear), and only what follows Forget may reach it without
    /// authentication.
    Forgotten { release: Vec<SocketAddr> },
}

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
    let (tx, rx, shown) = {
        let model = live.lock().unwrap();
        let (tx, rx) = control_queue(&model);
        (tx, rx, model.said.shown())
    };
    let worker = Worker::spawn("osc-listener", move |stop| {
        Listener::new(socket, port, live, waker, stats, &cfg, rx, shown, stop).run();
    })?;
    Ok((port, tx, worker))
}

/// The listener thread: what it was given, and what it keeps from one turn of
/// its loop to the next.
struct Listener {
    control: Outbox,
    /// What the renderer there now is known to be.
    shown: Arc<issued::Shown>,
    stop: StopToken,
    stats: Arc<OscStats>,
    waker: Waker,
    live: SharedLive,
    socket: UdpSocket,
    /// The port of `socket`, the one registered with the renderer.
    port: u16,
    /// How long a receive waits, as `socket` was last told.
    read_timeout: Duration,
    /// The renderer to register with (`None`: listen only).
    register: Option<SocketAddr>,
    metering: bool,
    /// The way to the renderer: a stream when it is on this machine and
    /// serves one, datagrams otherwise (see `link`).
    link: Link,
    backoff: Backoff,
    next_tcp_probe: Instant,
    last_heartbeat: Instant,
    last_ack: Instant,
    last_snapshot_request: Instant,
    playout: Playout,
    last_repaint: Instant,
    /// A change applied to the model but not yet handed to the waker, because
    /// it landed inside the coalescing window. While one is waiting, the socket
    /// waits no longer than the window, so the last packet of a burst still gets
    /// its frame when nothing follows it.
    repaint_pending: bool,
    encoder: Encoder,
    /// The upload in progress and where its `begin` went: the transfer, the
    /// link (`Link::id`) and the renderer. See `UploadLink`.
    upload_on: Option<(u64, u64, SocketAddr)>,
    /// An authenticated stream was closed for its forgotten pairing: the
    /// controls queued until the next drain were queued under it (or right
    /// after Forget, before the listener saw it), and none of them is sent,
    /// in the clear or otherwise.
    drop_queued_sends: bool,
    /// Control messages left in the channel by the last turn's burst, and
    /// the turns since one was sent from.
    control_backlog: bool,
    turns_without_control: u32,
    /// Something not applied is shown: the state is to be asked for again.
    refetch: bool,
    /// A gain table is being received: only then is the model locked at the end
    /// of a turn, to see whether a chunk is to be asked for again.
    receiving_table: bool,
}

impl Listener {
    #[allow(clippy::too_many_arguments)]
    fn new(
        socket: UdpSocket,
        port: u16,
        live: SharedLive,
        waker: Waker,
        stats: Arc<OscStats>,
        cfg: &ListenerConfig,
        control: Outbox,
        shown: Arc<issued::Shown>,
        stop: StopToken,
    ) -> Self {
        let now = Instant::now();
        *stats.target.lock().unwrap() = cfg.register;
        let receiving_table = !live.lock().unwrap().gain_table_transfers.is_empty();
        Self {
            control,
            shown,
            stop,
            stats,
            waker,
            live,
            socket,
            port,
            read_timeout: READ_TIMEOUT,
            register: cfg.register,
            metering: cfg.metering,
            link: Link::Datagram,
            backoff: Backoff::default(),
            next_tcp_probe: now + TCP_PROBE_INTERVAL,
            last_heartbeat: now,
            last_ack: now,
            last_snapshot_request: now,
            playout: Playout::new(cfg.playout_sync),
            last_repaint: now - REPAINT_COALESCE,
            repaint_pending: false,
            encoder: Encoder::default(),
            upload_on: None,
            drop_queued_sends: false,
            control_backlog: false,
            turns_without_control: 0,
            refetch: false,
            receiving_table,
        }
    }

    fn run(mut self) {
        let mut buf = vec![0u8; RECV_BUF];
        if let Some(addr) = self.register {
            register_with(
                &mut self.link,
                &mut self.backoff,
                &self.stats.remote,
                &self.socket,
                addr,
                self.port,
                self.metering,
            );
        }

        loop {
            let stream_packet: Vec<u8>;
            let incoming = match self.link.receive(
                &self.socket,
                &mut buf,
                self.read_timeout,
                &mut self.backoff,
            ) {
                Ok(Received::Datagram(n, from)) => Some((&buf[..n], from)),
                Ok(Received::Packet(packet, from)) => {
                    stream_packet = packet;
                    Some((&stream_packet[..], from))
                }
                Ok(Received::Timeout) => None,
                Ok(closed @ (Received::StreamClosed | Received::Revoked)) => {
                    if matches!(closed, Received::Revoked) {
                        self.drop_queued_sends = true;
                        // Nor is an upload begun again after it.
                        self.stats.upload_link.revoke();
                    }
                    // The renderer went away, or the port was not an engine's:
                    // register again, which tries the stream again when allowed.
                    self.stats.registered.store(false, Ordering::Relaxed);
                    link_lost(&mut self.live.lock().unwrap());
                    self.repaint_pending = true;
                    if let Some(addr) = self.register {
                        register_with(
                            &mut self.link,
                            &mut self.backoff,
                            &self.stats.remote,
                            &self.socket,
                            addr,
                            self.port,
                            self.metering,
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
            let received = incoming.is_some_and(|(_, from)| accepts_sender(self.register, from));
            match incoming {
                // Replies use a separate ephemeral socket; reject other IPs
                // without starving control draining or shutdown below.
                Some((packet, from)) if accepts_sender(self.register, from) => {
                    let n = packet.len();
                    self.stats.packets.fetch_add(1, Ordering::Relaxed);
                    self.stats.last_packet_ms.store(
                        self.stats.start.elapsed().as_millis() as u64,
                        Ordering::Relaxed,
                    );
                    match decode_datagram(packet) {
                        Ok(packet) => {
                            let mut outcome = PacketOutcome::default();
                            {
                                let mut model = self.live.lock().unwrap();
                                handle_packet(
                                    &packet,
                                    &mut model,
                                    &self.stats,
                                    &mut outcome,
                                    &mut self.playout,
                                    Instant::now(),
                                );
                                if outcome.producer_changed {
                                    self.playout.reset();
                                }
                                model.playout_delay = self.playout.delay(Instant::now());
                                // Asked here, where the model is locked anyway:
                                // packets keep coming (meters, the heartbeat
                                // acks), so a lost reply is asked again soon.
                                outcome.refresh = model.refresh_due(Instant::now());
                                outcome.counted = model.state_sync.is_counted();
                                self.receiving_table = !model.gain_table_transfers.is_empty();
                            }
                            // A state update went missing: the snapshot again,
                            // and nothing else.
                            if outcome.refresh
                                && let Some(addr) = self.register
                            {
                                log::debug!(
                                    "[osc] state generation fell behind, asking for a refresh"
                                );
                                ask_for_state(
                                    &mut self.link,
                                    &self.socket,
                                    addr,
                                    self.port,
                                    self.metering,
                                    outcome.counted,
                                );
                            }
                            if outcome.reregister
                                && let Some(addr) = self.register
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
                                    &mut self.link,
                                    &mut self.backoff,
                                    &self.stats.remote,
                                    &self.socket,
                                    addr,
                                    self.port,
                                    self.metering,
                                );
                            }
                            if outcome.ack {
                                self.last_ack = Instant::now();
                            }
                            if outcome.change != Change::None {
                                self.repaint_pending = true;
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
            if self.playout.next_due_in(now) == Some(Duration::ZERO) {
                let mut outcome = PacketOutcome::default();
                {
                    let mut model = self.live.lock().unwrap();
                    self.playout.release_due(now, |m| {
                        handle_message(&m, &mut model, &self.stats, &mut outcome);
                    });
                    model.playout_delay = self.playout.delay(now);
                }
                if outcome.change != Change::None {
                    self.repaint_pending = true;
                }
            }

            if self.repaint_pending && self.last_repaint.elapsed() >= REPAINT_COALESCE {
                self.repaint_pending = false;
                self.last_repaint = Instant::now();
                (self.waker)();
            }
            let mut wanted = if self.repaint_pending {
                REPAINT_COALESCE
            } else {
                READ_TIMEOUT
            };
            // Wake for the held messages, not only for the next packet.
            if self.playout.next_due_in(Instant::now()).is_some() {
                wanted = wanted.min(PLAYOUT_TICK);
            }
            if self.control_backlog {
                wanted = wanted.min(CONTROL_YIELD);
            }
            if wanted != self.read_timeout {
                match self.socket.set_read_timeout(Some(wanted)) {
                    Ok(()) => self.read_timeout = wanted,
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
            let stopping = self.stop.cancelled();
            let send_now = !self.control_backlog
                || stopping
                || self.drop_queued_sends
                || !received
                || self.turns_without_control + 1 >= RECEIVE_FIRST;
            let mut next_control = if send_now {
                self.turns_without_control = 0;
                self.control_backlog = false;
                self.control.next()
            } else {
                self.turns_without_control += 1;
                None
            };
            while let Some(Queued {
                issued,
                control: msg,
            }) = next_control.take()
            {
                match msg {
                    Control::Reconnect { target, request } => {
                        let same_address = self.register == Some(target);
                        // What follows is for the engine now chosen.
                        self.drop_queued_sends = false;
                        // An upload does not go on across a registration.
                        self.upload_on = None;
                        self.register = Some(target);
                        *self.stats.target.lock().unwrap() = self.register;
                        self.stats.registered.store(false, Ordering::Relaxed);
                        // A goodbye from the old target says nothing of the new.
                        self.stats.goodbye.forget();
                        self.last_ack = Instant::now();
                        self.last_snapshot_request = Instant::now();
                        self.playout.reset();
                        {
                            let mut model = self.live.lock().unwrap();
                            let stops = std::mem::take(&mut model.test_stops);
                            apply_connection_reset(&mut model, request);
                            if same_address {
                                // A test it plays is still ours to stop.
                                model.test_stops = stops;
                            }
                        }
                        self.repaint_pending = true;
                        // Another renderer: its own stream, if it serves one.
                        self.link.close();
                        self.backoff.reset();
                        // And its own reach: a renderer on another machine
                        // cannot answer a socket bound to loopback.
                        self.port = rebind_for_target(
                            &mut self.socket,
                            target,
                            self.port,
                            self.read_timeout,
                        );
                        self.stats
                            .listen_port
                            .store(u64::from(self.port), Ordering::Relaxed);
                        register_with(
                            &mut self.link,
                            &mut self.backoff,
                            &self.stats.remote,
                            &self.socket,
                            target,
                            self.port,
                            self.metering,
                        );
                    }
                    Control::SetMetering { enabled } => {
                        self.metering = enabled;
                        if let Some(addr) = self.register.filter(|_| !self.drop_queued_sends) {
                            send_ints(
                                &mut self.link,
                                &self.socket,
                                addr,
                                "/omniphony/control/metering",
                                &[i32::from(enabled)],
                            );
                        }
                    }
                    Control::SetPlayoutSync { enabled } => self.playout.set_enabled(enabled),
                    Control::Forgotten { release } => {
                        forgotten(&self.stats, &release);
                        // What follows Forget was given after it: sent.
                        self.drop_queued_sends = false;
                        // Reached as the user now chose: register again, on
                        // whatever link its pairing (or none) gives it. Until
                        // that link acknowledges and sends its state, Studio is
                        // not connected: the stream that answered is gone.
                        self.upload_on = None;
                        if let Some(addr) = self.register {
                            self.stats.registered.store(false, Ordering::Relaxed);
                            {
                                let mut model = self.live.lock().unwrap();
                                link_lost(&mut model);
                                model.app.osc_snapshot_ready = false;
                            }
                            self.last_snapshot_request = Instant::now();
                            self.repaint_pending = true;
                            self.link.close();
                            self.backoff.reset();
                            register_with(
                                &mut self.link,
                                &mut self.backoff,
                                &self.stats.remote,
                                &self.socket,
                                addr,
                                self.port,
                                self.metering,
                            );
                        }
                    }
                    // The queue of a revoked stream (see `drop_queued_sends`).
                    Control::Send { .. } if self.drop_queued_sends => {}
                    Control::Send { address, args } => {
                        let now = self.shown.issued();
                        match (self.register, issued::route(issued, now, &address)) {
                            (Some(addr), Some(sending)) => {
                                send_control(
                                    &mut self.link,
                                    &self.socket,
                                    addr,
                                    &mut self.encoder,
                                    sending,
                                    &address,
                                    args,
                                );
                            }
                            (None, Some(_)) => {}
                            (_, None) => {
                                let mut model = self.live.lock().unwrap();
                                let ready = model.app.osc_snapshot_ready;
                                model.state_sync.refetch(ready);
                                model.test_stops.not_sent(&address, &args);
                                model.nothing_awaited();
                                if model.said.first_unsent() {
                                    model.push_log(
                                        "warn",
                                        "control",
                                        unsent(issued, now, &address),
                                    );
                                }
                                self.refetch = true;
                                self.repaint_pending = true;
                            }
                        }
                    }
                    Control::SendUpload {
                        transfer,
                        first,
                        address,
                        args,
                        bytes,
                    } => {
                        let on_stream = self.link.is_stream();
                        let mut refused_by_stream = false;
                        let now = self.shown.issued();
                        let sending = issued::route(issued, now, address);
                        let sent = match self
                            .register
                            .filter(|_| !self.drop_queued_sends)
                            .zip(sending)
                        {
                            // Nothing of a transfer another one has replaced.
                            Some((addr, sending))
                                if self.stats.upload_link.is_current(transfer) =>
                            {
                                let here = (transfer, self.link.id(), addr);
                                if first {
                                    self.upload_on = Some(here);
                                }
                                // Not on another link than its `begin`: the
                                // renderer would take it for another sender's.
                                let sent = self.upload_on == Some(here) && {
                                    let taken = send_control(
                                        &mut self.link,
                                        &self.socket,
                                        addr,
                                        &mut self.encoder,
                                        sending,
                                        address,
                                        args,
                                    );
                                    refused_by_stream = on_stream && !taken;
                                    taken
                                };
                                // A transfer with a message missing is over:
                                // the rest of it is not sent either.
                                if !sent {
                                    self.upload_on = None;
                                }
                                sent
                            }
                            _ => false,
                        };
                        self.stats.send_window.release(bytes);
                        self.stats.upload_link.handled(transfer, sent, on_stream);
                        // A stream that refused a message is closed, and stays
                        // the link until the next wait on it says so: go and
                        // wait, so the transfer begun again does not go to it.
                        if refused_by_stream {
                            break;
                        }
                    }
                }
                if turn.elapsed() >= CONTROL_TURN && !self.drop_queued_sends && !stopping {
                    self.control_backlog = true;
                    break;
                }
                next_control = self.control.next();
            }
            if self.control_backlog && self.read_timeout > CONTROL_YIELD {
                match self.socket.set_read_timeout(Some(CONTROL_YIELD)) {
                    Ok(()) => self.read_timeout = CONTROL_YIELD,
                    Err(e) => log::debug!("[osc] set_read_timeout({CONTROL_YIELD:?}): {e}"),
                }
            }
            // The queue as it was when the revoked stream closed is gone.
            self.drop_queued_sends = false;
            // Now rather than with the next packet, which may be seconds away.
            // Not while a snapshot is arriving: its end is a packet.
            if self.refetch
                && let Some(addr) = self.register
            {
                let (due, counted) = {
                    let mut model = self.live.lock().unwrap();
                    let due = model.state_sync.refetch_due() && model.refresh_due(Instant::now());
                    self.refetch = model.state_sync.refetch_due();
                    (due, model.state_sync.is_counted())
                };
                if due {
                    ask_for_state(
                        &mut self.link,
                        &self.socket,
                        addr,
                        self.port,
                        self.metering,
                        counted,
                    );
                }
            }

            self.stats
                .stream_link
                .store(self.link.is_stream(), Ordering::Relaxed);
            // Closing with messages left by a turn bounded before it knew: one
            // more turn sends them.
            if self.stop.cancelled() && !self.control_backlog {
                self.stats.registered.store(false, Ordering::Relaxed);
                self.stats.stream_link.store(false, Ordering::Relaxed);
                self.stats.send_window.close();
                self.stats.upload_link.close();
                self.link.close();
                return;
            }
            // The turn left to a closing listener only sends what is queued.
            if let Some(addr) = self.register.filter(|_| !self.stop.cancelled()) {
                let now = Instant::now();
                // On datagrams with a renderer on this machine: try the stream
                // again on a timer of its own. Nothing else would once the
                // session is up, since a healthy datagram session never needs to
                // register again.
                if !self.link.is_stream() && now >= self.next_tcp_probe {
                    self.next_tcp_probe = now + TCP_PROBE_INTERVAL;
                    if self
                        .link
                        .prepare(addr, &mut self.backoff, &self.stats.remote)
                    {
                        self.last_snapshot_request = now;
                        register_with(
                            &mut self.link,
                            &mut self.backoff,
                            &self.stats.remote,
                            &self.socket,
                            addr,
                            self.port,
                            self.metering,
                        );
                    }
                }
                // Until the renderer's state bundle has fully arrived, keep asking
                // for it (the host's `SNAPSHOT_REQUEST_INTERVAL`).
                if now.duration_since(self.last_snapshot_request) >= SNAPSHOT_REQUEST_INTERVAL
                    && !self.live.lock().unwrap().app.osc_snapshot_ready
                {
                    self.last_snapshot_request = now;
                    log::debug!(
                        "[osc] snapshot not ready yet, re-requesting the live state bundle"
                    );
                    register_with(
                        &mut self.link,
                        &mut self.backoff,
                        &self.stats.remote,
                        &self.socket,
                        addr,
                        self.port,
                        self.metering,
                    );
                }
                if now.duration_since(self.last_heartbeat) >= HEARTBEAT_INTERVAL {
                    self.last_heartbeat = now;
                    send_int(
                        &mut self.link,
                        &self.socket,
                        addr,
                        "/omniphony/heartbeat",
                        i32::from(self.port),
                    );
                    if self.stats.registered.load(Ordering::Relaxed)
                        && now.duration_since(self.last_ack) >= HEARTBEAT_TIMEOUT
                    {
                        log::warn!("[osc] heartbeat timeout, re-registering");
                        self.stats.registered.store(false, Ordering::Relaxed);
                        link_lost(&mut self.live.lock().unwrap());
                        self.repaint_pending = true;
                        // A stream that stopped answering is dead too.
                        self.link.close();
                        register_with(
                            &mut self.link,
                            &mut self.backoff,
                            &self.stats.remote,
                            &self.socket,
                            addr,
                            self.port,
                            self.metering,
                        );
                    }
                }
                // Recover lost gain-table chunks (remote renderer case).
                let stalled = if self.receiving_table {
                    let transfers = &mut self.live.lock().unwrap().gain_table_transfers;
                    let stalled = transfers.check_nack(now);
                    self.receiving_table = !transfers.is_empty();
                    stalled
                } else {
                    Vec::new()
                };
                for (version, missing) in stalled {
                    log::debug!(
                        "[osc] gaintable {version}: re-requesting {} chunks",
                        missing.len()
                    );
                    for args in gain_table::gaintable_nack_messages(version, &missing) {
                        send_args(
                            &mut self.link,
                            &self.socket,
                            addr,
                            "/omniphony/control/debug/speaker_gaintable/nack",
                            args,
                        );
                    }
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

/// The renderer stopped answering, or does not know this client: what is there
/// next may be another one. If it has to say again what it is before commands
/// are sent to it (`Said::link_lost`), its state is asked for until it has. And
/// what was given since the loss, which is noticed late, went nowhere.
fn link_lost(model: &mut Live) {
    if model.said.link_lost() {
        model.app.osc_snapshot_ready = false;
        model.distrust();
        model.test_stops.link_lost(Instant::now());
    }
}

/// What the log says of a command that is not sent.
fn unsent(issued: issued::Issued, now: issued::Issued, address: &str) -> String {
    let reason = match (issued, now) {
        (issued::Issued::Unknown, _) => "the renderer has not said yet what it is",
        // The same one may well come back.
        (_, issued::Issued::Unknown) => "the link to the renderer was lost",
        _ => "it was given for the renderer that was there before",
    };
    format!("{address} not sent: {reason}; its own settings are shown when they arrive")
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
    fresh.said = model.said.of_next_renderer();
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
                .map(|file| BackendFileError {
                    backend: file.backend,
                    key: file.key,
                    failure: BackendFileFailure::ConnectionChanged,
                })
        });
    fresh.overlay_prefs = model.overlay_prefs.take();
    fresh.interests = std::mem::take(&mut model.interests);
    fresh.diagnostics = std::mem::take(&mut model.diagnostics);
    fresh.diagnostics.restart();
    fresh.resampling = std::mem::take(&mut model.resampling);
    fresh.resampling.restart();
    fresh.resample_wanted = model.resample_wanted;
    fresh.gain_table_transfers = std::mem::take(&mut model.gain_table_transfers);
    fresh.log = std::mem::take(&mut model.log);
    if let Some(step) = model.profile_step.take() {
        let message = step.given_up("another renderer answers, or the same one started again");
        fresh.push_log("warn", "studio", message);
    }
    fresh.snapshot_epoch = model.snapshot_epoch.wrapping_add(1);
    fresh.layout_context_generation = model.layout_context_generation.wrapping_add(1);
    fresh.announced_profile = model.announced_profile.take();
    fresh.profile_changes = model.profile_changes;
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
    /// The state generation fell behind, or an edit shown was not applied:
    /// ask for the snapshot.
    refresh: bool,
    /// The engine counts its state, so it knows a refresh.
    counted: bool,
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
        link_lost(live);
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
            link_lost(live);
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

/// Ask for the whole state again. `counted`: the engine counts its state, and
/// so knows a refresh; an older one sends its state on a registration only.
fn ask_for_state(
    link: &mut Link,
    socket: &UdpSocket,
    to: SocketAddr,
    listen_port: u16,
    metering: bool,
    counted: bool,
) {
    if counted {
        send_int(
            link,
            socket,
            to,
            crate::osc_contract::CONTROL_STATE_REFRESH,
            i32::from(listen_port),
        );
    } else {
        send_register(link, socket, to, listen_port, metering);
    }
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

/// Send one command as `sending` says, and say whether the link took it, as
/// [`send_args`] does for the listener's own requests.
fn send_control(
    link: &mut Link,
    socket: &UdpSocket,
    to: SocketAddr,
    encoder: &mut Encoder,
    sending: Sending,
    address: &str,
    args: Vec<OscType>,
) -> bool {
    let bytes = encoder.encode_message(sending, address, args);
    match link.send(socket, to, bytes) {
        Ok(()) => true,
        Err(e) => {
            log::warn!("[osc] send {address} to {to} failed: {e}");
            false
        }
    }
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

#[cfg(test)]
mod connection_tests;
#[cfg(test)]
mod guarded_tests;
#[cfg(test)]
mod issued_tests;
#[cfg(test)]
mod listener_tests;
#[cfg(test)]
mod nesting_tests;
#[cfg(test)]
mod send_size_tests;
#[cfg(test)]
mod state_leaf_tests;
#[cfg(test)]
mod stream_link_tests;
#[cfg(test)]
pub(crate) mod test_ports;
