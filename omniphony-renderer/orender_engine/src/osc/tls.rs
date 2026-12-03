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

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection};

use super::remote_auth::Identity;

/// The engine's TLS configuration: TLS 1.3 only, its one certificate, no
/// client certificate (a client proves itself with its token, inside).
pub(crate) fn server_config(identity: &Identity) -> Result<Arc<ServerConfig>, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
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
/// the two halves of the encrypted connection.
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
            let read = self.socket.read(&mut self.raw)?;
            if read == 0 {
                return Ok(0);
            }
            let mut conn = self.conn.lock().unwrap();
            let mut input = &self.raw[..read];
            while !input.is_empty() {
                conn.read_tls(&mut input)?;
                conn.process_new_packets().map_err(io::Error::other)?;
            }
            flush(&mut conn, &mut self.out)?;
        }
    }
}

/// The sending half: plaintext to the client.
pub(crate) struct TlsWriter {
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
