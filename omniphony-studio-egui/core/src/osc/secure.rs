//! The client side of the engine's authenticated listener
//! (`docs/remote-control.md`, part B): the stream transport's framed OSC
//! packets inside TLS 1.3, to an engine on another machine.
//!
//! There is no certificate authority. The engine makes its own certificate;
//! this client learns its fingerprint (`sha384:<hex>`) when it is paired (from the
//! pairing link, typed or scanned on the engine's machine) and accepts no
//! other afterwards. A pairing exchanges a one-time code for a token of this
//! client's own, which opens every later connection.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rosc::{OscMessage, OscPacket, OscType};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};

use crate::osc_contract::{self, stream};

/// A connection is opened, and the engine answers who we are, within this.
const PATIENCE: Duration = Duration::from_secs(5);
/// The engine's answers before the session: an address and a short string.
const ANSWER_MAX: usize = 4096;

/// An engine this Studio is paired with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pairing {
    /// The host as the user gave it (a name or an address).
    pub host: String,
    /// The authenticated listener's port.
    pub port: u16,
    /// The digest of the engine's certificate, with its algorithm:
    /// `<digest>:<lowercase hex>` (`sha384` today).
    pub fingerprint: String,
    /// This client's token. A credential: the file that holds it is
    /// owner-only, and it is never logged.
    pub token: String,
    /// The name the engine knows this client by.
    #[serde(default)]
    pub name: String,
    /// What the engine lets this client do: `viewer`, `operator`, `admin`.
    #[serde(default)]
    pub role: String,
}

/// What a pairing link carries:
/// `omniphony://host:port/?fp=<algorithm>:<hex>&code=<code>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingLink {
    pub host: String,
    pub port: u16,
    pub fingerprint: String,
    pub code: String,
}

impl PairingLink {
    /// Read a link as `orender pair` prints it. `Err` says what is wrong
    /// with it, for the user.
    pub fn parse(link: &str) -> Result<Self, String> {
        let rest = link
            .trim()
            .strip_prefix("omniphony://")
            .ok_or("a pairing link starts with omniphony://")?;
        let (authority, query) = rest.split_once('?').ok_or("the link has no code")?;
        let authority = authority.trim_end_matches('/');
        let (host, port) = authority.rsplit_once(':').ok_or("the link has no port")?;
        let port: u16 = port.parse().map_err(|_| "the link's port is not a port")?;
        let host = host.trim_matches(['[', ']']).to_string();
        if host.is_empty() || port == 0 {
            return Err("the link names no engine".into());
        }
        let mut fingerprint = None;
        let mut code = None;
        for pair in query.split('&') {
            match pair.split_once('=') {
                Some(("fp", value)) => fingerprint = Some(value.trim().to_ascii_lowercase()),
                Some(("code", value)) => code = Some(value.trim().to_ascii_uppercase()),
                _ => {}
            }
        }
        let fingerprint = fingerprint.ok_or("the link has no certificate fingerprint")?;
        if !well_formed_digest(&fingerprint) {
            return Err(
                "the link's certificate fingerprint is not one this Studio can check \
                 (a link from an engine of another version?)"
                    .into(),
            );
        }
        let code = code
            .filter(|code| !code.is_empty())
            .ok_or("the link has no code")?;
        Ok(Self {
            host,
            port,
            fingerprint,
            code,
        })
    }
}

/// The engines this Studio is paired with, and what the listener last learnt
/// from the one it talks to. Shared between the listener, which reads it to
/// connect, and the host, which changes it and writes it to disk.
#[derive(Default)]
pub struct Remote {
    pairings: Mutex<Vec<(SocketAddr, Pairing)>>,
    session: Mutex<Session>,
    /// Advances each time a pairing is forgotten: an authenticated stream
    /// opened before carries none of its authority any more (see
    /// [`Authority`]).
    forgotten: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Engines that were paired (`OscConfig::paired_targets`): one without
    /// a pairing here is held offline, never reached in the clear.
    secure_only: Mutex<Vec<SocketAddr>>,
}

/// What an authenticated stream holds its authority from: the pairings as
/// they were when it was opened. Once one is forgotten it is revoked, and
/// the stream sends nothing more.
#[derive(Clone)]
pub(super) struct Authority {
    forgotten: std::sync::Arc<std::sync::atomic::AtomicU64>,
    at: u64,
}

