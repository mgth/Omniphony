//! The relay (`docs/remote-control.md`, *Standby and the relay*): while this
//! engine stands by, the clients its authenticated listener admits are passed
//! on to the engine that holds the control port, over loopback.
//!
//! The relay opens a loopback stream connection to that engine and says, in
//! its first packet, whose session it carries (`osc_contract::RELAY_SESSION`):
//! the engine then holds the connection to the client's role, with its own
//! checks, as if it had admitted the client itself. The relay sends nothing
//! more until the engine has answered that it did (`RELAY_SESSION_OK`): an
//! engine that does not know the address would go on treating the connection
//! as a local client's. No credential crosses the relay.
//!
//! The relay checks each packet as well, before forwarding it
//! ([`check`]): what it refuses never reaches the engine, and what it
//! forwards the engine checks again. A client gets through the relay no more
//! than either would give it, and hears no more than the engine would tell
//! it: what the engine would ignore, the relay drops without a word, and
//! what the engine cannot read is answered as the engine answers it, at its
//! rate.
//!
//! What the engine sends back is written straight to the client's
//! connection, with no queue between: a client that reads slowly slows the
//! loopback connection, and the engine applies to it what it applies to a
//! slow client of its own (telemetry dropped, the session ended on state).

use std::io::Write;
use std::net::{Shutdown, SocketAddrV4, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::transport::{ECHOED_ADDRESS_MAX, ERROR_MESSAGE_MAX};
use renderer::live_params::RendererControl;
use rosc::{OscMessage, OscPacket, OscType};
use runtime_control::HostControlHandler;
use runtime_control::osc_contract;
use runtime_control::osc_contract::stream::{MAX_PACKET as STREAM_PACKET_MAX, frame, read_frame};
use runtime_control::remote_policy::{self, Role};

use super::guard;
use super::inbound::is_address;
use super::peer::StreamPeer;
use super::tls::{TlsReader, TlsWriter};

/// How long the engine holding the control port has to take a relayed
/// connection, and to answer the relay's first packet.
pub(crate) const ENGINE_PATIENCE: Duration = Duration::from_secs(5);

/// The engine's answer to the relay's first packet is a few bytes.
const ANSWER_MAX: usize = 256;

/// What the relay checks a client's packets with: this engine's own controls
/// and host, the same the engine's dispatcher asks `remote_policy` with. The
/// engine it relays to may keep stores of its own (an embedded engine with
/// `OMNIPHONY_CONFIG_DIR`): a store name only that engine knows is refused
/// here, which narrows what a client may do and never widens it.
#[derive(Clone, Default)]
pub(crate) struct RelayChecks {
    pub(crate) control: Option<Arc<RendererControl>>,
    pub(crate) host: Option<Arc<dyn HostControlHandler>>,
}

/// What the relay does with one packet from its client.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Passed on to the engine, which checks it again.
    Forward,
    /// Not passed on, and not answered: what the engine would ignore
    /// without a word (a viewer's head-tracking feed or bundle, a bundle
    /// holding what the client may not send, the relay's own addresses).
    Drop,
    /// Not passed on, since it cannot be read and so cannot be checked:
    /// answered `/omniphony/state/control_error "" undecodable <reason>`,
    /// as the engine answers a packet it cannot decode, and at the rate it
    /// does ([`UNDECODABLE_ANSWERS`]).
    Undecodable(String),
    /// Not passed on: answered `/omniphony/state/control_error <address>
    /// <code> <reason>`, as the engine answers a refused control
    /// (`not_allowed`) or a malformed guarded bundle (`invalid_arguments`).
    Refuse(Refusal),
    /// A guarded bundle with controls the client may not send: `packet`, the
    /// bundle without them (its guard at least, which the engine still
    /// checks), is passed on, and each of them is answered.
    Guarded {
        packet: Vec<u8>,
        refused: Vec<Refusal>,
    },
    /// A pairing request: answered `{ok: false}`, as the engine answers one
    /// from another machine, and not passed on.
    Pairing,
}

/// One control the relay refuses, as it is answered.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    address: String,
    code: &'static str,
    reason: String,
}

impl Refusal {
    fn new(address: &str, code: &'static str, reason: &str) -> Self {
        Self {
            address: clip(address, ECHOED_ADDRESS_MAX),
            code,
            reason: clip(reason, ERROR_MESSAGE_MAX),
        }
    }

    fn not_allowed(address: &str, reason: &str) -> Self {
        Self::new(address, osc_contract::CONTROL_ERROR_NOT_ALLOWED, reason)
    }

    /// The `/omniphony/state/control_error` that says it, framed.
    fn framed(self) -> std::io::Result<Vec<u8>> {
        control_error(self.address, self.code, self.reason)
    }
}

/// `text` cut to at most `max` bytes, the `…` marking a cut included. A
/// refusal echoes a client's address and its reason (which names the address
/// again) within the engine's own bounds on `/omniphony/state/control_error`
/// ([`ECHOED_ADDRESS_MAX`], [`ERROR_MESSAGE_MAX`]), so it reads as one the
/// engine would, and stays small however large the packet was.
fn clip(text: &str, max: usize) -> String {
    super::transport::bounded(text, max).into_owned()
}

