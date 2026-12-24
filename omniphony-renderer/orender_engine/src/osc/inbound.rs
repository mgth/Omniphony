//! Where the listener's packets come from (#680): datagrams on the OSC/UDP
//! socket, and packets on loopback TCP connections with OSC 1.0 stream
//! framing, on the same port number.
//!
//! One thread receives the datagrams, one accepts connections, and each
//! connection has a reader and a writer (see [`super::peer`]). Every packet
//! goes down one channel to the listener thread, which dispatches them all,
//! one at a time and in arrival order: the dispatch code and its state stay
//! single-threaded, as they were with one socket, and the packets of one
//! connection are handled in the order they were sent, which is what makes
//! `/omniphony/sync` a barrier.

use std::io::{Read, Write};
use std::net::{SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use super::RX_DATAGRAM_MAX;
use super::client_registry::OscClientRegistry;
use super::peer::{Peer, StreamPeer};
use super::remote_auth::{self, Credential, RemoteAuth};
use super::tls;
use rosc::{OscMessage, OscPacket, OscType};
use runtime_control::osc_contract;
use runtime_control::osc_contract::stream::{MAX_PACKET as STREAM_PACKET_MAX, read_frame};
use runtime_control::remote_policy::Role;

/// Packets waiting for the listener thread. Datagrams beyond it are dropped,
/// as the kernel would drop them; a stream reader waits instead, which slows
/// only that connection.
const INBOUND_QUEUE: usize = 1024;

/// The most one stream connection may hold in [`INBOUND_QUEUE`], in bytes,
/// before its reader waits for the listener to dispatch some (one packet,
/// however large, always goes). Without it one connection uploading to slow
/// storage could fill the queue with hundreds of MB of chunks, and every
/// client's heartbeat and control would wait behind them; with it, TCP
/// slows that client down instead, and the others wait at most for this
/// much of it.
pub(crate) const STREAM_BACKLOG: usize = 4 << 20;

/// How often the receive and accept threads look at the stop flag.
const POLL: Duration = Duration::from_millis(50);

/// What the listener is fed, in order.
pub(crate) enum Inbound {
    /// One packet, and who sent it. `credit`, for a stream connection, is
    /// its share of [`STREAM_BACKLOG`], given back when the packet is
    /// dropped: once dispatched.
    Packet {
        bytes: Vec<u8>,
        from: Peer,
        credit: Option<Credit>,
    },
    /// A stream connection ended. Queued by its reader after the last packet
    /// it read, so the listener learns of it once it has dispatched them
    /// all, and never before.
    Closed(Peer),
}

/// The threads feeding the listener. Dropping it does not stop them: the
/// listener's stop flag does, then [`Self::join`].
pub(crate) struct Feeds {
    udp: Option<JoinHandle<()>>,
    tcp: Option<JoinHandle<()>>,
    remote: Option<JoinHandle<()>>,
    /// The datagram socket, held here as well as by its receiver, so it is
    /// released after the stream listener whichever thread ends first.
    udp_socket: Arc<UdpSocket>,
}

impl Feeds {
    /// Wait for the feeds to end, then release the datagram port, in that
    /// order: a successor polls the datagram port (`bind_rx_socket`) and binds
    /// the stream port once, right after it got it. The receiver may well end
    /// before the acceptor wakes from its poll; the port must not.
    pub(crate) fn join(mut self) {
        #[cfg(test)]
        let port = self.udp_socket.local_addr().map_or(0, |a| a.port());
        if let Some(handle) = self.tcp.take() {
            let _ = handle.join();
            // The acceptor owned the stream listener: closed now.
            #[cfg(test)]
            releases::record(port, releases::Release::Stream);
        }
        if let Some(handle) = self.remote.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.udp.take() {
            let _ = handle.join();
        }
        // The last holder of the datagram socket, or the port is not free
        // yet: the record says which.
        match Arc::try_unwrap(self.udp_socket) {
            Ok(socket) => {
                drop(socket);
                #[cfg(test)]
                releases::record(port, releases::Release::Datagram);
            }
            Err(_shared) => {
                #[cfg(test)]
                releases::record(port, releases::Release::DatagramStillShared);
            }
        }
    }
}

/// What [`Feeds::join`] released, and in which order, per port: tests read
/// it to see the order itself rather than infer it from binds.
#[cfg(test)]
pub(crate) mod releases {
    use std::sync::Mutex;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Release {
        Stream,
        Datagram,
        /// The datagram socket had another holder: not released by `join`.
        DatagramStillShared,
    }

    static LOG: Mutex<Vec<(u16, Release)>> = Mutex::new(Vec::new());

    pub(crate) fn record(port: u16, release: Release) {
        LOG.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((port, release));
    }

    /// What was released for `port`, in order, and forget it.
    pub(crate) fn take(port: u16) -> Vec<Release> {
        let mut log = LOG.lock().unwrap_or_else(|e| e.into_inner());
        let mine = log
            .iter()
            .filter(|(p, _)| *p == port)
            .map(|(_, r)| *r)
            .collect();
        log.retain(|(p, _)| *p != port);
        mine
    }
}

/// Start feeding the listener from `udp` and, when it could be bound, from
/// `tcp`. Both threads end when `stop` is set.
pub(crate) fn spawn_feeds(
    udp: Arc<UdpSocket>,
    tcp: Option<TcpListener>,
    remote: Option<RemoteListener>,
    clients: Arc<OscClientRegistry>,
    stop: Arc<AtomicBool>,
) -> std::io::Result<(Feeds, Receiver<Inbound>)> {
    let (tx, rx) = sync_channel(INBOUND_QUEUE);
    let udp_socket = Arc::clone(&udp);
    let udp = {
        let tx = tx.clone();
        let stop = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("osc-udp-rx".into())
            .spawn(move || receive_datagrams(&udp, tx, stop))?
    };
    let remote = match remote {
        Some(remote) => {
            let (tx, clients, stop) = (tx.clone(), Arc::clone(&clients), Arc::clone(&stop));
            Some(
                std::thread::Builder::new()
                    .name("osc-tls-accept".into())
                    .spawn(move || accept_remote(remote, tx, clients, stop))?,
            )
        }
        None => None,
    };
    let tcp = match tcp {
        Some(listener) => Some(
            std::thread::Builder::new()
                .name("osc-tcp-accept".into())
                .spawn(move || accept_streams(listener, tx, clients, stop))?,
        ),
        None => None,
    };
    Ok((
        Feeds {
            udp: Some(udp),
            tcp,
            remote,
            udp_socket,
        },
        rx,
    ))
}

fn receive_datagrams(socket: &UdpSocket, tx: SyncSender<Inbound>, stop: Arc<AtomicBool>) {
    let _ = socket.set_read_timeout(Some(POLL));
    // Large enough for any UDP datagram, allocated once: a truncated control
    // message (a backend file, a layout) would fail to decode and be lost.
    let mut buf = vec![0u8; RX_DATAGRAM_MAX];
    let mut dropped = 0u64;
    while !stop.load(Ordering::Relaxed) {
        match socket.recv_from(&mut buf) {
            Ok((len, src)) => {
                let packet = Inbound::Packet {
                    bytes: buf[..len].to_vec(),
                    from: Peer::Udp(src),
                    credit: None,
                };
                match tx.try_send(packet) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        dropped += 1;
                        if dropped.is_power_of_two() {
                            log::warn!("OSC: listener busy, {dropped} datagram(s) dropped");
                        }
                    }
                    Err(TrySendError::Disconnected(_)) => return,
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => {
                log::debug!("OSC recv error: {e}");
                // A failing socket returns at once: do not spin on it.
                std::thread::sleep(POLL);
            }
        }
    }
}

fn accept_streams(
    listener: TcpListener,
    tx: SyncSender<Inbound>,
    clients: Arc<OscClientRegistry>,
    stop: Arc<AtomicBool>,
) {
    if let Err(e) = listener.set_nonblocking(true) {
        log::warn!("OSC stream listener unusable ({e}); stream clients refused");
        return;
    }
    let mut open: Vec<Weak<StreamPeer>> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, addr)) => match start_stream(stream, addr, tx.clone(), &clients) {
                Ok(peer) => {
                    open.retain(|p| p.strong_count() > 0);
                    open.push(Arc::downgrade(&peer));
                }
                Err(e) => log::warn!("OSC: could not start stream client {addr}: {e}"),
            },
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(POLL),
            Err(e) => {
                log::debug!("OSC stream accept error: {e}");
                std::thread::sleep(POLL);
            }
        }
    }
    // Leaving the port (standby, shutdown): the connections go with it, and
    // their clients reconnect to whoever takes the port next.
    for peer in open.iter().filter_map(Weak::upgrade) {
        peer.close();
    }
}

