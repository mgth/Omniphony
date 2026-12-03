//! Who a client on another machine is (`docs/remote-control.md`, part B):
//! the engine's identity, the clients paired with it, and the pairing codes.
//!
//! - **Identity.** A key pair and a self-signed certificate, made the first
//!   time the authenticated listener is enabled and kept in the config
//!   directory (`remote-identity.pem`). There is no authority: a client pins
//!   the certificate's SHA-256 fingerprint when it is paired.
//! - **Pairing.** A client on the engine's machine asks for a one-time code
//!   ([`RemoteAuth::begin_pairing`]), carried to the new client out of band
//!   with the fingerprint. The new client presents it over TLS and receives
//!   a long-term token ([`RemoteAuth::pair`]).
//! - **Clients.** `remote-clients.json` holds each client's name, role and
//!   the SHA-256 of its token, never the token. It is written by pairing and
//!   revocation only: credentials, not render state, so no Save is involved
//!   (`docs/persistence-policy.md`).
//!
//! Wrong codes and tokens are counted per source address; an address that
//! keeps failing is refused unheard for a while.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ring::rand::{SecureRandom, SystemRandom};
use runtime_control::remote_policy::Role;
use serde_json::json;

const IDENTITY_FILE: &str = "remote-identity.pem";
const CLIENTS_FILE: &str = "remote-clients.json";

/// How long a pairing code is good for.
pub(crate) const CODE_LIFETIME: Duration = Duration::from_secs(600);
/// Codes waiting to be used at once: a pairing is a deliberate act.
const MAX_PENDING_CODES: usize = 4;
/// Clients the engine keeps.
const MAX_CLIENTS: usize = 64;
/// Wrong codes or tokens from one address before it is refused unheard.
const MAX_FAILURES: u32 = 5;
/// For how long failures are remembered, and an address refused.
const LOCKOUT: Duration = Duration::from_secs(60);
/// Addresses whose failures are remembered: beyond it the oldest is dropped.
const MAX_TRACKED_ADDRESSES: usize = 1024;

/// Symbols of a pairing code: no 0/O, no 1/I.
const CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// The engine's TLS identity.
pub(crate) struct Identity {
    pub(crate) cert_der: Vec<u8>,
    /// PKCS#8.
    pub(crate) key_der: Vec<u8>,
    /// SHA-256 of the certificate, lowercase hex: what a client pins.
    pub(crate) fingerprint: String,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

/// Write a file only its owner reads.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut options = std::fs::File::options();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)
}

fn pem_blocks(text: &str) -> Vec<(String, Vec<u8>)> {
    let mut blocks = Vec::new();
    let mut label: Option<String> = None;
    let mut body = String::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(name) = line
            .strip_prefix("-----BEGIN ")
            .and_then(|rest| rest.strip_suffix("-----"))
        {
            label = Some(name.to_string());
            body.clear();
        } else if line.starts_with("-----END ") {
            if let Some(name) = label.take()
                && let Some(der) = base64_decode(&body)
            {
                blocks.push((name, der));
            }
        } else if label.is_some() {
            body.push_str(line);
        }
    }
    blocks
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// The identity kept in `dir`, made and stored there the first time.
pub(crate) fn load_or_create_identity(dir: &Path) -> Result<Identity, String> {
    let path = dir.join(IDENTITY_FILE);
    if let Ok(text) = renderer::bounded_read::read_to_string(&path, 64 << 10) {
        let blocks = pem_blocks(&text);
        let cert = blocks.iter().find(|(label, _)| label == "CERTIFICATE");
        let key = blocks.iter().find(|(label, _)| label == "PRIVATE KEY");
        if let (Some((_, cert)), Some((_, key))) = (cert, key) {
            return Ok(Identity {
                fingerprint: sha256_hex(cert),
                cert_der: cert.clone(),
                key_der: key.clone(),
            });
        }
        log::warn!(
            "{}: not a certificate and its key; a new identity replaces it, and \
             paired clients must be paired again",
            path.display()
        );
    }
    let key = rcgen::KeyPair::generate().map_err(|e| format!("identity key: {e}"))?;
    let mut params = rcgen::CertificateParams::new(vec!["omniphony-engine".to_string()])
        .map_err(|e| format!("identity certificate: {e}"))?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Omniphony engine");
    let cert = params
        .self_signed(&key)
        .map_err(|e| format!("identity certificate: {e}"))?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    write_private(
        &path,
        format!("{}{}", cert.pem(), key.serialize_pem()).as_bytes(),
    )
    .map_err(|e| format!("{}: {e}", path.display()))?;
    let cert_der = cert.der().to_vec();
    Ok(Identity {
        fingerprint: sha256_hex(&cert_der),
        cert_der,
        key_der: key.serialize_der(),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Client {
    pub(crate) name: String,
    pub(crate) role: Role,
    token_sha256: String,
}

struct PendingCode {
    code: String,
    name: String,
    role: Role,
    expires: Instant,
}

/// Why a client was not let in. What it is told says no more than this:
/// `locked_out` or `not_recognised` (`osc_contract::AUTH_REFUSED`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// Too many wrong attempts from this address: not even examined.
    Locked,
    /// No such code or token.
    Unknown,
}

impl Refusal {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Refusal::Locked => "locked_out",
            Refusal::Unknown => "not_recognised",
        }
    }
}