/// What the relay does with `packet` from a client paired as `role`. It
/// follows the dispatcher's routes: controls are asked of
/// `remote_policy::refusal`, pairing is the engine's machine's, and what
/// is neither a control nor a session address is a head-tracking feed,
/// which moves nothing for a viewer. A guarded bundle's controls are each
/// checked as if they had come alone ([`check_guarded`]). Any other bundle
/// is forwarded only when all it holds would be, and otherwise dropped: the
/// engine takes one as a head-tracking feed and answers none. What cannot be
/// decoded is answered as the engine answers it.
pub(crate) fn check(packet: &[u8], role: Role, checks: &RelayChecks) -> Verdict {
    match super::decode::decode_datagram(packet) {
        // The engine's own test of what is a guarded bundle.
        Ok((_, bundle @ OscPacket::Bundle(_))) if guard::carries_controls(&bundle, packet) => {
            check_guarded(packet, role, checks)
        }
        Ok((_, packet)) => check_packet(&packet, role, checks, true),
        Err(e) => Verdict::Undecodable(clip(&e.to_string(), ERROR_MESSAGE_MAX)),
    }
}

/// A guarded bundle (`osc_contract::CONTROL_GUARD`), which the engine
/// dispatches control by control, each checked for its sender: so is it
/// here. The controls the client may not send alone are taken out and
/// refused; the others go on behind the guard, which only the engine holding
/// the port can compare with its instance and its profile. The guard goes on
/// even alone, so that a stale one is said. A bundle that is not well formed
/// is refused whole, as the engine refuses it: read whole and strictly
/// (`guard::guarded_messages`), nothing goes on that was not checked.
fn check_guarded(packet: &[u8], role: Role, checks: &RelayChecks) -> Verdict {
    let invalid = |reason: &str| {
        Verdict::Refuse(Refusal::new(
            osc_contract::CONTROL_GUARD,
            osc_contract::CONTROL_ERROR_INVALID_ARGUMENTS,
            reason,
        ))
    };
    let mut messages = match guard::guarded_messages(packet) {
        Ok((messages, _)) => messages.into_iter(),
        Err(reason) => return invalid(&reason),
    };
    let mut content: Vec<OscPacket> = messages
        .next()
        .map(OscPacket::Message)
        .into_iter()
        .collect();
    let mut refused = Vec::new();
    for msg in messages {
        match refused_control(&msg, role, checks) {
            Some(reason) => refused.push(Refusal::not_allowed(&msg.addr, &reason)),
            None => content.push(OscPacket::Message(msg)),
        }
    }
    if refused.is_empty() {
        return Verdict::Forward;
    }
    let immediately = rosc::OscTime {
        seconds: 0,
        fractional: 1,
    };
    match rosc::encoder::encode(&OscPacket::Bundle(rosc::OscBundle {
        timetag: immediately,
        content,
    })) {
        Ok(packet) => Verdict::Guarded { packet, refused },
        Err(e) => invalid(&e.to_string()),
    }
}

/// Why a client paired as `role` may not send the control `msg`, if it may
/// not.
fn refused_control(msg: &OscMessage, role: Role, checks: &RelayChecks) -> Option<String> {
    let addr = msg.addr.as_str();
    match &checks.control {
        Some(control) => remote_policy::refusal(msg, role, control, checks.host.as_deref()),
        // Without this engine's controls the path checks cannot run: only
        // what a viewer may send goes on.
        None => (!remote_policy::VIEWER_ADDRESSES.contains(&addr))
            .then(|| format!("{addr}: refused, the relay cannot check it")),
    }
}

/// The rate at which undecodable packets are answered: the engine's (one
/// answer each [`super::WarnLimiter::INTERVAL`], logged alike), over all
/// the sessions relayed from this process, as the engine's is over all its
/// clients.
pub(super) static UNDECODABLE_ANSWERS: Mutex<super::WarnLimiter> =
    Mutex::new(super::WarnLimiter::new());

fn check_packet(packet: &OscPacket, role: Role, checks: &RelayChecks, top: bool) -> Verdict {
    match packet {
        OscPacket::Message(msg) => check_message(msg, role, checks, top),
        OscPacket::Bundle(bundle) => {
            if role < Role::Operator {
                return Verdict::Drop;
            }
            for inner in &bundle.content {
                if check_packet(inner, role, checks, false) != Verdict::Forward {
                    return Verdict::Drop;
                }
            }
            Verdict::Forward
        }
    }
}

fn check_message(msg: &OscMessage, role: Role, checks: &RelayChecks, top: bool) -> Verdict {
    let addr = msg.addr.as_str();
    // The engine ignores a relay's word from anyone but a relay, and a
    // standby's from anyone but that standby.
    if addr.starts_with("/omniphony/relay/") || addr == osc_contract::YIELD_RESUME_PORT {
        return Verdict::Drop;
    }
    if matches!(
        addr,
        osc_contract::PAIR_BEGIN
            | osc_contract::PAIR_LIST
            | osc_contract::PAIR_REVOKE
            | osc_contract::PAIR_WITHDRAW
    ) {
        return if top { Verdict::Pairing } else { Verdict::Drop };
    }
    // Alone it guards nothing, whoever sends it: the engine says so.
    if top && addr == osc_contract::CONTROL_GUARD {
        return Verdict::Forward;
    }
    if addr.starts_with("/omniphony/control/") {
        return match refused_control(msg, role, checks) {
            Some(reason) => Verdict::Refuse(Refusal::not_allowed(addr, &reason)),
            None => Verdict::Forward,
        };
    }
    // The session's own exchanges (registration, heartbeat, sync), which
    // every role makes.
    if addr.starts_with("/omniphony/") {
        return Verdict::Forward;
    }
    // A head-tracking feed on a user-configured address, which the engine
    // ignores from a viewer.
    if role < Role::Operator {
        return Verdict::Drop;
    }
    Verdict::Forward
}

/// One OSC message, framed for a stream connection.
fn framed(addr: &str, args: Vec<OscType>) -> std::io::Result<Vec<u8>> {
    let packet = rosc::encoder::encode(&OscPacket::Message(OscMessage {
        addr: addr.to_string(),
        args,
    }))
    .map_err(std::io::Error::other)?;
    frame(&packet)
}