/// A new connection: its writer, its reader, and nothing in the registry
/// until it registers, like a datagram client.
fn start_stream(
    stream: TcpStream,
    addr: SocketAddr,
    tx: SyncSender<Inbound>,
    clients: &Arc<OscClientRegistry>,
) -> std::io::Result<Arc<StreamPeer>> {
    stream.set_nonblocking(false)?;
    // Packets are written whole, one at a time: no point waiting to coalesce.
    stream.set_nodelay(true)?;
    let peer = StreamPeer::new(stream.try_clone()?, addr);
    let writer_stream = stream.try_clone()?;
    {
        let peer = Arc::clone(&peer);
        std::thread::Builder::new()
            .name(format!("osc-tcp-tx-{}", peer.id()))
            .spawn(move || peer.run_writer(writer_stream))?;
    }
    {
        let peer = Arc::clone(&peer);
        let clients = Arc::clone(clients);
        std::thread::Builder::new()
            .name(format!("osc-tcp-rx-{}", peer.id()))
            .spawn(move || read_stream(stream, peer, tx, clients))?;
    }
    log::info!("OSC stream client connected: tcp#{} {addr}", peer.id());
    Ok(peer)
}

fn read_stream(
    mut stream: impl Read,
    peer: Arc<StreamPeer>,
    tx: SyncSender<Inbound>,
    clients: Arc<OscClientRegistry>,
) {
    let backlog = Arc::new(Backlog::default());
    let mut first = true;
    loop {
        match read_frame(&mut stream, STREAM_PACKET_MAX) {
            Ok(Some(bytes)) => {
                // A relay says, before anything else, whose session the
                // connection carries; it is never dispatched, and said
                // later it changes nothing.
                if is_relay_session(&bytes) {
                    if std::mem::take(&mut first) && peer.role() == Role::Local {
                        match relay_session(&bytes) {
                            Some((role, name)) if peer.relay_as(role) => {
                                relayed_sessions_add(&peer);
                                // Said before anything is dispatched: the
                                // relay forwards nothing until it reads it.
                                let ok = rosc::encoder::encode(&OscPacket::Message(OscMessage {
                                    addr: osc_contract::RELAY_SESSION_OK.to_string(),
                                    args: vec![
                                        OscType::String(role.as_str().to_string()),
                                        OscType::Long(peer.id() as i64),
                                        OscType::Long(engine_instance()),
                                    ],
                                }));
                                if !ok.is_ok_and(|ok| peer.send_reliable(&ok).is_ok()) {
                                    break;
                                }
                                log::info!(
                                    "OSC stream client tcp#{}: relays '{name}' as {}",
                                    peer.id(),
                                    role.as_str()
                                );
                                continue;
                            }
                            // A relay whose client's role is not known
                            // must not go on as a local client.
                            _ => {
                                log::warn!(
                                    "OSC stream client tcp#{}: a relayed session with no \
                                     remote role; closed",
                                    peer.id()
                                );
                                break;
                            }
                        }
                    }
                    log::debug!(
                        "OSC stream client tcp#{}: {} ignored (not its first packet)",
                        peer.id(),
                        osc_contract::RELAY_SESSION
                    );
                    continue;
                }
                // A relay whose client was revoked, on a connection of its
                // own: what the session sent and is still queued is
                // dropped, as for a revoked client of this engine's own
                // listener. Nothing else is taken on that connection.
                if is_address(&bytes, osc_contract::RELAY_SESSION_REVOKED) {
                    if std::mem::take(&mut first) && peer.role() == Role::Local {
                        revoke_relayed_session(&bytes, &peer);
                    } else {
                        log::debug!(
                            "OSC stream client tcp#{}: {} ignored (not the first packet of a \
                             local connection)",
                            peer.id(),
                            osc_contract::RELAY_SESSION_REVOKED
                        );
                        continue;
                    }
                    break;
                }
                first = false;
                let Some(credit) = backlog.take(bytes.len(), || peer.is_closed()) else {
                    break;
                };
                let packet = Inbound::Packet {
                    bytes,
                    from: Peer::Tcp(Arc::clone(&peer)),
                    credit: Some(credit),
                };
                if tx.send(packet).is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => {
                if !peer.is_closed() {
                    log::info!("OSC stream client tcp#{}: {e}", peer.id());
                }
                break;
            }
        }
    }
    peer.close();
    clients.remove(&Peer::Tcp(Arc::clone(&peer)));
    log::info!("OSC stream client disconnected: tcp#{}", peer.id());
    // Last: what the connection holds in the listener (an upload) goes once
    // the listener has dispatched everything queued above. No listener left
    // to tell is no state left to drop.
    let _ = tx.send(Inbound::Closed(Peer::Tcp(peer)));
}

/// Whether `packet` is a [`osc_contract::RELAY_SESSION`] message. Read off
/// the bytes ([`is_address`]), so the reader decodes nothing else.
fn is_relay_session(packet: &[u8]) -> bool {
    is_address(packet, osc_contract::RELAY_SESSION)
}

/// A number random to this process, named with each relayed session's: a
/// revocation of a session another engine numbered (one that held the
/// port before, whose numbers this process may reuse) is not this one's.
pub(crate) fn engine_instance() -> i64 {
    static INSTANCE: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *INSTANCE.get_or_init(|| {
        use aws_lc_rs::rand::{SecureRandom, SystemRandom};
        let mut bytes = [0u8; 8];
        // Without the system's randomness, the time: still another
        // process's number in practice.
        if SystemRandom::new().fill(&mut bytes).is_err() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as u64);
            bytes = (now ^ u64::from(std::process::id())).to_le_bytes();
        }
        i64::from_le_bytes(bytes)
    })
}

