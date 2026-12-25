//! Who a client is, and how a packet reaches it (#680).
//!
//! A client talks to the engine either in datagrams on the OSC/UDP socket, or
//! over a loopback TCP connection carrying the same OSC packets with OSC 1.0
//! stream framing (each packet preceded by its size, a big-endian int32). See
//! `docs/control-transport.md`. Everything that answers a client or fans
//! state out to them goes through [`Peer::send`], whatever the transport.
//!
//! The framing itself is `osc_contract::stream`, shared with Studio.
//!
//! A stream client has a bounded queue and a writer thread of its own:
//! publishers only push onto the queue, so a slow reader never holds up the
//! listener, the telemetry thread or a state publication (which send while
//! holding the registry and publication locks). When the queue is full,
//! telemetry is dropped, as a datagram would be; state never is: the client
//! is disconnected instead, and gets a fresh snapshot when it reconnects.

use std::collections::VecDeque;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::io::{self, Write};

use runtime_control::osc_contract;
use runtime_control::remote_policy::Role;
use std::net::{Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// Bytes a stream client may have queued before it counts as too slow: a
/// few full snapshots (one is ~65 KB per part, a handful of parts).
pub(crate) const STREAM_QUEUE_MAX_BYTES: usize = 8 << 20;

/// Whether a packet may be lost when a stream client's queue is full.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Delivery {
    /// State and replies: never dropped. A client too slow for them is
    /// disconnected.
    Reliable,
    /// Telemetry (frames, meters, diag, timing, head pose, logs): dropped
    /// for a client too slow to take it, as a datagram is.
    Droppable,
}

/// Set once a sender of this process binds its reply socket to a loopback
/// address (`super::reply_socket`): until then no send asks where its
/// socket is bound.
pub(crate) static LOOPBACK_BOUND_SENDERS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether `socket` sends from a loopback address only.
fn bound_to_loopback(socket: &UdpSocket) -> bool {
    socket
        .local_addr()
        .is_ok_and(|local| local.ip().is_loopback())
}

/// The socket datagrams to another machine leave through when the engine's
/// own is bound to a loopback address: bound to any address, with the send
/// buffer the engine's has, made the first time one is needed, shared by
/// every engine of the process.
fn off_machine_socket() -> Option<&'static UdpSocket> {
    static SOCKET: std::sync::OnceLock<Option<UdpSocket>> = std::sync::OnceLock::new();
    SOCKET
        .get_or_init(|| {
            let socket = UdpSocket::bind("0.0.0.0:0")
                .inspect_err(|e| log::warn!("OSC: no socket to reach another machine from ({e})"))
                .ok()?;
            super::transport::ensure_send_buffer(&socket);
            Some(socket)
        })
        .as_ref()
}

/// A client: the address of a datagram client, or a stream connection.
#[derive(Clone)]
pub(crate) enum Peer {
    Udp(SocketAddr),
    Tcp(Arc<StreamPeer>),
}

impl Peer {
    /// The loopback address the client sends from, when it is one (IPv4).
    pub(crate) fn loopback_v4(&self) -> Option<std::net::Ipv4Addr> {
        let addr = match self {
            Self::Udp(addr) => *addr,
            Self::Tcp(peer) => peer.addr,
        };
        match addr {
            SocketAddr::V4(v4) if v4.ip().is_loopback() => Some(*v4.ip()),
            _ => None,
        }
    }

    /// Send one OSC packet (unframed: the stream framing is added here).
    pub(crate) fn send(&self, socket: &UdpSocket, bytes: &[u8]) -> io::Result<()> {
        self.send_with(socket, bytes, Delivery::Reliable)
    }

    pub(crate) fn send_with(
        &self,
        socket: &UdpSocket,
        bytes: &[u8],
        delivery: Delivery,
    ) -> io::Result<()> {
        match self {
            // A socket bound to a loopback address (`osc_bind: 127.0.0.2`,
            // so its local clients hear the engine from there) cannot reach
            // another machine: a monitoring target there (`osc_host`) is
            // sent to from any address instead. Decided by the destination,
            // not by a failed send (a stack may drop such a datagram without
            // an error), and only looked at at all once a sender of this
            // process is bound so: the common path pays nothing.
            Self::Udp(addr)
                if !addr.ip().is_loopback()
                    && LOOPBACK_BOUND_SENDERS.load(Ordering::Relaxed)
                    && bound_to_loopback(socket) =>
            {
                off_machine_socket()
                    .ok_or_else(|| io::Error::other("no socket to reach another machine from"))?
                    .send_to(bytes, addr)
                    .map(|_| ())
            }
            Self::Udp(addr) => socket.send_to(bytes, addr).map(|_| ()),
            Self::Tcp(peer) => peer.push(bytes, delivery),
        }
    }