/// A `/omniphony/state/control_error`, framed.
fn control_error(address: String, code: &str, reason: String) -> std::io::Result<Vec<u8>> {
    framed(
        osc_contract::STATE_CONTROL_ERROR,
        vec![
            OscType::String(address),
            OscType::String(code.to_string()),
            OscType::String(reason),
        ],
    )
}

/// A relayed session on the engine holding the control port: the loopback
/// connection, where it goes, and the engine's number for it and for its
/// process (`osc_contract::RELAY_SESSION_OK`), which a revocation names.
pub(crate) struct EngineSession {
    stream: TcpStream,
    target: SocketAddrV4,
    session: i64,
    instance: i64,
}

impl EngineSession {
    /// Where the engine is, its number for the session, and its instance
    /// (a number drawn at random once per engine process), which a
    /// revocation names.
    pub(crate) fn ids(&self) -> (SocketAddrV4, i64, i64) {
        (self.target, self.session, self.instance)
    }

    /// End the session from the relay's side, before it ran.
    pub(crate) fn close(self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

/// Connect to the engine holding the control port at `target`, and have it
/// hold the connection to `role` for the client `name`. An engine that does
/// not answer with that role (one older than contract revision 15, which
/// would treat the connection as local) is an error: nothing more is sent.
pub(crate) fn open_engine(
    target: SocketAddrV4,
    role: Role,
    name: &str,
) -> Result<EngineSession, String> {
    let engine = TcpStream::connect_timeout(&target.into(), ENGINE_PATIENCE)
        .map_err(|e| format!("no engine holds the control port at {target} ({e})"))?;
    let opened = (|| {
        engine.set_nodelay(true)?;
        engine.set_read_timeout(Some(ENGINE_PATIENCE))?;
        engine.set_write_timeout(Some(ENGINE_PATIENCE))?;
        (&engine).write_all(&framed(
            osc_contract::RELAY_SESSION,
            vec![
                OscType::String(role.as_str().to_string()),
                OscType::String(name.to_string()),
            ],
        )?)?;
        read_frame(&mut &engine, ANSWER_MAX)
    })();
    let answer = match opened {
        Ok(Some(answer)) => answer,
        Ok(None) => return Err(format!("the engine at {target} closed the relayed session")),
        Err(e) => {
            return Err(format!(
                "the engine at {target} did not take the relayed session ({e})"
            ));
        }
    };
    let session = match super::decode::decode_datagram(&answer) {
        Ok((_, OscPacket::Message(ok))) if ok.addr == osc_contract::RELAY_SESSION_OK => {
            match ok.args.as_slice() {
                [
                    OscType::String(held),
                    OscType::Long(session),
                    OscType::Long(instance),
                ] if held == role.as_str() => Some((*session, *instance)),
                _ => None,
            }
        }
        _ => None,
    };
    let Some((session, instance)) = session else {
        let _ = engine.shutdown(Shutdown::Both);
        return Err(format!(
            "the engine at {target} did not hold the relayed session to its role (an engine \
             older than contract revision 15?)"
        ));
    };
    engine
        .set_read_timeout(None)
        .and_then(|()| engine.set_write_timeout(None))
        .map_err(|e| e.to_string())?;
    Ok(EngineSession {
        stream: engine,
        target,
        session,
        instance,
    })
}

/// How long a write to the relayed client may wait for it to read. The
/// engine ends a client that does not keep up on its own terms; a client
/// that stops reading altogether would otherwise hold the relay's threads
/// and sockets until the next handover.
#[cfg(not(test))]
pub(crate) const CLIENT_PATIENCE: Duration = Duration::from_secs(20);
/// Shorter in tests, which wait for it.
#[cfg(test)]
pub(crate) const CLIENT_PATIENCE: Duration = Duration::from_secs(2);

/// Answers the relay gave itself and the engine has not caught up with yet,
/// at most, in number and in bytes (the engine's own bound on what waits
/// for a client): a client that sends refused packets faster than the
/// engine acknowledges what went before them, or than it reads the
/// answers, is ended.
const MAX_PENDING: usize = 1024;
const MAX_PENDING_BYTES: usize = super::peer::STREAM_QUEUE_MAX_BYTES;

/// What an acknowledged sync the relay passed on stands for.
enum Pending {
    /// The client's own sync. As a rule its arguments go on to the engine
    /// after the relay's number, and come back in the acknowledgement, which
    /// the relay passes on without the number (`None`). A sync so near the
    /// packet bound that the number would push the acknowledgement past it
    /// goes on as the number alone, and the relay keeps the acknowledgement
    /// the engine would have sent, encoded as it would encode it (`Some`,
    /// counted in [`MAX_PENDING_BYTES`]).
    Client(Option<Vec<u8>>),
    /// A packet the relay answered itself: the answer, framed, goes to the
    /// client once the engine has handled everything the client sent before
    /// it, where the engine would have answered it.
    Answer(Vec<u8>),
}

/// The syncs the relay passed on and the engine has not acknowledged yet,
/// in order. The relay numbers each with an argument of its own put first,
/// which the acknowledgement echoes and the relay takes off again.
#[derive(Default)]
struct Order {
    next: i32,
    pending: std::collections::VecDeque<(i32, Pending)>,
    /// The bytes of the answers and client syncs in `pending`.
    bytes: usize,
}

impl Pending {
    fn len(&self) -> usize {
        match self {
            Pending::Client(kept) => kept.as_ref().map_or(0, Vec::len),
            Pending::Answer(answer) => answer.len(),
        }
    }
}

impl Order {
    /// Number the next sync for `pending`; `None` past [`MAX_PENDING`] or
    /// [`MAX_PENDING_BYTES`].
    fn push(&mut self, pending: Pending) -> Option<i32> {
        if self.pending.len() >= MAX_PENDING || self.bytes + pending.len() > MAX_PENDING_BYTES {
            return None;
        }
        let number = self.next;
        self.next = self.next.wrapping_add(1);
        self.bytes += pending.len();
        self.pending.push_back((number, pending));
        Some(number)
    }

    /// What the acknowledgement of the sync numbered `number` releases, in
    /// order, with everything numbered before it. The engine acknowledges
    /// each numbered sync, in order (reliably: it ends the session rather
    /// than drop one), so nothing before it should still be waiting; if
    /// something were, its answer still goes out in the client's order.
    fn ack(&mut self, number: i32) -> Option<Vec<Pending>> {
        let at = self.pending.iter().position(|(n, _)| *n == number)?;
        let released: Vec<Pending> = self.pending.drain(..=at).map(|(_, p)| p).collect();
        self.bytes -= released.iter().map(Pending::len).sum::<usize>();
        Some(released)
    }
}

/// Relay an admitted client's session over `engine` (from [`open_engine`])
/// until either side ends it. `peer` is the client's handle in the
/// listener's session list: closing it (a handover) or revoking it ends the
/// relay, and a revocation is passed on to the engine.
pub(crate) fn run(
    reader: TlsReader,
    writer: TlsWriter,
    engine: EngineSession,
    peer: &Arc<StreamPeer>,
    checks: &RelayChecks,
) {
    // A revocation is passed on as it happens, on a connection of its own,
    // before the revoking request is answered: the engine drops what the
    // session sent and it has not handled yet, however much that is. The
    // session's close follows it.
    let (target, session, instance) = engine.ids();
    peer.on_revoke(Box::new(move || {
        revoke_on_engine(target, session, instance)
    }));
    // Closing the session (a revocation, a handover, either side leaving)
    // shuts the connection to the engine too: a forward blocked writing to a
    // busy engine, or a copy back blocked reading it, is let go at once.
    if let Ok(to_engine) = engine.stream.try_clone() {
        peer.on_close(Box::new(move || {
            let _ = to_engine.shutdown(Shutdown::Both);
        }));
    }
    let order = Arc::new(Mutex::new(Order::default()));
    let back = match engine.stream.try_clone() {
        Ok(from_engine) => {
            let (order, peer) = (Arc::clone(&order), Arc::clone(peer));
            std::thread::Builder::new()
                .name(format!("osc-relay-back-{}", peer.id()))
                .spawn(move || copy_back(from_engine, writer, &order, &peer))
                .ok()
        }
        Err(_) => None,
    };
    if back.is_some() {
        forward(reader, &engine.stream, &order, peer, checks);
        // The tail of a burst of undecodable packets, held back and not
        // carried by a later one, is logged as a session ends once the
        // interval is over (else by the next report): counted under the
        // lock, logged after it.
        let tail = UNDECODABLE_ANSWERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .overdue(std::time::Instant::now());
        if let Some(held_back) = tail {
            log::warn!(
                "remote control: {held_back} more undecodable relayed packet(s) dropped since \
                 the last report"
            );
        }
    }
    let _ = engine.stream.shutdown(Shutdown::Both);
    peer.close();
    if let Some(back) = back {
        let _ = back.join();
    }
}

/// Tell the engine at `target`, on a connection of its own, that the
/// client of its relayed session `session` was revoked, naming the engine's
/// `instance` (another engine on the port since ignores it); return once it
/// has taken it (closed that connection), or gave up.
pub(crate) fn revoke_on_engine(target: SocketAddrV4, session: i64, instance: i64) {
    let said = (|| {
        let word = TcpStream::connect_timeout(&target.into(), ENGINE_PATIENCE)?;
        word.set_read_timeout(Some(ENGINE_PATIENCE))?;
        word.set_write_timeout(Some(ENGINE_PATIENCE))?;
        (&word).write_all(&framed(
            osc_contract::RELAY_SESSION_REVOKED,
            vec![OscType::Long(session), OscType::Long(instance)],
        )?)?;
        // Closed without an answer once taken.
        read_frame(&mut &word, ANSWER_MAX).map(|_| ())
    })();
    if let Err(e) = said {
        log::warn!(
            "remote control: could not tell the engine at {} that relayed session {} was \
             revoked ({e}); the session is closed",
            target,
            session
        );
    }
}

/// The client's packets to the engine, each checked first. What the relay
/// answers itself waits for the engine to acknowledge what went before it
/// (a sync the relay sends), so the client hears every answer in the order
/// it sent the packets, as from the engine directly.
fn forward(
    mut reader: TlsReader,
    engine: &TcpStream,
    order: &Mutex<Order>,
    peer: &StreamPeer,
    checks: &RelayChecks,
) {
    let role = peer.role();
    loop {
        let packet = match read_frame(&mut reader, STREAM_PACKET_MAX) {
            Ok(Some(packet)) => packet,
            Ok(None) => return,
            Err(e) => {
                if !peer.is_closed() {
                    log::info!("remote control: relayed client tcp#{}: {e}", peer.id());
                }
                return;
            }
        };
        if peer.is_closed() {
            return;
        }
        // Revoked: nothing more goes on while the revocation is passed on;
        // the session closes once it has been, which ends this. Returning
        // now would end the engine's connection before its word.
        if peer.is_revoked() {
            continue;
        }
        // What goes to the engine ahead of the relay's own answer: a guarded
        // bundle, less what is refused of it.
        let mut ahead = Vec::new();
        let answer = match check(&packet, role, checks) {
            Verdict::Forward => None,
            Verdict::Drop => continue,
            Verdict::Undecodable(reason) => {
                // Counted under the lock, logged after it.
                let counted = UNDECODABLE_ANSWERS
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .record(std::time::Instant::now());
                let (id, len) = (peer.id(), packet.len());
                let what = format_args!(
                    "remote control: relayed client tcp#{id}: dropped an undecodable \
                     {len}-byte packet: {reason}"
                );
                match counted {
                    Some(0) => log::warn!("{what}"),
                    Some(held_back) => {
                        log::warn!("{what} ({held_back} more since the last report)")
                    }
                    None => {
                        log::debug!("{what}");
                        continue;
                    }
                }
                Some(control_error(
                    String::new(),
                    osc_contract::CONTROL_ERROR_UNDECODABLE,
                    reason,
                ))
            }
            Verdict::Refuse(refusal) => Some(refused_answer(peer, vec![refusal])),
            Verdict::Guarded { packet, refused } => match frame(&packet) {
                Ok(bundle) => {
                    ahead = bundle;
                    Some(refused_answer(peer, refused))
                }
                Err(e) => Some(Err(e)),
            },
            Verdict::Pairing => Some(framed(
                osc_contract::PAIR_REPLY,
                vec![OscType::String(
                    serde_json::json!({
                        "ok": false,
                        "error": "pairing is asked from the engine's own machine",
                    })
                    .to_string(),
                )],
            )),
        };
        // Numbered before it is written: the acknowledgement cannot come
        // back before its number is known.
        let out = match answer {
            None => match client_sync(&packet) {
                Some(args) => match numbered_client_sync(args) {
                    Ok(ClientSync::Numbered(mut sync)) => {
                        let Some(number) = order.lock().unwrap().push(Pending::Client(None)) else {
                            return too_far_behind(peer);
                        };
                        sync.number(number);
                        sync.framed()
                    }
                    Ok(ClientSync::Kept(ack)) => {
                        let Some(number) = order.lock().unwrap().push(Pending::Client(Some(ack)))
                        else {
                            return too_far_behind(peer);
                        };
                        numbered_sync(number)
                    }
                    Err(e) => Err(e),
                },
                None => frame(&packet),
            },
            Some(Ok(answer)) => {
                let Some(number) = order.lock().unwrap().push(Pending::Answer(answer)) else {
                    return too_far_behind(peer);
                };
                numbered_sync(number)
            }
            Some(Err(e)) => Err(e),
        };
        if peer.is_revoked() {
            continue;
        }
        let sent = out.and_then(|out| {
            ahead.extend_from_slice(&out);
            (&*engine).write_all(&ahead)
        });
        if sent.is_err() {
            return;
        }
    }
}

/// The answers to what the relay refused of one packet, one after another.
fn refused_answer(peer: &StreamPeer, refused: Vec<Refusal>) -> std::io::Result<Vec<u8>> {
    let mut answer = Vec::new();
    for refusal in refused {
        log::debug!(
            "remote control: relayed client tcp#{}: {} refused: {}",
            peer.id(),
            refusal.address,
            refusal.reason
        );
        answer.extend(refusal.framed()?);
    }
    Ok(answer)
}

fn too_far_behind(peer: &StreamPeer) {
    log::info!(
        "remote control: relayed client tcp#{}: over {MAX_PENDING} answers, or \
         {MAX_PENDING_BYTES} bytes of them, wait for the engine or the client; session ended",
        peer.id()
    );
}

/// The arguments of `packet` when it is a sync, on its own (the engine
/// acknowledges only those; one inside a bundle goes on as it is).
fn client_sync(packet: &[u8]) -> Option<Vec<OscType>> {
    if !is_address(packet, osc_contract::SYNC) {
        return None;
    }
    match super::decode::decode_datagram(packet) {
        Ok((_, OscPacket::Message(msg))) => Some(msg.args),
        _ => None,
    }
}

/// A sync for the engine, numbered `number` by the relay, with nothing of
/// the client's.
fn numbered_sync(number: i32) -> std::io::Result<Vec<u8>> {
    framed(osc_contract::SYNC, vec![OscType::Int(number)])
}

/// The bytes an OSC string of `text` takes: its null, padded to four.
fn osc_string_len(text: &str) -> usize {
    (text.len() + 4) & !3
}

/// A client's sync with the relay's number put first, to be numbered.
struct NumberedSync(OscPacket);

impl NumberedSync {
    fn number(&mut self, number: i32) {
        if let OscPacket::Message(sync) = &mut self.0 {
            sync.args[0] = OscType::Int(number);
        }
    }

    fn framed(&self) -> std::io::Result<Vec<u8>> {
        frame(&rosc::encoder::encode(&self.0).map_err(std::io::Error::other)?)
    }
}

/// How a client's sync goes on to the engine.
enum ClientSync {
    /// With a number put first, to be set.
    Numbered(NumberedSync),
    /// As the number alone: the engine's acknowledgement of the numbered
    /// sync would pass the packet bound. This is the acknowledgement the
    /// engine would have sent for the client's sync, encoded as it encodes
    /// it (past the bound too, then dropped as the engine drops it).
    Kept(Vec<u8>),
}

/// How the client's sync of `args` goes on ([`ClientSync`]).
fn numbered_client_sync(mut args: Vec<OscType>) -> std::io::Result<ClientSync> {
    args.insert(0, OscType::Int(0));
    let mut sync = OscPacket::Message(OscMessage {
        addr: osc_contract::SYNC.to_string(),
        args,
    });
    // A number's size does not depend on its value.
    let len = rosc::encoder::encode(&sync)
        .map_err(std::io::Error::other)?
        .len();
    let ack_len = len - osc_string_len(osc_contract::SYNC) + osc_string_len(osc_contract::SYNC_ACK);
    if ack_len <= STREAM_PACKET_MAX {
        return Ok(ClientSync::Numbered(NumberedSync(sync)));
    }
    if let OscPacket::Message(ack) = &mut sync {
        ack.addr = osc_contract::SYNC_ACK.to_string();
        ack.args.remove(0);
    }
    Ok(ClientSync::Kept(
        rosc::encoder::encode(&sync).map_err(std::io::Error::other)?,
    ))
}

/// The engine's packets to the client, as they come; a sync's
/// acknowledgement releases what it stands for ([`Order`]).
fn copy_back(
    mut engine: TcpStream,
    mut writer: TlsWriter,
    order: &Mutex<Order>,
    peer: &StreamPeer,
) {
    while let Ok(Some(packet)) = read_frame(&mut engine, STREAM_PACKET_MAX) {
        let sent = if is_address(&packet, osc_contract::SYNC_ACK) {
            let released = match super::decode::decode_datagram(&packet) {
                Ok((_, OscPacket::Message(mut ack))) => match ack.args.first() {
                    Some(OscType::Int(number)) => {
                        let number = *number;
                        order.lock().unwrap().ack(number).map(|released| {
                            ack.args.remove(0);
                            (released, ack)
                        })
                    }
                    _ => None,
                },
                _ => None,
            };
            // Every sync the engine gets on this connection is the relay's:
            // an acknowledgement it cannot place means the two disagree.
            let Some((released, mut ack)) = released else {
                log::warn!(
                    "remote control: relayed client tcp#{}: an acknowledgement the relay did \
                     not ask for; session ended",
                    peer.id()
                );
                break;
            };
            // The last is the sync acknowledged; a client's sync before it
            // went unacknowledged by the engine, and stays so.
            let last = released.len() - 1;
            released
                .into_iter()
                .enumerate()
                .try_for_each(|(at, pending)| match pending {
                    Pending::Answer(answer) => writer.write_all(&answer),
                    Pending::Client(None) if at == last => {
                        framed(osc_contract::SYNC_ACK, std::mem::take(&mut ack.args))
                            .and_then(|framed| writer.write_all(&framed))
                    }
                    // The acknowledgement the engine would have sent; one
                    // past the packet bound is dropped, as the engine drops
                    // its own.
                    Pending::Client(Some(ack)) if at == last => match frame(&ack) {
                        Ok(framed) => writer.write_all(&framed),
                        Err(_) => Ok(()),
                    },
                    Pending::Client(_) => Ok(()),
                })
        } else {
            frame(&packet).and_then(|framed| writer.write_all(&framed))
        };
        if sent.is_err() {
            break;
        }
    }
    // The engine ended the session (it is leaving the port), or the client
    // stopped reading: the client's connection goes too.
    peer.close();
}

#[cfg(test)]
mod tests {
    use super::*;
    use renderer::test_support::fixture_control;

    fn encode(addr: &str, args: Vec<OscType>) -> Vec<u8> {
        rosc::encoder::encode(&OscPacket::Message(OscMessage {
            addr: addr.to_string(),
            args,
        }))
        .unwrap()
    }

    fn s(text: &str) -> OscType {
        OscType::String(text.to_string())
    }

    fn checks() -> RelayChecks {
        RelayChecks {
            control: Some(fixture_control()),
            host: None,
        }
    }

    fn refused(verdict: &Verdict) -> bool {
        matches!(verdict, Verdict::Refuse(_))
    }

    fn dropped(verdict: &Verdict) -> bool {
        *verdict == Verdict::Drop
    }

    /// The relay refuses what `remote_policy` refuses each role, before the
    /// engine is asked, and lets the rest go to the engine's own check.
    #[test]
    fn the_relay_refuses_what_the_role_may_not_send() {
        let checks = checks();
        let gain = encode(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.5)]);
        let save = encode(osc_contract::CONTROL_SAVE_CONFIG, vec![]);
        let bridge = encode(osc_contract::CONTROL_RENDER_BRIDGE_PATH, vec![s("/x.so")]);
        let clip = encode(
            osc_contract::CONTROL_OBJECT_TEST_CLIP,
            vec![s("/etc/passwd")],
        );
        let refresh = encode(osc_contract::CONTROL_STATE_REFRESH, vec![]);
        let register = encode(osc_contract::REGISTER, vec![]);
        let tracking = encode("/android/rotationvector", vec![OscType::Float(0.0)]);

        let viewer = |p: &[u8]| check(p, Role::Viewer, &checks);
        assert!(refused(&viewer(&gain)));
        assert!(dropped(&viewer(&tracking)), "a viewer moves no head");
        assert_eq!(viewer(&refresh), Verdict::Forward);
        assert_eq!(viewer(&register), Verdict::Forward);

        let operator = |p: &[u8]| check(p, Role::Operator, &checks);
        assert_eq!(operator(&gain), Verdict::Forward);
        assert_eq!(operator(&tracking), Verdict::Forward);
        assert!(refused(&operator(&save)));

        let admin = |p: &[u8]| check(p, Role::Admin, &checks);
        assert_eq!(admin(&save), Verdict::Forward);
        assert!(refused(&admin(&bridge)));
        assert!(refused(&admin(&clip)), "no path on the engine's machine");

        for role in [Role::Viewer, Role::Operator, Role::Admin] {
            for pairing in [
                encode(osc_contract::PAIR_BEGIN, vec![s("x"), s("admin")]),
                encode(osc_contract::PAIR_LIST, vec![]),
                encode(osc_contract::PAIR_REVOKE, vec![s("x")]),
                encode(
                    osc_contract::PAIR_WITHDRAW,
                    vec![s("x"), s("ABCD-EFGH-JKLM")],
                ),
                encode(
                    osc_contract::PAIR_WITHDRAW,
                    vec![s("x"), s("code"), OscType::Int(3)],
                ),
            ] {
                assert_eq!(check(&pairing, role, &checks), Verdict::Pairing);
            }
            // A client never speaks for the relay, nor for a standby.
            for relay in [
                encode(osc_contract::RELAY_SESSION, vec![s("admin"), s("x")]),
                encode(osc_contract::RELAY_SESSION_REVOKED, vec![]),
                encode(
                    osc_contract::YIELD_RESUME_PORT,
                    vec![OscType::Int(40001), OscType::Int(9031)],
                ),
            ] {
                assert!(dropped(&check(&relay, role, &checks)), "{role:?}");
            }
            assert!(matches!(
                check(b"\x00garbage", role, &checks),
                Verdict::Undecodable(_)
            ));
        }
    }