/// The relayed sessions this engine holds, by connection: what
/// `osc_contract::RELAY_SESSION_REVOKED` names. Entries go with their
/// connection.
static RELAYED_SESSIONS: Mutex<Vec<Weak<StreamPeer>>> = Mutex::new(Vec::new());

fn relayed_sessions_add(peer: &Arc<StreamPeer>) {
    let mut sessions = RELAYED_SESSIONS.lock().unwrap();
    sessions.retain(|session| session.strong_count() > 0);
    sessions.push(Arc::downgrade(peer));
}

/// End the relayed session `packet` (`RELAY_SESSION_REVOKED [session h,
/// instance h]`) names, as a revoked client's: [`StreamPeer::revoke`] drops
/// what it queued. Only a relayed session of this engine's: a number that
/// names a connection of another kind, or none, or another engine's
/// instance, changes nothing.
fn revoke_relayed_session(packet: &[u8], from: &StreamPeer) {
    let session = match super::decode::decode_datagram(packet) {
        Ok((_, OscPacket::Message(message))) => match message.args.as_slice() {
            [OscType::Long(session), OscType::Long(instance)] if *instance == engine_instance() => {
                u64::try_from(*session).ok()
            }
            _ => None,
        },
        _ => None,
    };
    let found = session.and_then(|session| {
        RELAYED_SESSIONS
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .find(|peer| peer.id() == session)
    });
    match found {
        Some(peer) => {
            log::info!(
                "OSC stream client tcp#{}: revoked by its relay (tcp#{})",
                peer.id(),
                from.id()
            );
            peer.revoke();
        }
        None => log::debug!(
            "OSC stream client tcp#{}: {} names no relayed session ({session:?})",
            from.id(),
            osc_contract::RELAY_SESSION_REVOKED
        ),
    }
}