    /// Who the client is to `runtime_control::remote_policy`: what gates
    /// its controls, and absolute paths in the backend-file controls. A
    /// datagram from this machine and a client of the loopback stream
    /// listener are local, unless the connection carries a relayed session
    /// (`osc_contract::RELAY_SESSION`), which holds it to its client's role;
    /// a datagram from another machine has no identity, and is an operator;
    /// a client of the authenticated listener is what it was paired as.
    pub(crate) fn role(&self) -> Role {
        match self {
            Self::Udp(addr) if addr.ip().is_loopback() => Role::Local,
            Self::Udp(_) => Role::Operator,
            Self::Tcp(peer) => peer.role(),
        }
    }

    /// A stream client whose connection has ended: it is forgotten.
    pub(crate) fn is_closed(&self) -> bool {
        match self {
            Self::Udp(_) => false,
            Self::Tcp(peer) => peer.is_closed(),
        }
    }

    /// A stream client whose credential was revoked or replaced: nothing it
    /// sent is acted on any more, queued or not.
    pub(crate) fn is_revoked(&self) -> bool {
        match self {
            Self::Udp(_) => false,
            Self::Tcp(peer) => peer.is_revoked(),
        }
    }

    /// A stream client's liveness is its connection, not a heartbeat.
    pub(crate) fn is_stream(&self) -> bool {
        matches!(self, Self::Tcp(_))
    }

    /// Gain-table payload per chunk for this client: datagram-sized, or a
    /// few large packets on a stream (#680, step 3).
    pub(crate) fn gaintable_chunk_bytes(&self) -> usize {
        if self.is_stream() {
            runtime_control::osc::GAINTABLE_STREAM_CHUNK_BYTES
        } else {
            runtime_control::osc::GAINTABLE_CHUNK_BYTES
        }
    }
}

impl From<SocketAddr> for Peer {
    fn from(addr: SocketAddr) -> Self {
        Self::Udp(addr)
    }
}

impl PartialEq for Peer {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Udp(a), Self::Udp(b)) => a == b,
            (Self::Tcp(a), Self::Tcp(b)) => a.id == b.id,
            _ => false,
        }
    }
}

impl Eq for Peer {}

impl Hash for Peer {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Self::Udp(addr) => {
                0u8.hash(state);
                addr.hash(state);
            }
            Self::Tcp(peer) => {
                1u8.hash(state);
                peer.id.hash(state);
            }
        }
    }
}

impl fmt::Display for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Udp(addr) => write!(f, "{addr}"),
            Self::Tcp(peer) => write!(f, "tcp#{} {}", peer.id, peer.addr),
        }
    }
}

impl fmt::Debug for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

static NEXT_STREAM_ID: AtomicU64 = AtomicU64::new(1);

/// One stream connection's sending side: the framed packets waiting for its
/// writer thread.
pub(crate) struct StreamPeer {
    id: u64,
    addr: SocketAddr,
    /// A handle on the connection, to shut it down from any thread (which
    /// also wakes the reader blocked on it).
    stream: TcpStream,
    /// Who the client is: local on the loopback listener, the role it was
    /// paired with on the authenticated one. Lowered at most once, by a
    /// relay's first packet, before anything the connection sent is
    /// dispatched ([`Self::relay_as`]).
    role: std::sync::atomic::AtomicU8,
    /// Its credential was revoked or replaced: what it sent and is still
    /// queued is not to be acted on. A connection that merely ended keeps
    /// its last packets.
    revoked: std::sync::atomic::AtomicBool,
    /// What [`Self::revoke`] runs, once, before the connection closes: a
    /// relay passes the revocation on to the engine it relays to
    /// ([`Self::on_revoke`]).
    revoke_hook: Mutex<Option<RevokeHook>>,
    /// What [`Self::close`] runs, once: a relay shuts its connection to the
    /// engine, which a thread blocked writing there would otherwise wait on.
    close_hook: Mutex<Option<RevokeHook>>,
    queue: Mutex<Outbox>,
    ready: Condvar,
}

/// See [`StreamPeer::on_revoke`] and [`StreamPeer::on_close`].
pub(crate) type RevokeHook = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Outbox {
    frames: VecDeque<Vec<u8>>,
    bytes: usize,
    closed: bool,
    /// Telemetry packets dropped for a full queue since the last report.
    dropped: u64,
}