impl Authority {
    pub(super) fn revoked(&self) -> bool {
        self.forgotten.load(std::sync::atomic::Ordering::Acquire) != self.at
    }
}

/// The authenticated session's state, for the UI.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Session {
    /// The role the engine admitted this client with, while connected.
    pub role: Option<String>,
    /// Why the last connection was not made.
    pub error: Option<String>,
}

impl Remote {
    /// The pairing for the engine at `target`, if there is one.
    pub fn pairing_for(&self, target: SocketAddr) -> Option<Pairing> {
        self.pairings
            .lock()
            .unwrap()
            .iter()
            .find(|(addr, _)| *addr == target)
            .map(|(_, pairing)| pairing.clone())
    }

    /// Keep `pairing` for the engine at `addr`, in place of any other for it.
    pub fn insert(&self, addr: SocketAddr, pairing: Pairing) {
        let mut pairings = self.pairings.lock().unwrap();
        pairings.retain(|(known, _)| *known != addr);
        pairings.push((addr, pairing));
    }

    /// Forget the pairing with the engine at `addr`.
    pub fn remove(&self, addr: SocketAddr) -> bool {
        let mut pairings = self.pairings.lock().unwrap();
        let before = pairings.len();
        pairings.retain(|(known, _)| *known != addr);
        let removed = pairings.len() != before;
        if removed {
            // Under the lock: no stream is opened from the pairing after it
            // is gone and still counted before.
            self.forgotten
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        removed
    }

    /// The authority a stream opened now holds, to be taken before its
    /// pairing is read: a pairing forgotten meanwhile revokes it at once.
    pub(super) fn authority(&self) -> Authority {
        Authority {
            forgotten: std::sync::Arc::clone(&self.forgotten),
            at: self.forgotten.load(std::sync::atomic::Ordering::Acquire),
        }
    }

    pub fn all(&self) -> Vec<Pairing> {
        let pairings = self.pairings.lock().unwrap();
        pairings.iter().map(|(_, p)| p.clone()).collect()
    }

    /// Every pairing with the address it is kept under.
    pub fn entries(&self) -> Vec<(SocketAddr, Pairing)> {
        self.pairings.lock().unwrap().clone()
    }

    /// The engine paired as `host:port` is now at `addr`. True when that
    /// moved a pairing.
    /// `Ok(true)` when the pairing moved, `Ok(false)` when there was none
    /// to move. `Err` when another engine's pairing is kept at `addr`: the
    /// name now leads to an engine this Studio holds another pin and token
    /// for, and connecting would use them for the wrong engine.
    pub fn rekey(&self, host: &str, port: u16, addr: SocketAddr) -> Result<bool, String> {
        // As records match names: case and IPv6 brackets aside.
        let same = |pairing: &Pairing| {
            crate::host::config::same_engine_name(&pairing.host, pairing.port, host, port)
        };
        let mut pairings = self.pairings.lock().unwrap();
        let Some(at) = pairings
            .iter()
            .position(|(known, pairing)| *known != addr && same(pairing))
        else {
            return Ok(false);
        };
        if let Some((_, there)) = pairings.iter().find(|(known, _)| *known == addr) {
            return if same(there) {
                Ok(false)
            } else {
                Err(format!(
                    "{host} now resolves to {addr}, where the paired engine {}:{} is kept: \
                     forget one of the two pairings first",
                    there.host, there.port
                ))
            };
        }
        pairings[at].0 = addr;
        Ok(true)
    }

    /// Hold `target` to its authenticated connection, even without a
    /// pairing for it. Only [`release`](Self::release) lifts it.
    pub fn hold(&self, target: SocketAddr) {
        let mut held = self.secure_only.lock().unwrap();
        if !held.contains(&target) {
            held.push(target);
        }
    }

    /// `target` may be reached without authentication again (Forget).
    pub fn release(&self, target: SocketAddr) {
        self.secure_only
            .lock()
            .unwrap()
            .retain(|held| *held != target);
    }

    /// Whether `target` was paired: without its pairing, nothing in the clear.
    pub fn secure_only(&self, target: SocketAddr) -> bool {
        self.secure_only.lock().unwrap().contains(&target)
    }

    pub fn session(&self) -> Session {
        self.session.lock().unwrap().clone()
    }

    /// Not talking to a paired engine: nothing to report.
    pub(super) fn clear_session(&self) {
        let mut session = self.session.lock().unwrap();
        if session.role.is_some() || session.error.is_some() {
            *session = Session::default();
        }
    }

    pub(crate) fn set_session(&self, session: Session) {
        *self.session.lock().unwrap() = session;
    }
}

/// What a connection to an engine negotiates (`docs/crypto-inventory.md`
/// in the repository): the hybrid post-quantum key exchange first, so that
/// traffic recorded today is not readable by whoever later breaks either
/// half; then the classical groups for an engine that has not got it, the
/// 384-bit curve before the 256-bit ones. A TLS server takes the first group
/// of its client's list that it has, so this order is the one that counts.
/// The one suite is AES-256-GCM with SHA-384: TLS 1.3 ties ChaCha20-Poly1305
/// to SHA-256, and its 128-bit suite is out.
///
/// The engine's `osc::tls::provider` is the same list: change them together.
fn provider() -> Arc<CryptoProvider> {
    use rustls::crypto::aws_lc_rs::{self as backend, cipher_suite, kx_group};
    Arc::new(CryptoProvider {
        cipher_suites: vec![cipher_suite::TLS13_AES_256_GCM_SHA384],
        kx_groups: vec![
            kx_group::X25519MLKEM768,
            kx_group::SECP384R1,
            kx_group::X25519,
            kx_group::SECP256R1,
        ],
        ..backend::default_provider()
    })
}

/// The digests a fingerprint may name. The engine writes the algorithm in
/// front of the value, so it can move to another of them without the link
/// or the kept pairings changing shape.
fn digest_algorithm(name: &str) -> Option<&'static aws_lc_rs::digest::Algorithm> {
    match name {
        "sha384" => Some(&aws_lc_rs::digest::SHA384),
        "sha512" => Some(&aws_lc_rs::digest::SHA512),
        _ => None,
    }
}