/// Whether `packet` is a message to `addr`: the address, then its NUL.
fn is_address(packet: &[u8], addr: &str) -> bool {
    let addr = addr.as_bytes();
    packet.starts_with(addr) && packet.get(addr.len()) == Some(&0)
}

/// The remote role and the client's name a relay's first packet declares;
/// `None` when it names no remote role (`local` included) or no name.
fn relay_session(packet: &[u8]) -> Option<(Role, String)> {
    let Ok((_, OscPacket::Message(message))) = super::decode::decode_datagram(packet) else {
        return None;
    };
    match message.args.as_slice() {
        [OscType::String(role), OscType::String(name)] if !name.trim().is_empty() => {
            Some((Role::parse_remote(role)?, name.trim().to_string()))
        }
        _ => None,
    }
}

/// What one stream connection has queued for the listener and not yet seen
/// dispatched, in bytes.
#[derive(Default)]
pub(crate) struct Backlog {
    held: Mutex<usize>,
    freed: Condvar,
}

impl Backlog {
    /// Room for `bytes` more: waits while the connection holds
    /// [`STREAM_BACKLOG`] already (one packet always fits), and gives up
    /// once `closed` says the connection went.
    fn take(self: &Arc<Self>, bytes: usize, closed: impl Fn() -> bool) -> Option<Credit> {
        let mut held = self.held.lock().unwrap();
        while *held > 0 && *held + bytes > STREAM_BACKLOG {
            if closed() {
                return None;
            }
            held = self.freed.wait_timeout(held, POLL).unwrap().0;
        }
        *held += bytes;
        Some(Credit {
            backlog: Arc::clone(self),
            bytes,
        })
    }
}