impl StreamPeer {
    /// Wrap an accepted connection. `stream` is a clone kept for shutdown;
    /// the reader and the writer own their own.
    pub(crate) fn new(stream: TcpStream, addr: SocketAddr) -> Arc<Self> {
        Self::with_role(stream, addr, Role::Local)
    }

    /// [`Self::new`] for a client of the authenticated listener, as `role`.
    pub(crate) fn with_role(stream: TcpStream, addr: SocketAddr, role: Role) -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_STREAM_ID.fetch_add(1, Ordering::Relaxed),
            addr,
            stream,
            role: std::sync::atomic::AtomicU8::new(role_code(role)),
            revoked: std::sync::atomic::AtomicBool::new(false),
            revoke_hook: Mutex::new(None),
            close_hook: Mutex::new(None),
            queue: Mutex::new(Outbox::default()),
            ready: Condvar::new(),
        })
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// Who the client is now (see [`Peer::role`]).
    pub(crate) fn role(&self) -> Role {
        role_from_code(self.role.load(Ordering::SeqCst))
    }

    /// Hold this connection to `role` from now on: it carries a remote
    /// client's session for a relay (`osc_contract::RELAY_SESSION`). Only a
    /// local connection may, and only to a role a remote client can have:
    /// the rights it ends with are never more than it had. `false`, and
    /// nothing changed, otherwise.
    pub(crate) fn relay_as(&self, role: Role) -> bool {
        role != Role::Local
            && self
                .role
                .compare_exchange(
                    role_code(Role::Local),
                    role_code(role),
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok()
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.queue.lock().unwrap().closed
    }

    /// Whether [`Self::revoke`] ended it.
    pub(crate) fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::SeqCst)
    }

    /// End the connection because its client no longer holds the credential
    /// it was let in with: [`Peer::is_revoked`] from here on. The hook
    /// ([`Self::on_revoke`]) runs first, on this thread, so what it passes on
    /// is done when this returns.
    pub(crate) fn revoke(&self) {
        self.revoked.store(true, Ordering::SeqCst);
        self.run_revoke_hook();
        self.close();
    }

    /// Have [`Self::revoke`] run `hook`, once. A revocation that came first
    /// runs it here at once.
    pub(crate) fn on_revoke(&self, hook: RevokeHook) {
        *self.revoke_hook.lock().unwrap() = Some(hook);
        if self.is_revoked() {
            self.run_revoke_hook();
        }
    }

    /// Have [`Self::close`] run `hook`, once. A connection closed already
    /// runs it here at once.
    pub(crate) fn on_close(&self, hook: RevokeHook) {
        *self.close_hook.lock().unwrap() = Some(hook);
        if self.is_closed() {
            self.run_close_hook();
        }
    }

    fn run_close_hook(&self) {
        let hook = self.close_hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Run the revoke hook if it is set and has not run: the lock is
    /// released first, so whichever thread takes it runs it alone.
    pub(crate) fn run_revoke_hook(&self) {
        let hook = self.revoke_hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Queue one packet that is never dropped (see [`Delivery::Reliable`]).
    pub(crate) fn send_reliable(&self, packet: &[u8]) -> io::Result<()> {
        self.push(packet, Delivery::Reliable)
    }

    /// Queue one packet, framed. Never blocks on the connection.
    fn push(&self, packet: &[u8], delivery: Delivery) -> io::Result<()> {
        let frame = osc_contract::stream::frame(packet)?;
        let mut queue = self.queue.lock().unwrap();
        if queue.closed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if queue.bytes + frame.len() > STREAM_QUEUE_MAX_BYTES {
            match delivery {
                Delivery::Droppable => {
                    queue.dropped += 1;
                    return Ok(());
                }
                Delivery::Reliable => {
                    drop(queue);
                    log::warn!(
                        "OSC: stream client tcp#{} {} is not reading its state; disconnecting it",
                        self.id,
                        self.addr
                    );
                    self.close();
                    return Err(io::ErrorKind::WouldBlock.into());
                }
            }
        }
        queue.bytes += frame.len();
        queue.frames.push_back(frame);
        drop(queue);
        self.ready.notify_one();
        Ok(())
    }

    /// End the connection: nothing more is queued, the writer stops once
    /// woken, and the reader's next read fails.
    pub(crate) fn close(&self) {
        self.queue.lock().unwrap().closed = true;
        self.ready.notify_all();
        let _ = self.stream.shutdown(Shutdown::Both);
        self.run_close_hook();
    }

    /// The writer thread's loop: write queued frames in order until the
    /// connection closes or a write fails.
    pub(crate) fn run_writer(&self, mut out: impl Write) {
        loop {
            let (frame, dropped) = {
                let mut queue = self.queue.lock().unwrap();
                while queue.frames.is_empty() && !queue.closed {
                    queue = self.ready.wait(queue).unwrap();
                }
                if queue.closed {
                    return;
                }
                let frame = queue.frames.pop_front().expect("not empty");
                queue.bytes -= frame.len();
                (frame, std::mem::take(&mut queue.dropped))
            };
            if dropped > 0 {
                log::debug!(
                    "OSC: dropped {dropped} telemetry packet(s) for slow stream client tcp#{}",
                    self.id
                );
            }
            if let Err(e) = out.write_all(&frame) {
                log::debug!("OSC: stream client tcp#{} write failed: {e}", self.id);
                self.close();
                return;
            }
        }
    }
}

/// [`Role`] as kept in [`StreamPeer::role`].
fn role_code(role: Role) -> u8 {
    match role {
        Role::Viewer => 0,
        Role::Operator => 1,
        Role::Admin => 2,
        Role::Local => 3,
    }
}

/// The [`Role`] a [`role_code`] stands for. Only codes made by it are ever
/// stored; anything else reads as the least trusted role.
fn role_from_code(code: u8) -> Role {
    match code {
        3 => Role::Local,
        2 => Role::Admin,
        1 => Role::Operator,
        _ => Role::Viewer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// A relay lowers a local connection's role once, to a remote one;
    /// never raises it, never sets `local`, never moves it twice.
    #[test]
    fn a_relay_only_ever_lowers_a_local_connection_once() {
        for role in [Role::Viewer, Role::Operator, Role::Admin] {
            let (peer, _server, _client) = pair();
            assert_eq!(peer.role(), Role::Local);
            assert!(!peer.relay_as(Role::Local), "never to local");
            assert_eq!(peer.role(), Role::Local);
            assert!(peer.relay_as(role));
            assert_eq!(peer.role(), role);
            for again in [Role::Viewer, Role::Operator, Role::Admin, Role::Local] {
                assert!(!peer.relay_as(again), "{role:?} then {again:?}");
                assert_eq!(peer.role(), role);
            }
        }
        // A client of the authenticated listener is never relayed for.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, addr) = listener.accept().unwrap();
        let viewer = StreamPeer::with_role(server, addr, Role::Viewer);
        for role in [Role::Viewer, Role::Operator, Role::Admin] {
            assert!(!viewer.relay_as(role));
        }
        assert_eq!(viewer.role(), Role::Viewer);
        for role in [Role::Viewer, Role::Operator, Role::Admin, Role::Local] {
            assert_eq!(role_from_code(role_code(role)), role);
        }
        assert_eq!(role_from_code(200), Role::Viewer);
    }

    fn pair() -> (Arc<StreamPeer>, TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, addr) = listener.accept().unwrap();
        let peer = StreamPeer::new(server.try_clone().unwrap(), addr);
        (peer, server, client)
    }

    #[test]
    fn frames_round_trip_in_order() {
        let (peer, server, mut client) = pair();
        let writer = {
            let peer = Arc::clone(&peer);
            std::thread::spawn(move || peer.run_writer(server))
        };
        for packet in [&b"one"[..], b"", b"three!!"] {
            peer.push(packet, Delivery::Reliable).unwrap();
        }
        for want in [&b"one"[..], b"", b"three!!"] {
            assert_eq!(
                osc_contract::stream::read_frame(&mut client, 64)
                    .unwrap()
                    .as_deref(),
                Some(want)
            );
        }
        peer.close();
        writer.join().unwrap();
        assert!(peer.push(b"late", Delivery::Reliable).is_err());
    }

    /// No writer drains the queue, as with a client that stopped reading:
    /// telemetry is dropped, then the first state that does not fit closes
    /// the connection.
    #[test]
    fn a_full_queue_drops_telemetry_and_closes_on_state() {
        let (peer, _server, _client) = pair();
        let packet = vec![0u8; 64 << 10];
        let fit = STREAM_QUEUE_MAX_BYTES / (packet.len() + 4);
        for _ in 0..fit {
            peer.push(&packet, Delivery::Reliable).unwrap();
        }
        peer.push(&packet, Delivery::Droppable).unwrap();
        assert!(!peer.is_closed(), "telemetry is dropped, not fatal");
        assert!(peer.push(&packet, Delivery::Reliable).is_err());
        assert!(
            peer.is_closed(),
            "state that cannot be queued closes the client"
        );
    }
}