    /// A bundle goes on only when all it holds would, nested ones included;
    /// a viewer sends none.
    #[test]
    fn a_bundle_goes_on_only_whole() {
        let checks = checks();
        let bundle = |content: Vec<OscPacket>| {
            rosc::encoder::encode(&OscPacket::Bundle(rosc::OscBundle {
                timetag: rosc::OscTime {
                    seconds: 0,
                    fractional: 1,
                },
                content,
            }))
            .unwrap()
        };
        let message = |addr: &str, args: Vec<OscType>| {
            OscPacket::Message(OscMessage {
                addr: addr.to_string(),
                args,
            })
        };
        let gain = message(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.5)]);
        let bridge = message(osc_contract::CONTROL_RENDER_BRIDGE_PATH, vec![s("/x.so")]);
        let pair = message(osc_contract::PAIR_BEGIN, vec![s("x"), s("admin")]);

        let fine = bundle(vec![gain.clone(), gain.clone()]);
        assert_eq!(check(&fine, Role::Admin, &checks), Verdict::Forward);
        assert!(dropped(&check(&fine, Role::Viewer, &checks)));
        let hidden = bundle(vec![
            gain.clone(),
            OscPacket::Bundle(rosc::OscBundle {
                timetag: rosc::OscTime {
                    seconds: 0,
                    fractional: 1,
                },
                content: vec![bridge],
            }),
        ]);
        assert!(dropped(&check(&hidden, Role::Admin, &checks)));
        let withdraw = message(osc_contract::PAIR_WITHDRAW, vec![s("x"), s("code")]);
        for pair in [pair, withdraw] {
            assert!(
                dropped(&check(
                    &bundle(vec![gain.clone(), pair]),
                    Role::Admin,
                    &checks
                )),
                "pairing inside a bundle is dropped, not answered"
            );
        }
        for relay in [
            message(osc_contract::RELAY_SESSION, vec![s("admin"), s("x")]),
            message(osc_contract::RELAY_SESSION_REVOKED, vec![OscType::Long(1)]),
        ] {
            assert!(
                dropped(&check(
                    &bundle(vec![gain.clone(), relay]),
                    Role::Admin,
                    &checks
                )),
                "a client never speaks for the relay, in a bundle either"
            );
        }
    }

    /// A guarded bundle's controls are each checked as if they came alone:
    /// what the role may not send is taken out and answered, and the rest
    /// goes on behind the guard. One that is not well formed, which the
    /// engine refuses whole, is refused here, wherever its guard is.
    #[test]
    fn a_guarded_bundle_is_checked_control_by_control() {
        use crate::osc::guard::tests::bundle;
        let checks = checks();
        let message = |addr: &str, args: Vec<OscType>| {
            OscPacket::Message(OscMessage {
                addr: addr.to_string(),
                args,
            })
        };
        let guard = || {
            message(
                osc_contract::CONTROL_GUARD,
                vec![OscType::Int(1), OscType::Int(2)],
            )
        };
        let gain = || message(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.5)]);
        let save = || message(osc_contract::CONTROL_SAVE_CONFIG, vec![]);
        let bridge = || message(osc_contract::CONTROL_RENDER_BRIDGE_PATH, vec![s("/x.so")]);
        let split = |packet: Vec<u8>, role| match check(&packet, role, &checks) {
            Verdict::Guarded { packet, refused } => {
                let refused: Vec<_> = refused.into_iter().map(|r| (r.address, r.code)).collect();
                (packet, refused)
            }
            other => panic!("{other:?}"),
        };
        let not_allowed = |addr: &str| (addr.to_string(), osc_contract::CONTROL_ERROR_NOT_ALLOWED);

        let fine = bundle(vec![guard(), gain(), save()]);
        assert_eq!(check(&fine, Role::Admin, &checks), Verdict::Forward);
        assert_eq!(
            split(fine, Role::Operator),
            (
                bundle(vec![guard(), gain()]),
                vec![not_allowed(osc_contract::CONTROL_SAVE_CONFIG)]
            )
        );
        assert_eq!(
            split(bundle(vec![guard(), bridge(), gain()]), Role::Admin),
            (
                bundle(vec![guard(), gain()]),
                vec![not_allowed(osc_contract::CONTROL_RENDER_BRIDGE_PATH)]
            )
        );
        // A viewer's guard still goes on: the engine says when it is stale.
        assert_eq!(
            split(bundle(vec![guard(), gain()]), Role::Viewer),
            (
                bundle(vec![guard()]),
                vec![not_allowed(osc_contract::CONTROL_GAIN)]
            )
        );

        let nested = OscPacket::Bundle(rosc::OscBundle {
            timetag: rosc::OscTime {
                seconds: 0,
                fractional: 1,
            },
            content: vec![bridge()],
        });
        let mut cut_short = bundle(vec![guard(), gain(), bridge()]);
        cut_short.truncate(cut_short.len() - 4);
        for malformed in [
            bundle(vec![gain(), guard(), bridge()]),
            bundle(vec![guard(), gain(), nested]),
            bundle(vec![guard(), message(osc_contract::PAIR_LIST, vec![])]),
            bundle(vec![
                guard(),
                message(osc_contract::RELAY_SESSION_REVOKED, vec![]),
            ]),
            cut_short,
        ] {
            match check(&malformed, Role::Admin, &checks) {
                Verdict::Refuse(refusal) => {
                    assert_eq!(refusal.address, osc_contract::CONTROL_GUARD);
                    assert_eq!(refusal.code, osc_contract::CONTROL_ERROR_INVALID_ARGUMENTS);
                }
                other => panic!("{other:?}"),
            }
        }
        // Alone, for the engine to refuse, whoever sends it.
        let alone = encode(
            osc_contract::CONTROL_GUARD,
            vec![OscType::Int(1), OscType::Int(2)],
        );
        for role in [Role::Viewer, Role::Operator, Role::Admin] {
            assert_eq!(check(&alone, role, &checks), Verdict::Forward);
        }
    }

    /// Without the engine's controls the relay cannot run the path checks:
    /// it lets on only what a viewer may send.
    #[test]
    fn without_controls_only_a_viewers_controls_go_on() {
        let none = RelayChecks::default();
        let gain = encode(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.5)]);
        let refresh = encode(osc_contract::CONTROL_STATE_REFRESH, vec![]);
        for role in [Role::Operator, Role::Admin] {
            assert!(refused(&check(&gain, role, &none)));
            assert_eq!(check(&refresh, role, &none), Verdict::Forward);
        }
    }

    /// An acknowledgement releases what its sync stands for, with every
    /// answer before it whose own acknowledgement never came; a client's
    /// sync the engine never acknowledged stays unacknowledged.
    #[test]
    fn an_acknowledgement_releases_what_went_before_it_in_order() {
        let client_sync = || Pending::Client(None);
        let mut order = Order::default();
        let a = order.push(Pending::Answer(b"a".to_vec())).unwrap();
        let lost = order.push(client_sync()).unwrap();
        let b = order.push(Pending::Answer(b"b".to_vec())).unwrap();
        let client = order.push(client_sync()).unwrap();
        assert_ne!(a, lost);
        let released = order.ack(client).unwrap();
        let kinds: Vec<Option<&[u8]>> = released
            .iter()
            .map(|p| match p {
                Pending::Answer(answer) => Some(answer.as_slice()),
                Pending::Client { .. } => None,
            })
            .collect();
        assert_eq!(kinds, [Some(&b"a"[..]), None, Some(&b"b"[..]), None]);
        assert!(order.ack(b).is_none(), "released once");
        assert!(
            order.ack(12345).is_none(),
            "an acknowledgement nobody asked for"
        );
    }

    /// The answers and client syncs waiting for the engine are bounded, in
    /// number and in bytes; what an acknowledgement releases makes room
    /// again.
    #[test]
    fn the_answers_waiting_are_bounded() {
        let client_sync = |bytes: usize| Pending::Client((bytes > 0).then(|| vec![0; bytes]));
        let mut order = Order::default();
        for _ in 0..MAX_PENDING {
            assert!(order.push(client_sync(0)).is_some());
        }
        assert!(order.push(client_sync(0)).is_none());

        let mut order = Order::default();
        let big = MAX_PENDING_BYTES / 4;
        let mut numbers = Vec::new();
        for _ in 0..4 {
            numbers.push(order.push(Pending::Answer(vec![0; big])).unwrap());
        }
        assert!(order.push(Pending::Answer(vec![0; 1])).is_none(), "full");
        assert!(
            order.push(client_sync(0)).is_some(),
            "a sync with nothing to keep takes no bytes"
        );
        assert!(
            order.push(client_sync(1)).is_none(),
            "the arguments the relay keeps count"
        );
        order.ack(numbers[1]).unwrap();
        assert!(order.push(Pending::Answer(vec![0; big])).is_some());
    }

    /// A client's sync is numbered and sent on with its arguments up to the
    /// largest whose acknowledgement fits the packet bound; past it the
    /// relay keeps the acknowledgement the engine would have sent, encoded
    /// as the engine encodes it.
    #[test]
    fn a_sync_is_numbered_up_to_the_packet_bound() {
        // `/omniphony/sync/ack`, the type tags `,ib`, the number and the
        // blob's length: 32 bytes besides the blob.
        let largest = STREAM_PACKET_MAX - 32;
        assert!(matches!(
            numbered_client_sync(vec![OscType::Blob(vec![1; largest])]).unwrap(),
            ClientSync::Numbered(_)
        ));
        let blob = vec![OscType::Blob(vec![1; largest + 4])];
        let ClientSync::Kept(ack) = numbered_client_sync(blob.clone()).unwrap() else {
            panic!("numbered past the bound");
        };
        assert_eq!(ack, encode(osc_contract::SYNC_ACK, blob));
        assert!(frame(&ack).is_ok(), "as the engine would send it");
    }

    /// A refusal's answer is small however large the refused packet was.
    #[test]
    fn a_refusal_echoes_a_bounded_address() {
        let checks = checks();
        let long = format!("/omniphony/control/{}", "é".repeat(300_000));
        let packet = encode(&long, vec![]);
        match check(&packet, Role::Viewer, &checks) {
            Verdict::Refuse(Refusal {
                address, reason, ..
            }) => {
                // The engine's bounds, the marker inside them, cut as the
                // engine cuts its own refusals.
                assert!(address.len() <= ECHOED_ADDRESS_MAX, "{}", address.len());
                assert!(reason.len() <= ERROR_MESSAGE_MAX, "{}", reason.len());
                assert_eq!(
                    address,
                    super::super::transport::bounded(&long, ECHOED_ADDRESS_MAX)
                );
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(clip("abc", 8), "abc");
        assert_eq!(clip("éé", 3), "…");
        assert_eq!(clip("ééé", 5), "é…");
    }
}