/// A packet's share of its connection's [`Backlog`], given back on drop.
pub(crate) struct Credit {
    backlog: Arc<Backlog>,
    bytes: usize,
}

impl Drop for Credit {
    fn drop(&mut self) {
        let mut held = self.backlog.held.lock().unwrap();
        *held -= self.bytes;
        self.backlog.freed.notify_all();
    }
}

// ── The authenticated listener (docs/remote-control.md, part B) ───────────

/// A connection has this long for each step of its TLS handshake, then to
/// say who it is.
pub(super) const AUTH_PATIENCE: Duration = Duration::from_secs(10);
/// The first packet of a connection: an address and a token or a code.
const AUTH_PACKET_MAX: usize = 1024;
/// Connections that have not said who they are yet. More are refused: an
/// unknown machine must not hold threads.
const MAX_UNAUTHENTICATED: usize = 16;

/// What a client on the engine's machine needs to pair another one: the
/// clients' registry, and what the new client must be told out of band.
#[derive(Clone)]
pub(crate) struct PairingDesk {
    pub(crate) auth: Arc<RemoteAuth>,
    /// The engine's certificate fingerprint, `<digest>:<hex>` (`sha384`
    /// today), which the new client pins.
    pub(crate) fingerprint: String,
    pub(crate) port: u16,
    /// The connections admitted so far, by client name: revoking a client
    /// ends the ones it has open.
    sessions: Sessions,
}

type Sessions = Arc<std::sync::Mutex<Vec<(Credential, Weak<StreamPeer>)>>>;