/// `bytes` hashed with the algorithm `name`, as `<name>:<lowercase hex>`.
fn labelled_digest(name: &str, bytes: &[u8]) -> Option<String> {
    let digest = aws_lc_rs::digest::digest(digest_algorithm(name)?, bytes);
    let hex: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    Some(format!("{name}:{hex}"))
}

/// Whether `labelled` is a digest this Studio can check: a known algorithm
/// and that algorithm's length in lowercase hex.
fn well_formed_digest(labelled: &str) -> bool {
    labelled.split_once(':').is_some_and(|(name, value)| {
        digest_algorithm(name).is_some_and(|algorithm| {
            value.len() == algorithm.output_len() * 2
                && value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    })
}

/// Whether `bytes` hash to `labelled`, with the algorithm it names.
fn digest_matches(labelled: &str, bytes: &[u8]) -> bool {
    labelled
        .split_once(':')
        .and_then(|(name, _)| labelled_digest(name, bytes))
        .is_some_and(|computed| computed == labelled)
}

/// Trusts the one certificate whose digest is the pinned fingerprint.
#[derive(Debug)]
struct Pinned {
    fingerprint: String,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if digest_matches(&self.fingerprint, end_entity.as_ref()) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "this is not the engine that was paired (another certificate)".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 only".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

type Shared = Arc<Mutex<ClientConnection>>;

fn flush(conn: &mut ClientConnection, out: &mut TcpStream) -> io::Result<()> {
    while conn.wants_write() {
        conn.write_tls(out)?;
    }
    Ok(())
}

/// The receiving half of an encrypted connection. The two halves share one
/// TLS state behind a lock that is never held across a blocking read, so the
/// reader thread waiting on a quiet engine does not hold up a send.
pub(super) struct TlsReader {
    conn: Shared,
    socket: TcpStream,
    out: TcpStream,
    raw: Vec<u8>,
    /// The part of `raw` read from the socket and not yet taken by TLS.
    held: std::ops::Range<usize>,
}

impl Read for TlsReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            {
                let mut conn = self.conn.lock().unwrap();
                match conn.reader().read(buf) {
                    Ok(read) => return Ok(read),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
            }
            // Ciphertext is given to TLS only once the plaintext it already
            // holds has been read: a record at a time, what is left kept for
            // the next turn. Feeding it all at once would overflow TLS's
            // plaintext buffer with a large message.
            if self.held.is_empty() {
                let read = self.socket.read(&mut self.raw)?;
                if read == 0 {
                    return Ok(0);
                }
                self.held = 0..read;
            }
            let mut conn = self.conn.lock().unwrap();
            let mut input = &self.raw[self.held.clone()];
            let taken = conn.read_tls(&mut input)?;
            self.held.start += taken;
            conn.process_new_packets().map_err(io::Error::other)?;
            flush(&mut conn, &mut self.out)?;
        }
    }
}

/// The sending half.
pub(super) struct TlsWriter {
    conn: Shared,
    out: TcpStream,
}

impl Write for TlsWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut conn = self.conn.lock().unwrap();
        let written = conn.writer().write(buf)?;
        flush(&mut conn, &mut self.out)?;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut conn = self.conn.lock().unwrap();
        flush(&mut conn, &mut self.out)
    }
}

