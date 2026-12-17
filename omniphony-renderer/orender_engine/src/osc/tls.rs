//! TLS for the authenticated control listener (`docs/remote-control.md`,
//! part B): the same OSC packets and stream framing as the loopback stream
//! transport, inside TLS 1.3 with the engine's own certificate.
//!
//! A connection keeps the reader thread and the writer thread of a plain
//! stream client ([`super::inbound`], [`super::peer`]). They share one
//! `rustls` connection behind a lock, held only while records are processed
//! or produced, never across a blocking read: the reader takes ciphertext
//! from the socket unlocked, then feeds it. Whoever holds the lock writes
//! out what the connection has to send, so records leave in order.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection};

use super::remote_auth::Identity;

/// What the listener negotiates (`docs/crypto-inventory.md`). The key
/// exchange is the hybrid post-quantum group first, so that traffic recorded
/// today is not readable by whoever later breaks either half; the classical
/// groups follow for a client that has not got it. The one suite is
/// AES-256-GCM with SHA-384: TLS 1.3 ties ChaCha20-Poly1305 to SHA-256, and
/// its 128-bit suite is out.
///
/// The list bounds what the engine accepts; it does not order it. A TLS
/// server takes the first group of the *client's* list that it has, so
/// "hybrid first, then the 384-bit curve" is what Studio offers
/// (`osc::secure::provider`), and a third-party client that lists a
/// classical group first gets that group.
///
/// Studio's `osc::secure::provider` is the same list: change them together.
pub(crate) fn provider() -> Arc<CryptoProvider> {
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

/// The engine's TLS configuration: TLS 1.3 only, its one certificate, no
/// client certificate (a client proves itself with its token, inside).
pub(crate) fn server_config(identity: &Identity) -> Result<Arc<ServerConfig>, String> {
    let config = ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("TLS: {e}"))?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(identity.cert_der.clone())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_der.clone())),
        )
        .map_err(|e| format!("TLS identity: {e}"))?;
    Ok(Arc::new(config))
}

type Shared = Arc<Mutex<ServerConnection>>;

/// Send what the connection has to send. Called with the lock held.
fn flush(conn: &mut ServerConnection, out: &mut TcpStream) -> io::Result<()> {
    while conn.wants_write() {
        conn.write_tls(out)?;
    }
    Ok(())
}

/// Complete the handshake on `stream`, each step within `patience`. Returns
/// the two halves of the encrypted connection. Their handles are duplicates
/// of `stream` and keep `patience` as their own timeouts: a later change on
/// `stream` does not reach them on Windows, where each handle has its own.
/// [`TlsReader::set_timeouts`] and [`TlsWriter::set_write_timeout`] change
/// them.
pub(crate) fn accept(
    config: &Arc<ServerConfig>,
    stream: &TcpStream,
    patience: Duration,
) -> io::Result<(TlsReader, TlsWriter)> {
    stream.set_read_timeout(Some(patience))?;
    stream.set_write_timeout(Some(patience))?;
    let mut conn = ServerConnection::new(Arc::clone(config)).map_err(io::Error::other)?;
    let mut io = stream.try_clone()?;
    while conn.is_handshaking() {
        conn.complete_io(&mut io)?;
    }
    let conn: Shared = Arc::new(Mutex::new(conn));
    Ok((
        TlsReader {
            conn: Arc::clone(&conn),
            socket: stream.try_clone()?,
            out: stream.try_clone()?,
            raw: vec![0u8; 16 * 1024],
            held: 0..0,
        },
        TlsWriter {
            conn,
            out: stream.try_clone()?,
        },
    ))
}

/// The receiving half: plaintext from the client.
pub(crate) struct TlsReader {
    conn: Shared,
    socket: TcpStream,
    /// For what the connection answers on its own (key updates, alerts).
    out: TcpStream,
    raw: Vec<u8>,
    /// The part of `raw` read from the socket and not yet taken by TLS.
    held: std::ops::Range<usize>,
}

impl TlsReader {
    /// How long a read waits for the client, and how long what the
    /// connection answers on its own may take to send. Set on this half's
    /// own handles: see [`accept`].
    pub(crate) fn set_timeouts(
        &self,
        read: Option<Duration>,
        write: Option<Duration>,
    ) -> io::Result<()> {
        self.socket.set_read_timeout(read)?;
        self.out.set_write_timeout(write)
    }
}

impl Read for TlsReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            {
                let mut conn = self.conn.lock().unwrap();
                match conn.reader().read(buf) {
                    // Plaintext, or the client's orderly close.
                    Ok(read) => return Ok(read),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
            }
            // Nothing decrypted yet: wait for ciphertext, unlocked, so the
            // writer is never held up by a quiet client.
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

/// The sending half: plaintext to the client.
pub(crate) struct TlsWriter {
    conn: Shared,
    out: TcpStream,
}

impl TlsWriter {
    /// How long a send may take. Set on this half's own handle: see
    /// [`accept`].
    pub(crate) fn set_write_timeout(&self, write: Option<Duration>) -> io::Result<()> {
        self.out.set_write_timeout(write)
    }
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