/// End every open connection whose credential its client no longer holds
/// (revoked, or paired again under its name). The session list is locked
/// before the registry, here and wherever a connection joins it, so a
/// connection is either in the list when a change sweeps it, or checked
/// against the changed registry when it joins.
fn sweep(sessions: &std::sync::Mutex<Vec<(Credential, Weak<StreamPeer>)>>, auth: &RemoteAuth) {
    let mut sessions = sessions.lock().unwrap();
    sessions.retain(|(credential, peer)| match peer.upgrade() {
        Some(peer) if !auth.is_current(credential) => {
            log::info!(
                "remote control: a connection of '{}' ended, its pairing changed",
                credential.name
            );
            peer.revoke();
            false
        }
        Some(_) => true,
        None => false,
    });
}

impl PairingDesk {
    /// Forget `name` and its pending code, and end its connections.
    /// `Ok(false)`: no such client and no code for it. An error (the registry could not be
    /// written) changes nothing and can be tried again.
    pub(crate) fn revoke(&self, name: &str) -> Result<bool, String> {
        let known = self.auth.revoke(name)?;
        sweep(&self.sessions, &self.auth);
        Ok(known)
    }
}

/// The authenticated listener, bound and ready to accept.
pub(crate) struct RemoteListener {
    listener: TcpListener,
    tls: Arc<rustls::ServerConfig>,
    desk: PairingDesk,
}

impl RemoteListener {
    /// Bind `addr` with the engine's identity, made in `config_dir` the first
    /// time. An engine that cannot (no config directory, port taken, an
    /// identity that is another account's) runs without the listener, and
    /// says why: on the log, and as the `Err` here, which a pairing request
    /// is answered with.
    pub(crate) fn open(
        addr: SocketAddrV4,
        config_dir: Option<&std::path::Path>,
    ) -> Result<Self, String> {
        let opened = (|| {
            let dir = config_dir.ok_or("the engine has no config directory")?;
            let identity = remote_auth::load_or_create_identity(dir)?;
            let tls = tls::server_config(&identity)?;
            let listener = TcpListener::bind(addr).map_err(|e| format!("bind {addr}: {e}"))?;
            let port = listener.local_addr().map_or(addr.port(), |a| a.port());
            Ok::<_, String>(Self {
                listener,
                tls,
                desk: PairingDesk {
                    auth: Arc::new(RemoteAuth::open(dir)),
                    fingerprint: identity.fingerprint,
                    port,
                    sessions: Sessions::default(),
                },
            })
        })();
        match opened {
            Ok(remote) => {
                log::info!(
                    "remote control: authenticated listener on {}:{} (TLS, paired clients only; certificate {})",
                    addr.ip(),
                    remote.desk.port,
                    remote.desk.fingerprint
                );
                Ok(remote)
            }
            Err(error) => {
                log::error!("remote control: no authenticated listener: {error}");
                Err(error)
            }
        }
    }

    pub(crate) fn desk(&self) -> PairingDesk {
        self.desk.clone()
    }
}