/// Open the encrypted connection to the engine at `target`, which must
/// present the certificate `fingerprint` names.
fn open(target: SocketAddr, fingerprint: &str) -> io::Result<(TcpStream, TlsReader, TlsWriter)> {
    if !well_formed_digest(&fingerprint.to_ascii_lowercase()) {
        return Err(io::Error::other(
            "this pairing's certificate fingerprint is not one this Studio can check; \
             pair with the engine again",
        ));
    }
    let provider = provider();
    let config = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned {
            fingerprint: fingerprint.to_ascii_lowercase(),
            provider,
        }))
        .with_no_client_auth();
    // The name is not what is checked (the fingerprint is): the address does.
    let mut conn = ClientConnection::new(Arc::new(config), ServerName::from(target.ip()))
        .map_err(io::Error::other)?;
    let stream = TcpStream::connect_timeout(&target, PATIENCE)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(PATIENCE))?;
    stream.set_write_timeout(Some(PATIENCE))?;
    let mut io = stream.try_clone()?;
    while conn.is_handshaking() {
        conn.complete_io(&mut io)?;
    }
    let conn: Shared = Arc::new(Mutex::new(conn));
    Ok((
        stream.try_clone()?,
        TlsReader {
            conn: Arc::clone(&conn),
            socket: stream.try_clone()?,
            out: stream.try_clone()?,
            raw: vec![0u8; 16 * 1024],
            held: 0..0,
        },
        TlsWriter { conn, out: stream },
    ))
}

fn write_message(out: &mut impl Write, addr: &str, arg: &str) -> io::Result<()> {
    let packet = rosc::encoder::encode(&OscPacket::Message(OscMessage {
        addr: addr.to_string(),
        args: vec![OscType::String(arg.to_string())],
    }))
    .map_err(io::Error::other)?;
    out.write_all(&stream::frame(&packet)?)?;
    out.flush()
}

fn read_message(reader: &mut impl Read) -> Result<OscMessage, String> {
    let packet = stream::read_frame(reader, ANSWER_MAX)
        .map_err(|e| format!("the engine did not answer: {e}"))?
        .ok_or("the engine closed the connection")?;
    // Behind the listener's bound on nesting: a deep one would overflow
    // the stack before anything is checked.
    match super::decode_datagram(&packet) {
        Ok(OscPacket::Message(message)) => Ok(message),
        _ => Err("the engine's answer is not an OSC message".into()),
    }
}

fn text(message: &OscMessage, index: usize) -> String {
    match message.args.get(index) {
        Some(OscType::String(text)) => text.clone(),
        _ => String::new(),
    }
}

/// The engine's word for a refusal, in the user's. `unknown` is what
/// `not_recognised` means for what was presented: a token or a code.
fn refusal(reason: &str, unknown: &str) -> String {
    match reason {
        "not_recognised" => unknown.to_string(),
        "locked_out" => "too many failed attempts from this machine: wait a minute".into(),
        "not_saved" => {
            "the engine could not save the pairing: the code still works, try again".into()
        }
        "full" => {
            "the engine keeps no more clients: revoke one there, then use the code again".into()
        }
        other => format!("the engine refused the connection ({other})"),
    }
}

