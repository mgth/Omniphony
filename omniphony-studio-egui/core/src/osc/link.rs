//! How the listener reaches its renderer (#680, step 2): datagrams on the
//! listener's UDP socket, as always, or the engine's stream transport, a
//! loopback TCP connection on the renderer's control port number carrying the
//! same OSC packets with OSC 1.0 stream framing (`osc_contract::stream`,
//! `docs/control-transport.md`).
//!
//! A renderer on this machine is tried over TCP first, every time the
//! listener (re)registers; a refused connection (an engine before contract
//! revision 2, or one that could not bind the port) falls back to datagrams at
//! once. A remote renderer is reached by datagrams, unless this Studio is
//! paired with it (`secure`, `docs/remote-control.md`): then it is reached
//! over its authenticated listener, the same stream inside TLS, and by
//! nothing else — while that connection cannot be made the link is
//! [`Link::Offline`], and nothing is sent in the clear.
//!
//! On a stream nothing is lost and nothing arrives out of order, so the
//! repairs the listener runs for datagrams (snapshot re-requests, state
//! refreshes, gain-table NACKs) have nothing to repair; they stay in place for
//! the datagram fallback.

use std::io::Write;
use std::net::{Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::secure::{self, Pairing, Remote, Session};
use crate::osc_contract::stream;

/// A loopback connection is accepted or refused at once; this only bounds a
/// stuck one.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
/// A renderer that stops reading for this long is gone; the write fails and
/// the listener reconnects.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// A connection that has not delivered one decodable OSC packet this long
/// after it opened is not an engine (some other service owns the port
/// number): it is dropped.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(3);
/// After a connection that was not an engine, datagrams only for this long.
const UNCONFIRMED_BACKOFF: Duration = Duration::from_secs(30);
/// After an engine's connection closed, wait this long before trying TCP
/// again, so a renderer closing connections at once cannot spin the listener.
const CLOSED_BACKOFF: Duration = Duration::from_secs(1);
/// After an authenticated connection that could not be made (the engine is
/// off, or refuses us), try again this often.
const SECURE_RETRY: Duration = Duration::from_secs(3);
/// Bytes received and not yet handled by the listener. Past it the reader
/// stops reading, so the connection fills and the engine sees a slow client:
/// it drops telemetry for it, and disconnects it rather than drop state.
/// Studio holds no more than this (plus one packet) in its queue.
const RECEIVE_BUDGET: usize = 8 << 20;
/// What a packet costs against [`RECEIVE_BUDGET`] on top of its bytes: the
/// queue's own per-item memory. Without it an empty frame (which no engine
/// sends, but a peer that is not one may) would cost nothing, and any number
/// of them would queue.
const PACKET_COST: usize = 64;

fn cost(packet_len: usize) -> usize {
    packet_len + PACKET_COST
}

/// What the listener receives from a stream: a packet, or its end.
pub(super) enum Inbound {
    Packet(Vec<u8>),
    Closed,
}

pub(super) struct StreamLink {
    /// Which connection this is, of all those this process opened: never 0,
    /// never given twice (see [`Link::id`]).
    id: u64,
    /// The connection, to shut it down; the reader thread reads it.
    stream: TcpStream,
    /// Where packets are written: the socket, or the TLS session over it.
    writer: Box<dyn Write + Send>,
    packets: Receiver<Inbound>,
    budget: Arc<Budget>,
    peer: SocketAddr,
    opened: Instant,
    /// A decodable OSC packet has arrived: this is an engine.
    confirmed: bool,
    /// An authenticated stream: the pairing it holds its authority from.
    /// Revoked (the pairing forgotten), it sends nothing more and closes.
    authority: Option<secure::Authority>,
}

impl StreamLink {
    fn revoked(&self) -> bool {
        self.authority
            .as_ref()
            .is_some_and(secure::Authority::revoked)
    }
}

/// Why a target that was paired is held offline.
pub(crate) const LOST_PAIRING: &str = "this engine was paired, but its pairing could not be read: \
     pair with it again, or forget the pairing to reach it without authentication";

/// The listener's way to its renderer.
pub(super) enum Link {
    Datagram,
    Stream(StreamLink),
    /// A paired renderer whose authenticated connection is not open:
    /// nothing is sent and nothing received until it is.
    Offline,
}

/// What one wait on the link gave.
pub(super) enum Received {
    /// A datagram, the first `n` bytes of the receive buffer.
    Datagram(usize, SocketAddr),
    /// A packet off the stream.
    Packet(Vec<u8>, SocketAddr),
    Timeout,
    /// The stream ended (or was dropped as not an engine): the listener is
    /// back on datagrams and must register again.
    StreamClosed,
    /// [`Self::StreamClosed`] for an authenticated stream whose pairing was
    /// forgotten: what is still queued was queued under it, and is dropped.
    Revoked,
}

impl Link {
    pub(super) fn is_stream(&self) -> bool {
        matches!(self, Self::Stream(_))
    }

    /// Which way this is: 0 for datagrams (one socket, the same sender to
    /// the renderer for as long as the listener runs), a stream connection's
    /// own number otherwise. Two messages sent under one id to one renderer
    /// reach it from one sender; under two, from two, which is what a
    /// transfer bound to its sender must not be split across.
    pub(super) fn id(&self) -> u64 {
        match self {
            // Nothing leaves while offline, so no transfer is on it.
            Self::Datagram | Self::Offline => 0,
            Self::Stream(link) => link.id,
        }
    }

    /// Send one OSC packet to the renderer at `to`. A stream that fails to
    /// take it is closed, which the next [`Self::receive`] reports.
    pub(super) fn send(
        &mut self,
        socket: &UdpSocket,
        to: SocketAddr,
        packet: &[u8],
    ) -> std::io::Result<()> {
        match self {
            Self::Datagram => socket.send_to(packet, to).map(|_| ()),
            Self::Offline => Err(std::io::ErrorKind::NotConnected.into()),
            // Its pairing forgotten: what is still queued for it is dropped,
            // and the next `receive` closes it.
            Self::Stream(link) if link.revoked() => {
                let _ = link.stream.shutdown(Shutdown::Both);
                Err(std::io::ErrorKind::NotConnected.into())
            }
            Self::Stream(link) => {
                let framed = stream::frame(packet)?;
                let written = link
                    .writer
                    .write_all(&framed)
                    .and_then(|()| link.writer.flush());
                if written.is_err() {
                    let _ = link.stream.shutdown(Shutdown::Both);
                }
                written
            }
        }
    }

    /// Wait up to `timeout` for the next packet: from the socket on
    /// datagrams, from the reader thread on a stream.
    pub(super) fn receive(
        &mut self,
        socket: &UdpSocket,
        buf: &mut [u8],
        timeout: Duration,
        backoff: &mut Backoff,
    ) -> std::io::Result<Received> {
        if matches!(self, Self::Offline) {
            std::thread::sleep(timeout);
            return Ok(Received::Timeout);
        }
        if let Self::Stream(link) = self
            && link.revoked()
        {
            log::info!("[osc] pairing with {} forgotten: stream closed", link.peer);
            let _ = link.stream.shutdown(Shutdown::Both);
            self.close();
            return Ok(Received::Revoked);
        }
        let Self::Stream(link) = self else {
            return match socket.recv_from(buf) {
                Ok((n, from)) => Ok(Received::Datagram(n, from)),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    Ok(Received::Timeout)
                }
                Err(e) => Err(e),
            };
        };
        let outcome = match link.packets.recv_timeout(timeout) {
            Ok(Inbound::Packet(packet)) => {
                link.budget.release(cost(packet.len()));
                if !link.confirmed {
                    link.confirmed = super::decode_datagram(&packet).is_ok();
                }
                return Ok(Received::Packet(packet, link.peer));
            }
            Ok(Inbound::Closed) | Err(RecvTimeoutError::Disconnected) => {
                if link.confirmed {
                    log::info!("[osc] stream to {} closed; back to datagrams", link.peer);
                    CLOSED_BACKOFF
                } else {
                    log::warn!(
                        "[osc] {} closed the stream before any OSC: not an engine",
                        link.peer
                    );
                    UNCONFIRMED_BACKOFF
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if link.confirmed || link.opened.elapsed() < CONFIRM_TIMEOUT {
                    return Ok(Received::Timeout);
                }
                log::warn!(
                    "[osc] no OSC from {} over TCP; using datagrams for {}s",
                    link.peer,
                    UNCONFIRMED_BACKOFF.as_secs()
                );
                UNCONFIRMED_BACKOFF
            }
        };
        backoff.until = Some(Instant::now() + outcome);
        self.close();
        Ok(Received::StreamClosed)
    }

    /// Drop the stream, if any, and go back to datagrams.
    pub(super) fn close(&mut self) {
        *self = Self::Datagram;
    }

    /// Before registering with `target`: open a stream when the renderer is
    /// on this machine and no stream is open, unless a recent failure says
    /// not to yet. Stays on datagrams when the connection is refused.
    ///
    /// Says whether it opened one now: the caller then registers over it.
    pub(super) fn prepare(
        &mut self,
        target: SocketAddr,
        backoff: &mut Backoff,
        remote: &Remote,
    ) -> bool {
        if self.is_stream() {
            return false;
        }
        // Taken before the pairing is read: forgotten from then on, the
        // stream opened from it is revoked.
        let authority = remote.authority();
        if let Some(pairing) = remote.pairing_for(target) {
            return self.prepare_secure(target, &pairing, authority, backoff, remote);
        }
        if remote.secure_only(target) {
            // Paired, its pairing lost: offline, never in the clear.
            *self = Self::Offline;
            remote.set_session(Session {
                role: None,
                error: Some(LOST_PAIRING.to_string()),
            });
            return false;
        }
        if matches!(self, Self::Offline) {
            // The pairing was forgotten: an ordinary remote renderer again.
            *self = Self::Datagram;
        }
        remote.clear_session();
        if !target.ip().is_loopback() || backoff.active() {
            return false;
        }
        match connect(target) {
            Ok(link) => {
                log::info!("[osc] connected to {target} over TCP");
                *self = Self::Stream(link);
                true
            }
            Err(e) => {
                log::debug!("[osc] no stream transport at {target} ({e}); datagrams");
                false
            }
        }
    }
}

impl Link {
    /// [`Self::prepare`] for a paired renderer: the authenticated stream, or
    /// nothing.
    fn prepare_secure(
        &mut self,
        target: SocketAddr,
        pairing: &Pairing,
        authority: secure::Authority,
        backoff: &mut Backoff,
        remote: &Remote,
    ) -> bool {
        *self = Self::Offline;
        if backoff.active() || backoff.revoked.as_deref() == Some(pairing.token.as_str()) {
            return false;
        }
        let opened = secure::connect(target, pairing).and_then(|admitted| {
            let role = admitted.role.clone();
            admitted
                .set_write_timeout(Some(WRITE_TIMEOUT))
                .map_err(|e| e.to_string())?;
            let mut link = start(
                admitted.socket,
                admitted.reader,
                Box::new(admitted.writer),
                target,
                true,
            )
            .map_err(|e| e.to_string())?;
            link.authority = Some(authority);
            Ok((link, role))
        });
        match opened {
            Ok((link, role)) => {
                log::info!("[osc] connected to {target} over TLS as {role}");
                remote.set_session(Session {
                    role: Some(role),
                    error: None,
                });
                *self = Self::Stream(link);
                true
            }
            Err(error) => {
                log::warn!("[osc] no authenticated connection to {target}: {error}");
                let revoked = secure::is_token_unknown(&error);
                remote.set_session(Session {
                    role: None,
                    error: Some(error),
                });
                // A token the engine no longer knows is not retried: each
                // attempt would count as a failure there, and five a minute
                // lock this machine's address out, other clients included.
                // Pairing again (another token) or another target tries
                // again.
                if revoked {
                    backoff.revoked = Some(pairing.token.clone());
                }
                backoff.until = Some(Instant::now() + SECURE_RETRY);
                false
            }
        }
    }
}

/// When the next TCP attempt may be made.
#[derive(Default)]
pub(super) struct Backoff {
    until: Option<Instant>,
    /// The token the engine said it no longer knows: not presented again.
    revoked: Option<String>,
}

impl Backoff {
    fn active(&self) -> bool {
        self.until.is_some_and(|until| Instant::now() < until)
    }

    /// A new target: whatever failed with the old one says nothing about it.
    pub(super) fn reset(&mut self) {
        self.until = None;
        self.revoked = None;
    }
}

impl Drop for StreamLink {
    /// Ends the connection and frees the reader, whether it waits on the
    /// socket or on the budget.
    fn drop(&mut self) {
        self.budget.close();
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

/// The bytes the reader has handed over and the listener not yet taken.
#[derive(Default)]
struct Budget {
    state: Mutex<BudgetState>,
    freed: Condvar,
}

#[derive(Default)]
struct BudgetState {
    held: usize,
    closed: bool,
}

impl Budget {
    /// Wait until `len` more bytes fit (one packet always does when nothing
    /// is held), then count them. False once the link is closed.
    fn reserve(&self, len: usize) -> bool {
        let mut state = self.state.lock().unwrap();
        while !state.closed && state.held > 0 && state.held + len > RECEIVE_BUDGET {
            state = self.freed.wait(state).unwrap();
        }
        if state.closed {
            return false;
        }
        state.held += len;
        true
    }

    fn release(&self, len: usize) {
        let mut state = self.state.lock().unwrap();
        state.held = state.held.saturating_sub(len);
        self.freed.notify_all();
    }

    fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.freed.notify_all();
    }

    #[cfg(test)]
    fn held(&self) -> usize {
        self.state.lock().unwrap().held
    }
}

fn connect(target: SocketAddr) -> std::io::Result<StreamLink> {
    let stream = TcpStream::connect_timeout(&target, CONNECT_TIMEOUT)?;
    stream.set_nodelay(true)?;
    // Before the duplicates: each keeps its own timeouts on Windows, and the
    // writer is the one that sends.
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let reader = stream.try_clone()?;
    let writer = Box::new(stream.try_clone()?);
    start(stream, reader, writer, target, false)
}

/// Run a connection as the link: `reader` on a thread of its own, `writer`
/// kept for the sends. `confirmed`: the peer is already known to be an
/// engine (it authenticated us).
fn start(
    stream: TcpStream,
    mut reader: impl std::io::Read + Send + 'static,
    writer: Box<dyn Write + Send>,
    target: SocketAddr,
    confirmed: bool,
) -> std::io::Result<StreamLink> {
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let (tx, packets) = mpsc::channel();
    let budget = Arc::new(Budget::default());
    let reader_budget = Arc::clone(&budget);
    std::thread::Builder::new()
        .name("osc-stream-rx".into())
        .spawn(move || {
            loop {
                match stream::read_frame(&mut reader, stream::MAX_PACKET) {
                    Ok(Some(packet)) => {
                        // Read no further than the listener keeps up with.
                        if !reader_budget.reserve(cost(packet.len()))
                            || tx.send(Inbound::Packet(packet)).is_err()
                        {
                            return;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        log::debug!("[osc] stream read: {e}");
                        break;
                    }
                }
            }
            let _ = tx.send(Inbound::Closed);
        })?;
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    Ok(StreamLink {
        id: NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        stream,
        writer,
        packets,
        budget,
        peer: target,
        opened: Instant::now(),
        confirmed,
        authority: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// An engine that was paired, its pairing not restored, is held
    /// offline: nothing is sent to it in the clear, and the session says why.
    #[test]
    fn a_paired_engine_whose_pairing_was_lost_stays_offline() {
        let target: SocketAddr = "192.168.1.20:9000".parse().unwrap();
        let remote = Remote::default();
        remote.hold(target);
        let mut link = Link::Datagram;
        assert!(!link.prepare(target, &mut Backoff::default(), &remote));
        assert!(matches!(link, Link::Offline));
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        assert!(
            link.send(&socket, target, b"x").is_err(),
            "nothing in the clear"
        );
        assert_eq!(remote.session().error.as_deref(), Some(LOST_PAIRING));
        // Forgotten: an ordinary engine again.
        remote.release(target);
        link.prepare(target, &mut Backoff::default(), &remote);
        assert!(matches!(link, Link::Datagram));
    }

    /// A stream opened under a pairing goes with it: once the pairing is
    /// forgotten it sends nothing more, and the next wait closes it as
    /// revoked (the listener then drops what is queued), back on datagrams.
    #[test]
    fn a_forgotten_pairing_revokes_its_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let remote = Remote::default();
        remote.insert(
            addr,
            Pairing {
                host: "127.0.0.1".into(),
                port: addr.port(),
                fingerprint: format!("sha384:{}", "0".repeat(96)),
                token: "t".into(),
                name: "studio".into(),
                role: "admin".into(),
            },
        );
        let mut stream = connect(addr).unwrap();
        stream.authority = Some(remote.authority());
        let mut link = Link::Stream(stream);
        let (_engine, _) = listener.accept().unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        assert!(link.send(&socket, addr, b"before").is_ok());

        assert!(remote.remove(addr));
        assert_eq!(
            link.send(&socket, addr, b"after").unwrap_err().kind(),
            std::io::ErrorKind::NotConnected
        );
        let mut buf = [0u8; 64];
        let mut backoff = Backoff::default();
        let received = link
            .receive(&socket, &mut buf, Duration::from_millis(10), &mut backoff)
            .unwrap();
        assert!(matches!(received, Received::Revoked));
        assert!(matches!(link, Link::Datagram));
    }

    /// A token the engine says it no longer knows is not presented again:
    /// each attempt would count as a failure there and lock this machine's
    /// address out. Another token (paired again) is.
    #[test]
    fn a_token_the_engine_no_longer_knows_is_not_retried() {
        // One connection only: a second attempt would find nothing there.
        let engine = super::super::secure::tests::engine(1);
        let remote = Remote::default();
        let mut pairing = Pairing {
            host: "127.0.0.1".into(),
            port: engine.addr.port(),
            token: "revoked-token".into(),
            name: "studio".into(),
            role: "admin".into(),
            fingerprint: engine.fingerprint.clone(),
        };
        let mut link = Link::Offline;
        let mut backoff = Backoff::default();
        assert!(!link.prepare_secure(
            engine.addr,
            &pairing,
            remote.authority(),
            &mut backoff,
            &remote
        ));
        let refused = remote.session().error.expect("refused");
        assert!(
            super::super::secure::is_token_unknown(&refused),
            "{refused}"
        );
        // Past the usual retry delay: still not presented.
        backoff.until = None;
        assert!(!link.prepare_secure(
            engine.addr,
            &pairing,
            remote.authority(),
            &mut backoff,
            &remote
        ));
        assert_eq!(remote.session().error.as_deref(), Some(refused.as_str()));
        // Paired again: the new token is tried (and finds no engine now).
        pairing.token = "new-token".into();
        assert!(!link.prepare_secure(
            engine.addr,
            &pairing,
            remote.authority(),
            &mut backoff,
            &remote
        ));
        let error = remote.session().error.expect("tried");
        assert!(!super::super::secure::is_token_unknown(&error), "{error}");
        // A new target forgets the refusal.
        backoff.reset();
        assert!(backoff.revoked.is_none());
    }

    /// A renderer sending faster than the listener handles: the reader stops
    /// at the budget instead of holding everything, and goes on once the
    /// listener takes packets.
    #[test]
    fn the_reader_holds_no_more_than_its_budget() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let link = connect(listener.local_addr().unwrap()).unwrap();
        let (mut engine, _) = listener.accept().unwrap();
        let packet = vec![0u8; stream::MAX_PACKET - 64];
        let sender = std::thread::spawn(move || {
            let frame = stream::frame(&packet).unwrap();
            for _ in 0..32 {
                if engine.write_all(&frame).is_err() {
                    return;
                }
            }
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while link.budget.held() + stream::MAX_PACKET <= RECEIVE_BUDGET {
            assert!(Instant::now() < deadline, "the reader fills its budget");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        let held = link.budget.held();
        assert!(
            held <= RECEIVE_BUDGET + stream::MAX_PACKET,
            "{held} bytes held for a budget of {RECEIVE_BUDGET}"
        );
        // Taking packets lets the reader go on.
        let mut taken = 0;
        while let Ok(Inbound::Packet(packet)) = link.packets.recv_timeout(Duration::from_secs(5)) {
            link.budget.release(cost(packet.len()));
            taken += 1;
            if taken == 32 {
                break;
            }
        }
        assert_eq!(taken, 32, "every packet arrives once the listener keeps up");
        drop(link);
        sender.join().unwrap();
    }

    /// Empty frames are no way around the budget: each costs its queue slot.
    #[test]
    fn empty_frames_count_against_the_budget() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let link = connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        let sender = std::thread::spawn(move || {
            let frame = stream::frame(&[]).unwrap();
            let burst: Vec<u8> = frame.repeat(1000);
            // Far more empty frames than the budget's worth of slots.
            for _ in 0..(4 * RECEIVE_BUDGET / PACKET_COST / 1000) {
                if peer.write_all(&burst).is_err() {
                    return;
                }
            }
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while link.budget.held() + cost(0) <= RECEIVE_BUDGET {
            assert!(Instant::now() < deadline, "the reader fills its budget");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        let queued = link.packets.try_iter().count();
        assert!(
            queued <= RECEIVE_BUDGET / PACKET_COST,
            "{queued} empty frames queued for a budget of {} slots",
            RECEIVE_BUDGET / PACKET_COST
        );
        drop(link);
        sender.join().unwrap();
    }
}