fn accept_remote(
    remote: RemoteListener,
    tx: SyncSender<Inbound>,
    clients: Arc<OscClientRegistry>,
    stop: Arc<AtomicBool>,
) {
    if let Err(e) = remote.listener.set_nonblocking(true) {
        log::warn!("remote control: listener unusable ({e})");
        return;
    }
    let pending = Arc::new(AtomicUsize::new(0));
    let open = Arc::clone(&remote.desk.sessions);
    while !stop.load(Ordering::Relaxed) {
        match remote.listener.accept() {
            Ok((stream, addr)) => {
                if pending.fetch_add(1, Ordering::SeqCst) >= MAX_UNAUTHENTICATED {
                    pending.fetch_sub(1, Ordering::SeqCst);
                    log::debug!(
                        "remote control: {addr} refused, too many unauthenticated connections"
                    );
                    continue;
                }
                let (tls, auth) = (Arc::clone(&remote.tls), Arc::clone(&remote.desk.auth));
                let (tx, clients) = (tx.clone(), Arc::clone(&clients));
                let (pending_in, open) = (Arc::clone(&pending), Arc::clone(&open));
                let spawned =
                    std::thread::Builder::new()
                        .name("osc-tls-rx".into())
                        .spawn(move || {
                            let admitted = admit(&stream, addr, &tls, &auth, &open);
                            pending_in.fetch_sub(1, Ordering::SeqCst);
                            match admitted {
                                Ok((reader, writer, role, credential)) => serve_remote(
                                    stream, addr, reader, writer, role, credential, tx, clients,
                                    &auth, &open,
                                ),
                                Err(reason) => {
                                    log::info!("remote control: {addr} not admitted: {reason}");
                                    let _ = stream.shutdown(std::net::Shutdown::Both);
                                }
                            }
                        });
                if let Err(e) = spawned {
                    pending.fetch_sub(1, Ordering::SeqCst);
                    log::warn!("remote control: could not start a connection thread: {e}");
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(POLL),
            Err(e) => {
                log::debug!("remote control: accept error: {e}");
                std::thread::sleep(POLL);
            }
        }
    }
    for (_, peer) in open.lock().unwrap().drain(..) {
        if let Some(peer) = peer.upgrade() {
            peer.close();
        }
    }
}

fn write_packet(out: &mut impl Write, addr: &str, args: Vec<OscType>) -> std::io::Result<()> {
    let packet = rosc::encoder::encode(&OscPacket::Message(OscMessage {
        addr: addr.to_string(),
        args,
    }))
    .map_err(std::io::Error::other)?;
    out.write_all(&osc_contract::stream::frame(&packet)?)
}

/// The TLS handshake, then the one packet that says who the client is: its
/// token, or a pairing code it exchanges for one. Everything here runs under
/// [`AUTH_PATIENCE`]; a client that is not let in is told so in a word.
fn admit(
    stream: &TcpStream,
    addr: SocketAddr,
    tls: &Arc<rustls::ServerConfig>,
    auth: &RemoteAuth,
    sessions: &std::sync::Mutex<Vec<(Credential, Weak<StreamPeer>)>>,
) -> Result<(tls::TlsReader, tls::TlsWriter, Role, Credential), String> {
    stream.set_nonblocking(false).map_err(|e| e.to_string())?;
    stream.set_nodelay(true).map_err(|e| e.to_string())?;
    let (mut reader, mut writer) =
        tls::accept(tls, stream, AUTH_PATIENCE).map_err(|e| format!("TLS handshake: {e}"))?;
    let first = read_frame(&mut reader, AUTH_PACKET_MAX)
        .map_err(|e| format!("first packet: {e}"))?
        .ok_or("closed before saying who it is")?;
    let message = match super::decode::decode_datagram(&first) {
        Ok((_, OscPacket::Message(message))) => message,
        _ => return Err("first packet is not an OSC message".into()),
    };
    let secret = match message.args.first() {
        Some(OscType::String(secret)) => secret.as_str(),
        _ => "",
    };
    let admitted = match message.addr.as_str() {
        osc_contract::AUTH => auth.authenticate_credential(secret, addr.ip()),
        osc_contract::PAIR => {
            auth.pair_credential(secret, addr.ip())
                .map(|(token, role, credential)| {
                    // The client this name named before is gone: so are its
                    // connections, whatever this one does next.
                    sweep(sessions, auth);
                    let _ = write_packet(
                        &mut writer,
                        osc_contract::PAIR_TOKEN,
                        vec![OscType::String(token)],
                    );
                    log::info!(
                        "remote control: paired '{}' ({}) from {addr}",
                        credential.name,
                        role.as_str()
                    );
                    (role, credential)
                })
        }
        other => return Err(format!("first packet is {other}, not an authentication")),
    };
    match admitted {
        Ok((role, credential)) => {
            write_packet(
                &mut writer,
                osc_contract::AUTH_OK,
                vec![
                    OscType::String(role.as_str().to_string()),
                    OscType::String(credential.name.clone()),
                ],
            )
            .map_err(|e| e.to_string())?;
            // Authenticated: a quiet connection is no longer a failed one.
            // On every handle: the halves hold duplicates of `stream`, and a
            // duplicate keeps its own timeouts on Windows.
            stream.set_read_timeout(None).map_err(|e| e.to_string())?;
            stream.set_write_timeout(None).map_err(|e| e.to_string())?;
            reader.set_timeouts(None, None).map_err(|e| e.to_string())?;
            writer.set_write_timeout(None).map_err(|e| e.to_string())?;
            Ok((reader, writer, role, credential))
        }
        Err(refusal) => {
            let _ = write_packet(
                &mut writer,
                osc_contract::AUTH_REFUSED,
                vec![OscType::String(refusal.as_str().to_string())],
            );
            Err(refusal.as_str().to_string())
        }
    }
}

/// An admitted client: from here on a stream client like any other, with
/// the role it was paired as. Runs the reader on the calling thread.
#[allow(clippy::too_many_arguments)]
fn serve_remote(
    stream: TcpStream,
    addr: SocketAddr,
    reader: tls::TlsReader,
    writer: tls::TlsWriter,
    role: Role,
    credential: Credential,
    tx: SyncSender<Inbound>,
    clients: Arc<OscClientRegistry>,
    auth: &RemoteAuth,
    open: &std::sync::Mutex<Vec<(Credential, Weak<StreamPeer>)>>,
) {
    let name = credential.name.clone();
    let name = name.as_str();
    let peer = StreamPeer::with_role(stream, addr, role);
    {
        // Joined under the session lock, then checked: a revocation or a
        // re-pairing that came after the token was checked either finds
        // this connection in the list, or is seen here.
        let mut open = open.lock().unwrap();
        open.retain(|(_, p)| p.strong_count() > 0);
        if !auth.is_current(&credential) {
            drop(open);
            log::info!("remote control: '{name}' from {addr} was revoked while it connected");
            peer.revoke();
            return;
        }
        open.push((credential, Arc::downgrade(&peer)));
    }
    let spawned = {
        let peer = Arc::clone(&peer);
        std::thread::Builder::new()
            .name(format!("osc-tls-tx-{}", peer.id()))
            .spawn(move || peer.run_writer(writer))
    };
    if let Err(e) = spawned {
        log::warn!("remote control: could not start the writer of {addr}: {e}");
        peer.close();
        return;
    }
    log::info!(
        "remote control: '{name}' connected as {} (tcp#{} {addr})",
        role.as_str(),
        peer.id()
    );
    read_stream(reader, peer, tx, clients);
}

#[cfg(test)]
mod backlog_tests {
    use super::*;

    /// A stream connection holds no more than [`STREAM_BACKLOG`] of the
    /// listener's queue: its reader waits until dispatched packets give
    /// their share back, and gives up once the connection is closed.
    #[test]
    fn a_connection_holds_no_more_than_its_backlog() {
        let backlog = Arc::new(Backlog::default());
        let never = || false;
        // One packet always goes, however large.
        let big = backlog.take(2 * STREAM_BACKLOG, never).unwrap();
        drop(big);
        let half = STREAM_BACKLOG / 2;
        let first = backlog.take(half, never).unwrap();
        let second = backlog.take(half, never).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let waiting = {
            let backlog = Arc::clone(&backlog);
            std::thread::spawn(move || {
                let third = backlog.take(1, || false);
                tx.send(()).unwrap();
                third
            })
        };
        assert!(
            rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "full: the reader waits"
        );
        drop(first);
        rx.recv_timeout(Duration::from_secs(5))
            .expect("dispatched: it goes on");
        drop(waiting.join().unwrap().unwrap());
        // Full again, and closed while it waits: it gives up.
        let fourth = backlog.take(half, never).unwrap();
        assert!(backlog.take(half, || true).is_none());
        drop((second, fourth));
        assert_eq!(*backlog.held.lock().unwrap(), 0);
    }
}