const TOKEN_UNKNOWN: &str = "the engine no longer knows this Studio (revoked?): pair it again";
const CODE_UNKNOWN: &str = "the code is wrong, was already used, or has expired";

/// Whether `error`, from [`connect`], is the engine saying it no longer
/// knows this pairing's token: retrying it can only count as more failed
/// attempts, and lock this machine's address out on the engine.
pub(super) fn is_token_unknown(error: &str) -> bool {
    error == TOKEN_UNKNOWN
}

/// The admission the engine sends once it knows the client: its role, and
/// the name it was paired under.
fn admission(reader: &mut impl Read, unknown: &str) -> Result<(String, String), String> {
    let message = read_message(reader)?;
    match message.addr.as_str() {
        osc_contract::AUTH_OK => Ok((text(&message, 0), text(&message, 1))),
        osc_contract::AUTH_REFUSED => Err(refusal(&text(&message, 0), unknown)),
        other => Err(format!("the engine answered {other} to the authentication")),
    }
}

/// An authenticated connection: the socket (to shut it down), its two
/// halves, and the role the engine gave.
pub(super) struct Admitted {
    pub(super) socket: TcpStream,
    pub(super) reader: TlsReader,
    pub(super) writer: TlsWriter,
    pub(super) role: String,
}

impl Admitted {
    /// How long a send may take, on every handle that sends (see
    /// [`connect`]: each has its own timeouts on Windows).
    pub(super) fn set_write_timeout(&self, write: Option<Duration>) -> io::Result<()> {
        self.socket.set_write_timeout(write)?;
        self.reader.out.set_write_timeout(write)?;
        self.writer.out.set_write_timeout(write)
    }
}

/// Connect to the engine at `target` as the client `pairing` names.
pub(super) fn connect(target: SocketAddr, pairing: &Pairing) -> Result<Admitted, String> {
    let (socket, mut reader, mut writer) =
        open(target, &pairing.fingerprint).map_err(|e| format!("{target}: {e}"))?;
    write_message(&mut writer, osc_contract::AUTH, &pairing.token)
        .map_err(|e| format!("{target}: {e}"))?;
    let (role, _) = admission(&mut reader, TOKEN_UNKNOWN)?;
    // Admitted: a quiet engine is no longer a failed connection. On every
    // handle that reads: the halves hold duplicates of the socket, and a
    // duplicate keeps its own timeouts on Windows.
    socket.set_read_timeout(None).map_err(|e| e.to_string())?;
    reader
        .socket
        .set_read_timeout(None)
        .map_err(|e| e.to_string())?;
    Ok(Admitted {
        socket,
        reader,
        writer,
        role,
    })
}