#[derive(Default)]
struct State {
    clients: Vec<Client>,
    pending: Vec<PendingCode>,
    failures: HashMap<IpAddr, (u32, Instant)>,
}

/// The paired clients and the pairing in progress.
pub(crate) struct RemoteAuth {
    dir: PathBuf,
    state: Mutex<State>,
    random: SystemRandom,
}

fn valid_name(name: &str) -> Option<String> {
    let name = name.trim();
    (!name.is_empty() && name.chars().count() <= 64 && !name.chars().any(char::is_control))
        .then(|| name.to_string())
}

/// Equality without an early exit on the first differing byte.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// A code as typed: case and separators do not count.
fn normalise_code(code: &str) -> String {
    code.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

impl RemoteAuth {
    /// The clients kept in `dir`. A file that cannot be read as one is left
    /// alone and counts as empty: nobody is let in on a guess.
    pub(crate) fn open(dir: &Path) -> Self {
        let clients = renderer::bounded_read::read_to_string(&dir.join(CLIENTS_FILE), 1 << 20)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|doc| {
                doc.get("clients")?
                    .as_array()?
                    .iter()
                    .map(|entry| {
                        Some(Client {
                            name: valid_name(entry.get("name")?.as_str()?)?,
                            role: Role::parse_remote(entry.get("role")?.as_str()?)?,
                            token_sha256: entry
                                .get("token_sha256")?
                                .as_str()
                                .filter(|hash| hash.len() == 64)?
                                .to_ascii_lowercase(),
                        })
                    })
                    .collect::<Option<Vec<_>>>()
            })
            .unwrap_or_default();
        Self {
            dir: dir.to_path_buf(),
            state: Mutex::new(State {
                clients,
                ..State::default()
            }),
            random: SystemRandom::new(),
        }
    }

    fn save(&self, clients: &[Client]) -> Result<(), String> {
        let doc = json!({
            "clients": clients
                .iter()
                .map(|client| json!({
                    "name": client.name,
                    "role": client.role.as_str(),
                    "token_sha256": client.token_sha256,
                }))
                .collect::<Vec<_>>(),
        });
        let path = self.dir.join(CLIENTS_FILE);
        std::fs::create_dir_all(&self.dir)
            .and_then(|_| {
                write_private(
                    &path,
                    serde_json::to_string_pretty(&doc)
                        .unwrap_or_default()
                        .as_bytes(),
                )
            })
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    fn random_bytes<const N: usize>(&self) -> Result<[u8; N], String> {
        let mut bytes = [0u8; N];
        self.random
            .fill(&mut bytes)
            .map_err(|_| "no random source".to_string())?;
        Ok(bytes)
    }

    /// A one-time code for a client to be paired as `name` with `role`,
    /// written `XXXX-XXXX-XXXX`. Asked by a client on the engine's machine.
    pub(crate) fn begin_pairing(&self, name: &str, role: Role) -> Result<String, String> {
        let name = valid_name(name).ok_or("a client needs a name (1 to 64 characters)")?;
        if role == Role::Local {
            return Err("a client on another machine is a viewer, an operator or an admin".into());
        }
        let symbols: [u8; 12] = self.random_bytes()?;
        let code: String = symbols
            .iter()
            .map(|byte| CODE_ALPHABET[usize::from(byte & 31)] as char)
            .collect();
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        state.pending.retain(|pending| pending.expires > now);
        if state.pending.len() >= MAX_PENDING_CODES {
            state.pending.remove(0);
        }
        state.pending.push(PendingCode {
            code: code.clone(),
            name,
            role,
            expires: now + CODE_LIFETIME,
        });
        Ok(format!("{}-{}-{}", &code[..4], &code[4..8], &code[8..]))
    }

    /// Whether `from` has failed too often to be heard.
    fn locked(state: &mut State, from: IpAddr, now: Instant) -> bool {
        state
            .failures
            .retain(|_, (_, last)| now.duration_since(*last) < LOCKOUT);
        state
            .failures
            .get(&from)
            .is_some_and(|(count, _)| *count >= MAX_FAILURES)
    }

    fn failed(state: &mut State, from: IpAddr, now: Instant) {
        if state.failures.len() >= MAX_TRACKED_ADDRESSES
            && !state.failures.contains_key(&from)
            && let Some(oldest) = state
                .failures
                .iter()
                .min_by_key(|(_, (_, last))| *last)
                .map(|(addr, _)| *addr)
        {
            state.failures.remove(&oldest);
        }
        let entry = state.failures.entry(from).or_insert((0, now));
        entry.0 += 1;
        entry.1 = now;
    }

    /// Exchange a pairing code for a long-term token. The code is spent
    /// whether or not the client file could be written.
    pub(crate) fn pair(&self, code: &str, from: IpAddr) -> Result<(String, Role, String), Refusal> {
        let code = normalise_code(code);
        let now = Instant::now();
        let mut state = self.state.lock().unwrap();
        if Self::locked(&mut state, from, now) {
            return Err(Refusal::Locked);
        }
        state.pending.retain(|pending| pending.expires > now);
        let Some(index) = state
            .pending
            .iter()
            .position(|pending| same(&pending.code, &code))
        else {
            Self::failed(&mut state, from, now);
            return Err(Refusal::Unknown);
        };
        let pending = state.pending.remove(index);
        let Ok(token) = self.random_bytes::<32>().map(|bytes| hex(&bytes)) else {
            return Err(Refusal::Unknown);
        };
        // A name paired again replaces the client it named.
        state.clients.retain(|client| client.name != pending.name);
        if state.clients.len() >= MAX_CLIENTS {
            log::warn!("remote control: {MAX_CLIENTS} clients are paired; revoke one first");
            return Err(Refusal::Unknown);
        }
        state.clients.push(Client {
            name: pending.name.clone(),
            role: pending.role,
            token_sha256: sha256_hex(token.as_bytes()),
        });
        if let Err(error) = self.save(&state.clients) {
            log::error!("remote control: the paired clients could not be saved: {error}");
        }
        Ok((token, pending.role, pending.name))
    }

    /// The client a token belongs to.
    pub(crate) fn authenticate(
        &self,
        token: &str,
        from: IpAddr,
    ) -> Result<(Role, String), Refusal> {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap();
        if Self::locked(&mut state, from, now) {
            return Err(Refusal::Locked);
        }
        let hash = sha256_hex(token.trim().as_bytes());
        let found = state
            .clients
            .iter()
            .find(|client| same(&client.token_sha256, &hash))
            .map(|client| (client.role, client.name.clone()));
        if found.is_none() {
            Self::failed(&mut state, from, now);
        }
        found.ok_or(Refusal::Unknown)
    }

    /// The paired clients, by name.
    pub(crate) fn clients(&self) -> Vec<(String, Role)> {
        self.state
            .lock()
            .unwrap()
            .clients
            .iter()
            .map(|client| (client.name.clone(), client.role))
            .collect()
    }

    /// Forget the client `name`: its token stops working at its next
    /// connection. False when there is no such client.
    pub(crate) fn revoke(&self, name: &str) -> Result<bool, String> {
        let mut state = self.state.lock().unwrap();
        let before = state.clients.len();
        state.clients.retain(|client| client.name != name.trim());
        if state.clients.len() == before {
            return Ok(false);
        }
        self.save(&state.clients).map(|()| true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("remote-auth-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ip(last: u8) -> IpAddr {
        IpAddr::from([192, 168, 1, last])
    }

    #[test]
    fn the_identity_is_made_once_and_read_back() {
        let dir = dir("identity");
        let made = load_or_create_identity(&dir).unwrap();
        assert_eq!(made.fingerprint.len(), 64);
        let read = load_or_create_identity(&dir).unwrap();
        assert_eq!(read.fingerprint, made.fingerprint);
        assert_eq!(read.cert_der, made.cert_der);
        assert_eq!(read.key_der, made.key_der);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(IDENTITY_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "the key is its owner's only");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_code_pairs_once_and_its_token_is_the_client() {
        let dir = dir("pair");
        let auth = RemoteAuth::open(&dir);
        let code = auth.begin_pairing("laptop", Role::Admin).unwrap();
        assert_eq!(code.len(), 14);
        // As typed: lowercase, spaces.
        let typed = code.to_ascii_lowercase().replace('-', " ");
        let (token, role, name) = auth.pair(&typed, ip(2)).unwrap();
        assert_eq!((role, name.as_str()), (Role::Admin, "laptop"));
        assert_eq!(
            auth.pair(&code, ip(2)),
            Err(Refusal::Unknown),
            "a code is spent"
        );
        assert_eq!(
            auth.authenticate(&token, ip(2)),
            Ok((Role::Admin, "laptop".into()))
        );
        assert_eq!(auth.authenticate("nope", ip(2)), Err(Refusal::Unknown));

        // Kept across a restart, as a hash.
        let text = std::fs::read_to_string(dir.join(CLIENTS_FILE)).unwrap();
        assert!(!text.contains(&token));
        let again = RemoteAuth::open(&dir);
        assert_eq!(
            again.authenticate(&token, ip(3)),
            Ok((Role::Admin, "laptop".into()))
        );
        assert_eq!(again.clients(), vec![("laptop".to_string(), Role::Admin)]);

        // Paired again under the same name: the earlier token is gone.
        let code = again.begin_pairing("laptop", Role::Viewer).unwrap();
        let (viewer, ..) = again.pair(&code, ip(3)).unwrap();
        assert_eq!(again.authenticate(&token, ip(3)), Err(Refusal::Unknown));
        assert_eq!(
            again.authenticate(&viewer, ip(3)),
            Ok((Role::Viewer, "laptop".into()))
        );

        assert_eq!(again.revoke("laptop"), Ok(true));
        assert_eq!(again.revoke("laptop"), Ok(false));
        assert_eq!(again.authenticate(&viewer, ip(4)), Err(Refusal::Unknown));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_address_that_keeps_failing_is_refused_unheard() {
        let dir = dir("lockout");
        let auth = RemoteAuth::open(&dir);
        let code = auth.begin_pairing("phone", Role::Operator).unwrap();
        for _ in 0..MAX_FAILURES {
            assert_eq!(auth.pair("AAAA-AAAA-AAAA", ip(9)), Err(Refusal::Unknown));
        }
        // Even the right code, from that address.
        assert_eq!(auth.pair(&code, ip(9)), Err(Refusal::Locked));
        assert_eq!(auth.authenticate("x", ip(9)), Err(Refusal::Locked));
        // Another address is heard, and the code was not spent.
        assert!(auth.pair(&code, ip(10)).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pairing_needs_a_name_and_a_remote_role() {
        let auth = RemoteAuth::open(&dir("names"));
        assert!(auth.begin_pairing("  ", Role::Admin).is_err());
        assert!(auth.begin_pairing("x", Role::Local).is_err());
        assert!(auth.begin_pairing(&"n".repeat(65), Role::Admin).is_err());
    }

    #[test]
    fn a_client_file_that_is_not_one_lets_nobody_in() {
        let dir = dir("garbage");
        std::fs::write(
            dir.join(CLIENTS_FILE),
            r#"{"clients":[{"name":"x","role":"local","token_sha256":"00"}]}"#,
        )
        .unwrap();
        let auth = RemoteAuth::open(&dir);
        assert!(auth.clients().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