/// Exchange the link's one-time code for a pairing with the engine at
/// `target` (the link's host, resolved). The connection is closed after:
/// the listener opens its own with the token.
pub fn pair(target: SocketAddr, link: &PairingLink) -> Result<Pairing, String> {
    let (socket, mut reader, mut writer) =
        open(target, &link.fingerprint).map_err(|e| format!("{target}: {e}"))?;
    write_message(&mut writer, osc_contract::PAIR, &link.code)
        .map_err(|e| format!("{target}: {e}"))?;
    let first = read_message(&mut reader)?;
    let token = match first.addr.as_str() {
        osc_contract::PAIR_TOKEN => text(&first, 0),
        osc_contract::AUTH_REFUSED => return Err(refusal(&text(&first, 0), CODE_UNKNOWN)),
        other => return Err(format!("the engine answered {other} to the pairing")),
    };
    if token.is_empty() {
        return Err("the engine sent no token".into());
    }
    let (role, name) = admission(&mut reader, CODE_UNKNOWN)?;
    let _ = socket.shutdown(std::net::Shutdown::Both);
    Ok(Pairing {
        host: link.host.clone(),
        port: link.port,
        fingerprint: link.fingerprint.clone(),
        token,
        name,
        role,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A stream's authority goes with its pairing: forgetting it (and only
    /// a removal that happened) revokes what was taken before.
    #[test]
    fn forgetting_a_pairing_revokes_its_streams() {
        let remote = Remote::default();
        let addr: SocketAddr = "127.0.0.1:9443".parse().unwrap();
        let authority = remote.authority();
        assert!(!remote.remove(addr));
        assert!(!authority.revoked(), "nothing was forgotten");
        remote.insert(
            addr,
            Pairing {
                host: "127.0.0.1".into(),
                port: 9443,
                fingerprint: format!("sha384:{}", "0".repeat(96)),
                token: "t".into(),
                name: "studio".into(),
                role: "admin".into(),
            },
        );
        let authority = remote.authority();
        assert!(remote.remove(addr));
        assert!(authority.revoked());
        assert!(!remote.authority().revoked(), "a stream opened after");
    }

    #[test]
    fn a_link_is_read_as_orender_prints_it() {
        // Whatever digest the engine names, among those this Studio has.
        let sha512 = format!("sha512:{}", "cd".repeat(64));
        assert_eq!(
            PairingLink::parse(&format!("omniphony://h:1/?fp={sha512}&code=x"))
                .unwrap()
                .fingerprint,
            sha512
        );
        let fp = format!("sha384:{}", "ab".repeat(48));
        let link = PairingLink::parse(&format!(
            " omniphony://htpc.local:9443/?fp={}&code=abcd-efgh-jklm ",
            fp.to_uppercase()
        ))
        .unwrap();
        assert_eq!(
            link,
            PairingLink {
                host: "htpc.local".into(),
                port: 9443,
                fingerprint: fp.clone(),
                code: "ABCD-EFGH-JKLM".into(),
            }
        );
        for bad in [
            "http://htpc.local:9443/?fp=ab&code=x",
            "omniphony://htpc.local/?fp=ab&code=x",
            "omniphony://htpc.local:9443/?fp=short&code=x",
            // A bare digest, one of the wrong length, an unknown algorithm.
            &format!("omniphony://htpc.local:9443/?fp={}&code=x", "ab".repeat(48)),
            &format!(
                "omniphony://htpc.local:9443/?fp=sha384:{}&code=x",
                "ab".repeat(32)
            ),
            &format!(
                "omniphony://htpc.local:9443/?fp=md5:{}&code=x",
                "ab".repeat(16)
            ),
            &format!("omniphony://htpc.local:9443/?fp={fp}"),
            &format!("omniphony://:9443/?fp={fp}&code=x"),
        ] {
            assert!(PairingLink::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_pairing_is_kept_per_engine() {
        let remote = Remote::default();
        let addr: SocketAddr = "192.168.1.20:9443".parse().unwrap();
        let pairing = |token: &str| Pairing {
            host: "htpc".into(),
            port: 9443,
            fingerprint: format!("sha384:{}", "ab".repeat(48)),
            token: token.into(),
            name: "studio".into(),
            role: "admin".into(),
        };
        remote.insert(addr, pairing("one"));
        remote.insert(addr, pairing("two"));
        assert_eq!(remote.all().len(), 1);
        assert_eq!(remote.pairing_for(addr).unwrap().token, "two");
        assert!(
            remote
                .pairing_for("192.168.1.20:9000".parse().unwrap())
                .is_none()
        );
        assert!(remote.remove(addr));
        assert!(!remote.remove(addr));
    }

    /// A stand-in for the engine's listener: one certificate, and for each
    /// connection the answer to its first packet.
    pub(in crate::osc) struct Engine {
        pub(in crate::osc) addr: SocketAddr,
        pub(in crate::osc) fingerprint: String,
    }

    pub(in crate::osc) fn engine(connections: usize) -> Engine {
        use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).unwrap();
        let cert = rcgen::CertificateParams::new(vec!["omniphony-engine".to_string()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let fingerprint = labelled_digest("sha384", cert.der()).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .unwrap();
        let config = Arc::new(config);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for _ in 0..connections {
                let Ok((socket, _)) = listener.accept() else {
                    return;
                };
                let conn = rustls::ServerConnection::new(Arc::clone(&config)).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, socket);
                let Ok(first) = read_message(&mut tls) else {
                    continue;
                };
                let secret = text(&first, 0);
                let mut say = |addr: &str, args: &[&str]| {
                    let packet = rosc::encoder::encode(&OscPacket::Message(OscMessage {
                        addr: addr.to_string(),
                        args: args
                            .iter()
                            .map(|a| OscType::String(a.to_string()))
                            .collect(),
                    }))
                    .unwrap();
                    let _ = tls.write_all(&stream::frame(&packet).unwrap());
                    let _ = tls.flush();
                };
                match (first.addr.as_str(), secret.as_str()) {
                    (osc_contract::PAIR, "GOOD-CODE") => {
                        say(osc_contract::PAIR_TOKEN, &["the-token"]);
                        say(osc_contract::AUTH_OK, &["admin", "studio"]);
                    }
                    (osc_contract::AUTH, "the-token") => {
                        say(osc_contract::AUTH_OK, &["admin", "studio"]);
                        // The session: echo one packet back.
                        if let Ok(Some(packet)) = stream::read_frame(&mut tls, ANSWER_MAX) {
                            let _ = tls.write_all(&stream::frame(&packet).unwrap());
                            let _ = tls.flush();
                        }
                    }
                    (osc_contract::AUTH, "kept-token") => {
                        say(osc_contract::AUTH_OK, &["admin", "studio"]);
                        // The session: up until the client ends it.
                        say(osc_contract::HEARTBEAT_ACK, &[]);
                        while let Ok(Some(_)) = stream::read_frame(&mut tls, ANSWER_MAX) {}
                    }
                    (osc_contract::AUTH, "big-token") => {
                        say(osc_contract::AUTH_OK, &["admin", "studio"]);
                        // A reply far larger than a TLS record.
                        let packet = rosc::encoder::encode(&OscPacket::Message(OscMessage {
                            addr: "/big".to_string(),
                            args: vec![OscType::Blob(big_reply())],
                        }))
                        .unwrap();
                        let _ = tls.write_all(&stream::frame(&packet).unwrap());
                        let _ = tls.flush();
                    }
                    _ => say(osc_contract::AUTH_REFUSED, &["not_recognised"]),
                }
            }
        });
        Engine { addr, fingerprint }
    }

    fn big_reply() -> Vec<u8> {
        (0..600_000u32).map(|i| (i * 7 % 251) as u8).collect()
    }

    /// A message far larger than a TLS record arrives whole, and the
    /// connection stays up for the next.
    #[test]
    fn a_large_reply_crosses_the_connection() {
        let engine = engine(1);
        let pairing = Pairing {
            host: "127.0.0.1".into(),
            port: engine.addr.port(),
            token: "big-token".into(),
            name: "studio".into(),
            role: "admin".into(),
            fingerprint: engine.fingerprint.clone(),
        };
        let mut admitted = connect(engine.addr, &pairing).unwrap();
        let packet = stream::read_frame(&mut admitted.reader, 1 << 20)
            .unwrap()
            .expect("the reply");
        let (_, OscPacket::Message(message)) = rosc::decoder::decode_udp(&packet).unwrap() else {
            panic!("a message")
        };
        assert_eq!(message.args, [OscType::Blob(big_reply())]);
    }

    fn link_to(engine: &Engine, code: &str) -> PairingLink {
        PairingLink {
            host: "127.0.0.1".into(),
            port: engine.addr.port(),
            fingerprint: engine.fingerprint.clone(),
            code: code.into(),
        }
    }

    /// The connection is made with the hybrid post-quantum key exchange
    /// and a 256-bit suite, and a fingerprint is checked with the digest it
    /// names.
    #[test]
    fn the_connection_is_hybrid_and_the_fingerprint_names_its_digest() {
        let engine = engine(3);
        let (socket, reader, writer) = open(engine.addr, &engine.fingerprint).unwrap();
        let certificate = {
            let conn = reader.conn.lock().unwrap();
            assert_eq!(
                conn.negotiated_key_exchange_group().map(|g| g.name()),
                Some(rustls::NamedGroup::X25519MLKEM768)
            );
            assert_eq!(
                conn.negotiated_cipher_suite().map(|s| s.suite()),
                Some(rustls::CipherSuite::TLS13_AES_256_GCM_SHA384)
            );
            conn.peer_certificates().unwrap()[0].as_ref().to_vec()
        };
        // The stand-in engine takes one connection at a time.
        let _ = socket.shutdown(std::net::Shutdown::Both);
        drop((socket, reader, writer));
        // The same certificate under another known digest is the same
        // engine; a bare digest is not checked at all.
        let sha512 = labelled_digest("sha512", &certificate).unwrap();
        assert!(open(engine.addr, &sha512).is_ok());
        let bare = engine.fingerprint.trim_start_matches("sha384:");
        assert!(open(engine.addr, bare).is_err());
        assert!(well_formed_digest(&engine.fingerprint));
        assert!(!well_formed_digest("sha256:00"));
        assert!(!well_formed_digest(&format!("md5:{}", "0".repeat(32))));
    }

    #[test]
    fn a_code_becomes_a_token_that_opens_the_session() {
        let engine = engine(4);
        let pairing = pair(engine.addr, &link_to(&engine, "GOOD-CODE")).unwrap();
        assert_eq!(pairing.token, "the-token");
        assert_eq!(
            (pairing.name.as_str(), pairing.role.as_str()),
            ("studio", "admin")
        );

        let mut admitted = connect(engine.addr, &pairing).unwrap();
        assert_eq!(admitted.role, "admin");
        // Both halves work after the admission.
        admitted.socket.set_read_timeout(Some(PATIENCE)).unwrap();
        write_message(&mut admitted.writer, "/omniphony/register", "x").unwrap();
        assert_eq!(
            read_message(&mut admitted.reader).unwrap().addr,
            "/omniphony/register"
        );

        // A wrong code and a revoked token are told apart from each other.
        let refused = pair(engine.addr, &link_to(&engine, "BAD-CODE")).unwrap_err();
        assert_eq!(refused, CODE_UNKNOWN);
        let revoked = Pairing {
            token: "old".into(),
            ..pairing
        };
        assert_eq!(connect(engine.addr, &revoked).err().unwrap(), TOKEN_UNKNOWN);
    }

    #[test]
    fn another_certificate_is_not_the_paired_engine() {
        let engine = engine(1);
        let mut link = link_to(&engine, "GOOD-CODE");
        link.fingerprint = format!("sha384:{}", "0".repeat(96));
        let error = pair(engine.addr, &link).unwrap_err();
        assert!(error.contains("not the engine that was paired"), "{error}");
    }

    /// Against a real engine: pair with the link in
    /// `OMNIPHONY_TEST_PAIRING_LINK` (from `orender pair --host 127.0.0.1`),
    /// then let the listener connect with the token and take the snapshot.
    /// Run by hand: `cargo test -p omniphony-studio-core -- --ignored
    /// a_real_engine`.
    #[test]
    #[ignore = "needs a running engine and a fresh pairing link"]
    fn a_real_engine_admits_the_listener() {
        use std::sync::atomic::Ordering;
        let link = std::env::var("OMNIPHONY_TEST_PAIRING_LINK").expect("a pairing link");
        let link = PairingLink::parse(&link).unwrap();
        let target = crate::osc::resolve(&format!("{}:{}", link.host, link.port)).unwrap();
        let pairing = pair(target, &link).expect("the engine pairs this client");
        let role = pairing.role.clone();

        let stats = crate::osc::OscStats::new();
        stats.remote.insert(target, pairing);
        let live = Arc::new(Mutex::new(crate::model::live::Live::new(
            crate::model::app_state::AppState::new(Vec::new()),
        )));
        let (_port, _tx, mut worker) = crate::osc::spawn_listener(
            live.clone(),
            Arc::new(|| {}),
            stats.clone(),
            crate::osc::ListenerConfig {
                listen_port: 0,
                register: Some(target),
                metering: false,
                playout_sync: false,
            },
        )
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !(stats.registered.load(Ordering::Relaxed)
            && live.lock().unwrap().app.osc_snapshot_ready)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "no snapshot over the authenticated stream: {:?}",
                stats.remote.session()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(stats.stream_link.load(Ordering::Relaxed));
        assert_eq!(stats.remote.session().role, Some(role));
        worker.shutdown();
    }
}
