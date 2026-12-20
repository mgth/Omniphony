//! Who a client on another machine is (`docs/remote-control.md`, part B):
//! the engine's identity, the clients paired with it, and the pairing codes.
//!
//! - **Identity.** A key pair and a self-signed certificate, made the first
//!   time the authenticated listener is enabled and kept in the config
//!   directory (`remote-identity.pem`). There is no authority: a client pins
//!   the certificate's fingerprint when it is paired.
//! - **Pairing.** A client on the engine's machine asks for a one-time code
//!   ([`RemoteAuth::begin_code`]), carried to the new client out of band
//!   with the fingerprint. The new client presents it over TLS and receives
//!   a long-term token ([`RemoteAuth::pair`]).
//! - **Clients.** `remote-clients.json` holds each client's name, role and
//!   the hash of its token, never the token. It is written by pairing and
//!   revocation only: credentials, not render state, so no Save is involved
//!   (`docs/persistence-policy.md`).
//!
//! A fingerprint and a token hash are written with the name of their
//! algorithm (`sha384:<hex>`), and checked with the algorithm they name, so
//! the algorithm can change without the files or the pairing link changing
//! shape (`docs/crypto-inventory.md`).
//!
//! Wrong codes and tokens are counted per source address; an address that
//! keeps failing is refused unheard for a while.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use runtime_control::remote_policy::Role;
use serde_json::json;

use crate::pairing_client::{CLIENTS_FILE, IDENTITY_FILE};

/// Where a client file this engine cannot read is moved, out of the way.
const CLIENTS_UNREAD_FILE: &str = "remote-clients.unread.json";

/// How long a pairing code is good for.
pub(crate) const CODE_LIFETIME: Duration = Duration::from_secs(600);
/// Codes waiting to be used at once: a pairing is a deliberate act. One
/// more is refused, not made to push out a code already handed out.
const MAX_PENDING_CODES: usize = 4;
/// Clients the engine keeps.
const MAX_CLIENTS: usize = 64;
/// Wrong codes or tokens from one address within [`FAILURE_WINDOW`] before
/// it is refused unheard.
const MAX_FAILURES: usize = 5;
/// The window failures are counted in: five within any one minute.
const FAILURE_WINDOW: Duration = Duration::from_secs(60);
/// For how long an address that reached [`MAX_FAILURES`] is refused.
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
    /// The certificate's digest, `sha384:<lowercase hex>`: what a client pins.
    pub(crate) fingerprint: String,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The curve new identities are made on, as it is written in a key:
/// secp384r1 (1.3.132.0.34), DER-encoded.
const IDENTITY_CURVE_OID: [u8; 7] = [0x06, 0x05, 0x2b, 0x81, 0x04, 0x00, 0x22];

/// The format of `remote-clients.json`.
const CLIENTS_VERSION: u64 = 1;

/// The digest new fingerprints and token hashes are made with.
const DIGEST: &str = "sha384";

/// The digests a fingerprint or a token hash may name. One written by an
/// engine that preferred another of them still checks.
fn digest_algorithm(name: &str) -> Option<&'static aws_lc_rs::digest::Algorithm> {
    match name {
        "sha384" => Some(&aws_lc_rs::digest::SHA384),
        "sha512" => Some(&aws_lc_rs::digest::SHA512),
        _ => None,
    }
}

/// `bytes` hashed with the algorithm `name`, as `<name>:<lowercase hex>`.
fn labelled_digest(name: &str, bytes: &[u8]) -> Option<String> {
    let algorithm = digest_algorithm(name)?;
    Some(format!(
        "{name}:{}",
        hex(aws_lc_rs::digest::digest(algorithm, bytes).as_ref())
    ))
}

fn digest(bytes: &[u8]) -> String {
    labelled_digest(DIGEST, bytes).expect("DIGEST is one of the known digests")
}

/// `labelled` as it is kept, when it is a digest this engine can check: a
/// known algorithm and that algorithm's length in hex.
fn well_formed_digest(labelled: &str) -> Option<String> {
    let labelled = labelled.trim().to_ascii_lowercase();
    let (name, value) = labelled.split_once(':')?;
    let algorithm = digest_algorithm(name)?;
    (value.len() == algorithm.output_len() * 2 && value.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some(labelled)
}

/// Whether `bytes` hash to `labelled`, with the algorithm it names.
pub(crate) fn digest_matches(labelled: &str, bytes: &[u8]) -> bool {
    labelled
        .split_once(':')
        .and_then(|(name, _)| labelled_digest(name, bytes))
        .is_some_and(|computed| same(&computed, labelled))
}

/// Write a file only its owner reads (`sys::private_file`): to a file of its
/// own first, created anew with that access before any byte goes in (never
/// opened through a file or a link someone left at its name), which then
/// takes the name.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let tmp = path.with_file_name(format!(
        ".{file_name}.{}-{}-{nanos:08x}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let written = (|| {
        let mut file = sys::private_file::create_new(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// What is added to a credential file that this account may not read: the
/// files are private to the account that made them, so on one machine one
/// account serves remote control (`docs/remote-control.md`).
const OTHER_ACCOUNT: &str = "The engine's identity and its paired clients are private to the \
    account that owns them: an engine run by another account from the same config directory \
    has no authenticated listener. Run it under that account, or give this one a config \
    directory of its own (--config, or OMNIPHONY_CONFIG_DIR for an engine a player embeds). \
    On Windows the renderer service keeps remote control: installing it hands it these files, \
    and removing it hands them back to the account removing it; to move them by hand, run \
    `orender hand-remote-files --to service` (or `--to me`) as an administrator";

/// Why a credential file was not read. `other_account`: it is another
/// account's, and `message` already says what to do about that.
struct Unreadable {
    message: String,
    other_account: bool,
}

impl Unreadable {
    fn plain(message: String) -> Self {
        Self {
            message,
            other_account: false,
        }
    }
}

/// Read a credential file, at most `limit` bytes, only if it is the
/// engine's own (`sys::private_file::open_private`: no link, owned by the
/// engine's account, its private access set again on the same handle the
/// bytes are read from). `Ok(None)` when there is none; any doubt is an
/// error, never a read.
fn read_credential(path: &Path, limit: u64) -> Result<Option<String>, Unreadable> {
    use std::io::Read;
    let file = match sys::private_file::open_private(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        // Another account's file, or one this account may not open: the
        // usual cause is two accounts running the engine from one config
        // directory (a service and a player, on Windows).
        Err(e) if sys::private_file::is_another_accounts(&e) => {
            return Err(Unreadable {
                message: format!("{}: {e}. {OTHER_ACCOUNT}", path.display()),
                other_account: true,
            });
        }
        Err(e) => return Err(Unreadable::plain(format!("{}: {e}", path.display()))),
    };
    let mut text = String::new();
    file.take(limit + 1)
        .read_to_string(&mut text)
        .map_err(|e| Unreadable::plain(format!("{}: {e}", path.display())))?;
    if text.len() as u64 > limit {
        return Err(Unreadable::plain(format!(
            "{}: larger than {limit} bytes",
            path.display()
        )));
    }
    Ok(Some(text))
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
///
/// A new identity is made only when there is none: a file that cannot be
/// read, or is not a certificate and its key, is an error, and the file is
/// left as it is. Replacing it unpairs every client, which is its owner's
/// call (deleting the file), never a read error's.
pub(crate) fn load_or_create_identity(dir: &Path) -> Result<Identity, String> {
    let path = dir.join(IDENTITY_FILE);
    match read_credential(&path, 64 << 10) {
        Ok(None) => {}
        // Another account's identity is that account's to keep or delete:
        // deleting it from here would unpair its clients and leave it
        // without a listener in turn.
        Err(e) if e.other_account => return Err(e.message),
        Err(e) => {
            return Err(format!(
                "{}. The identity is kept; the authenticated listener is off until it \
                 can be read (delete the file to make a new one, and pair the clients again)",
                e.message
            ));
        }
        Ok(Some(text)) => {
            let blocks = pem_blocks(&text);
            let cert = blocks.iter().find(|(label, _)| label == "CERTIFICATE");
            let key = blocks.iter().find(|(label, _)| label == "PRIVATE KEY");
            if let (Some((_, cert)), Some((_, key))) = (cert, key) {
                // Kept as it is: replacing it unpairs every client, which is the
                // owner's call. But it is said, so that it is a choice.
                if !key
                    .windows(IDENTITY_CURVE_OID.len())
                    .any(|window| window == IDENTITY_CURVE_OID)
                {
                    log::warn!(
                        "{}: this identity was not made with the current algorithm (ECDSA P-384). \
                     It still works; to replace it, delete the file and pair the clients again",
                        path.display()
                    );
                }
                return Ok(Identity {
                    fingerprint: digest(cert),
                    cert_der: cert.clone(),
                    key_der: key.clone(),
                });
            }
            return Err(format!(
                "{}: not a certificate and its key. It is kept; the authenticated listener is \
             off (delete the file to make a new identity, and pair the clients again)",
                path.display()
            ));
        }
    }
    // ECDSA P-384: a post-quantum signature (ML-DSA) is usable in a TLS
    // certificate only on its own, not yet in the hybrid our crypto rules
    // want, and a 256-bit curve is not what a key kept for years starts on.
    // The file holds whatever key it was made with, so a later algorithm
    // replaces this one without a format change (docs/crypto-inventory.md).
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384)
        .map_err(|e| format!("identity key: {e}"))?;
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
        fingerprint: digest(&cert_der),
        cert_der,
        key_der: key.serialize_der(),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Client {
    pub(crate) name: String,
    pub(crate) role: Role,
    /// The token's digest, `sha384:<hex>`.
    token_hash: String,
}

/// A code [`RemoteAuth::begin_code`] made. A credential: its `Debug` leaves
/// the code out.
pub(crate) struct IssuedCode {
    pub(crate) code: String,
    /// A client was paired under the name: once used, the code replaces its
    /// key.
    pub(crate) replaces: bool,
}

impl std::fmt::Debug for IssuedCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedCode")
            .field("replaces", &self.replaces)
            .finish_non_exhaustive()
    }
}

struct PendingCode {
    code: String,
    name: String,
    role: Role,
    expires: Instant,
}

/// Why a client was not let in. What it is told says no more than this:
/// `locked_out`, `not_recognised`, `not_saved` or `full`
/// (`osc_contract::AUTH_REFUSED`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// Too many wrong attempts from this address: not even examined.
    Locked,
    /// No such code or token.
    Unknown,
    /// The code was right, but the client could not be written down: it is
    /// not paired, and the code still works once the engine can save.
    NotSaved,
    /// The code was right, but the engine keeps no more clients: it is not
    /// paired, and the code still works once one is revoked.
    Full,
}

/// What an admitted connection was let in with: the client's name and the
/// token hash it held. It stays valid while that client still holds that
/// hash; re-pairing the name or revoking it ends it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Credential {
    pub(crate) name: String,
    token_hash: String,
}

#[cfg(test)]
impl Credential {
    /// A credential of `name`, for tests that only compare names.
    pub(crate) fn of_name(name: &str) -> Self {
        Self {
            name: name.to_string(),
            token_hash: String::new(),
        }
    }
}

impl Refusal {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Refusal::Locked => "locked_out",
            Refusal::Unknown => "not_recognised",
            Refusal::NotSaved => "not_saved",
            Refusal::Full => "full",
        }
    }
}

#[derive(Default)]
struct State {
    clients: Vec<Client>,
    pending: Vec<PendingCode>,
    failures: HashMap<IpAddr, Failures>,
}

/// One address's recent failures, and its lockout.
#[derive(Default)]
struct Failures {
    /// When each failure within the window happened, oldest first; at most
    /// [`MAX_FAILURES`].
    recent: std::collections::VecDeque<Instant>,
    /// Refused unheard until then.
    locked_until: Option<Instant>,
}

impl Failures {
    /// Forget what is older than the window, and a lockout that is over.
    fn expire(&mut self, now: Instant) {
        while self
            .recent
            .front()
            .is_some_and(|at| now.duration_since(*at) >= FAILURE_WINDOW)
        {
            self.recent.pop_front();
        }
        if self.locked_until.is_some_and(|until| until <= now) {
            self.locked_until = None;
        }
    }

    /// Nothing left to remember.
    fn is_empty(&self) -> bool {
        self.recent.is_empty() && self.locked_until.is_none()
    }

    /// The last thing that happened to it: what eviction goes by.
    fn last(&self) -> Option<Instant> {
        self.recent.back().copied().max(self.locked_until)
    }
}

/// The paired clients and the pairing in progress.
pub(crate) struct RemoteAuth {
    dir: PathBuf,
    state: Mutex<State>,
    random: SystemRandom,
    /// Why the client registry on disk could not be used (another account's
    /// file, a read error): nobody is let in, and nothing is paired, so
    /// that the file is never written over unread.
    unusable: Option<String>,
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
    /// The clients kept in `dir`. A file that cannot be read as one (another
    /// format version, a hash of a kind this engine cannot check) counts as
    /// empty: nobody is let in on a guess. It is moved aside, so that the
    /// next pairing does not write over it.
    pub(crate) fn open(dir: &Path) -> Self {
        let path = dir.join(CLIENTS_FILE);
        // A file that is there but is not the engine's own, or cannot be
        // read, lets nobody in and is left where it is (not moved aside as
        // a list of another format is): what it holds is not known.
        let text = match read_credential(&path, 1 << 20) {
            Ok(text) => text,
            Err(error) => {
                let error = error.message;
                log::error!("remote control: nobody is let in: {error}");
                return Self {
                    dir: dir.to_path_buf(),
                    state: Mutex::new(State::default()),
                    random: SystemRandom::new(),
                    unusable: Some(error),
                };
            }
        };
        let clients = text
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|doc| {
                if doc.get("version")?.as_u64()? != CLIENTS_VERSION {
                    return None;
                }
                doc.get("clients")?
                    .as_array()?
                    .iter()
                    .map(|entry| {
                        Some(Client {
                            name: valid_name(entry.get("name")?.as_str()?)?,
                            role: Role::parse_remote(entry.get("role")?.as_str()?)?,
                            token_hash: well_formed_digest(entry.get("token_hash")?.as_str()?)?,
                        })
                    })
                    .collect::<Option<Vec<_>>>()
            });
        if clients.is_none() && path.exists() {
            let aside = dir.join(CLIENTS_UNREAD_FILE);
            match std::fs::rename(&path, &aside) {
                Ok(()) => log::warn!(
                    "{}: not a client list this engine reads (another version?); nobody is \
                     paired until clients are paired again. It was kept as {}",
                    path.display(),
                    aside.display()
                ),
                Err(error) => log::warn!(
                    "{}: not a client list this engine reads, and it could not be moved \
                     aside ({error}); the next pairing writes over it",
                    path.display()
                ),
            }
        }
        let clients = clients.unwrap_or_default();
        Self {
            dir: dir.to_path_buf(),
            state: Mutex::new(State {
                clients,
                ..State::default()
            }),
            random: SystemRandom::new(),
            unusable: None,
        }
    }

    fn save(&self, clients: &[Client]) -> Result<(), String> {
        let doc = json!({
            "version": CLIENTS_VERSION,
            "clients": clients
                .iter()
                .map(|client| json!({
                    "name": client.name,
                    "role": client.role.as_str(),
                    "token_hash": client.token_hash,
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

    /// [`Self::begin_code`]'s code alone, for the tests.
    #[cfg(test)]
    pub(crate) fn begin_pairing(&self, name: &str, role: Role) -> Result<String, String> {
        self.begin_code(name, role).map(|issued| issued.code)
    }

    /// A one-time code for a client to be paired as `name` with `role`,
    /// written `XXXX-XXXX-XXXX`, and whether a client was paired under the
    /// name when it was made: decided under the lock that issues it, so a
    /// code used meanwhile is not missed. Asked by a client on the engine's
    /// machine.
    pub(crate) fn begin_code(&self, name: &str, role: Role) -> Result<IssuedCode, String> {
        if let Some(why) = &self.unusable {
            return Err(format!("the paired clients' file cannot be used: {why}"));
        }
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
        // One code per name: the latest replaces any earlier one.
        state
            .pending
            .retain(|pending| pending.expires > now && pending.name != name);
        // Refused now, while the admin is there to read why, rather than at
        // the client, whose code would only be "not recognised": a code is
        // never issued that cannot be used. Every waiting code for a new
        // name holds a client's place, so none of them is refused when used.
        if state.pending.len() >= MAX_PENDING_CODES {
            return Err(format!(
                "{MAX_PENDING_CODES} pairing codes are already waiting to be used: use them, \
                 withdraw one (orender pair --revoke <name>), or wait for them to expire ({} \
                 minutes after they were made)",
                CODE_LIFETIME.as_secs() / 60
            ));
        }
        // The places the others take: a name already paired keeps its own
        // (and a file read with more clients than kept is still refused).
        let replaces = state.clients.iter().any(|client| client.name == name);
        let others = Self::places_taken(&state) - usize::from(replaces);
        if others >= MAX_CLIENTS {
            return Err(format!(
                "{MAX_CLIENTS} clients are paired or waiting to be: revoke one, or pair again a \
                 name already paired"
            ));
        }
        state.pending.push(PendingCode {
            code: code.clone(),
            name,
            role,
            expires: now + CODE_LIFETIME,
        });
        Ok(IssuedCode {
            code: format!("{}-{}-{}", &code[..4], &code[4..8], &code[8..]),
            replaces,
        })
    }

    /// Clients kept, and waiting codes for names not among them.
    fn places_taken(state: &State) -> usize {
        state.clients.len()
            + state
                .pending
                .iter()
                .filter(|pending| {
                    !state
                        .clients
                        .iter()
                        .any(|client| client.name == pending.name)
                })
                .count()
    }

    /// Whether `from` has failed too often to be heard.
    fn locked(state: &mut State, from: IpAddr, now: Instant) -> bool {
        state.failures.retain(|_, failures| {
            failures.expire(now);
            !failures.is_empty()
        });
        state
            .failures
            .get(&from)
            .is_some_and(|failures| failures.locked_until.is_some())
    }

    /// A wrong code or token from `from`: the fifth within a minute locks
    /// it out for [`LOCKOUT`]. Failures further apart than that never add
    /// up to a lockout.
    fn failed(state: &mut State, from: IpAddr, now: Instant) {
        if state.failures.len() >= MAX_TRACKED_ADDRESSES
            && !state.failures.contains_key(&from)
            && let Some(oldest) = state
                .failures
                .iter()
                .min_by_key(|(_, failures)| failures.last())
                .map(|(addr, _)| *addr)
        {
            state.failures.remove(&oldest);
        }
        let failures = state.failures.entry(from).or_default();
        failures.expire(now);
        failures.recent.push_back(now);
        if failures.recent.len() >= MAX_FAILURES {
            failures.recent.clear();
            failures.locked_until = Some(now + LOCKOUT);
        }
    }

    /// Exchange a pairing code for a long-term token. The client is kept
    /// only once the registry holding it is written: when it cannot be, the
    /// pairing is refused ([`Refusal::NotSaved`]), nothing changes, and the
    /// code still works.
    #[cfg(test)]
    pub(crate) fn pair(&self, code: &str, from: IpAddr) -> Result<(String, Role, String), Refusal> {
        self.pair_credential(code, from)
            .map(|(token, role, credential)| (token, role, credential.name))
    }

    /// [`Self::pair`], with the credential the new connection holds.
    pub(crate) fn pair_credential(
        &self,
        code: &str,
        from: IpAddr,
    ) -> Result<(String, Role, Credential), Refusal> {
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
        let Ok(token) = self.random_bytes::<32>().map(|bytes| hex(&bytes)) else {
            return Err(Refusal::NotSaved);
        };
        let pending = &state.pending[index];
        // A name paired again replaces the client it named (and ends its
        // connections: `Credential`).
        let mut candidate: Vec<Client> = state
            .clients
            .iter()
            .filter(|client| client.name != pending.name)
            .cloned()
            .collect();
        // A waiting code holds its place (`begin_code`), so this is not
        // expected; should it happen, the client is told why, and the code,
        // which was right, still works once a client is revoked.
        if candidate.len() >= MAX_CLIENTS {
            log::warn!("remote control: {MAX_CLIENTS} clients are paired; revoke one first");
            return Err(Refusal::Full);
        }
        let credential = Credential {
            name: pending.name.clone(),
            token_hash: digest(token.as_bytes()),
        };
        let role = pending.role;
        candidate.push(Client {
            name: credential.name.clone(),
            role,
            token_hash: credential.token_hash.clone(),
        });
        // Written first, published after: a client that is not on disk is
        // not paired, and is not told it is.
        if let Err(error) = self.save(&candidate) {
            log::error!(
                "remote control: '{}' not paired, the clients could not be saved: {error}",
                credential.name
            );
            return Err(Refusal::NotSaved);
        }
        state.pending.remove(index);
        state.clients = candidate;
        Ok((token, role, credential))
    }

    /// Whether `credential` is still what its client holds: false once the
    /// name was revoked or paired again.
    pub(crate) fn is_current(&self, credential: &Credential) -> bool {
        self.state.lock().unwrap().clients.iter().any(|client| {
            client.name == credential.name && client.token_hash == credential.token_hash
        })
    }

    /// The client a token belongs to.
    #[cfg(test)]
    pub(crate) fn authenticate(
        &self,
        token: &str,
        from: IpAddr,
    ) -> Result<(Role, String), Refusal> {
        self.authenticate_credential(token, from)
            .map(|(role, credential)| (role, credential.name))
    }

    /// [`Self::authenticate`], with the credential the connection holds.
    pub(crate) fn authenticate_credential(
        &self,
        token: &str,
        from: IpAddr,
    ) -> Result<(Role, Credential), Refusal> {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap();
        if Self::locked(&mut state, from, now) {
            return Err(Refusal::Locked);
        }
        let token = token.trim().as_bytes();
        let found = state
            .clients
            .iter()
            .find(|client| digest_matches(&client.token_hash, token))
            .map(|client| {
                (
                    client.role,
                    Credential {
                        name: client.name.clone(),
                        token_hash: client.token_hash.clone(),
                    },
                )
            });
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

    /// Forget the client `name`, and any pairing code still out for it: its
    /// token stops working. False when there was neither. Kept until
    /// the registry without it is written: a save error is returned and
    /// nothing changes, so the revocation can be tried again.
    pub(crate) fn revoke(&self, name: &str) -> Result<bool, String> {
        let name = name.trim();
        let mut state = self.state.lock().unwrap();
        if !state.clients.iter().any(|client| client.name == name) {
            // Only a code waiting: nothing to write, withdrawn at once.
            let waiting = state.pending.len();
            state.pending.retain(|pending| pending.name != name);
            return Ok(state.pending.len() != waiting);
        }
        let candidate: Vec<Client> = state
            .clients
            .iter()
            .filter(|client| client.name != name)
            .cloned()
            .collect();
        // A code waiting for the name goes with the client, once the
        // registry without it is written: until then nothing changes.
        self.save(&candidate)?;
        state.pending.retain(|pending| pending.name != name);
        state.clients = candidate;
        Ok(true)
    }

    /// Take back the waiting code `code` for `name`, and nothing else: a
    /// client already paired under the name stays, and so does a code that
    /// replaced this one. False when no such code waits (used, expired,
    /// replaced or never given). Checked and done under one lock, so a code
    /// used meanwhile is either used or withdrawn, never both.
    pub(crate) fn withdraw_code(&self, name: &str, code: &str) -> bool {
        let Some(name) = valid_name(name) else {
            return false;
        };
        let code = normalise_code(code);
        let now = Instant::now();
        let mut state = self.state.lock().unwrap();
        state.pending.retain(|pending| pending.expires > now);
        let Some(index) = state
            .pending
            .iter()
            .position(|pending| pending.name == name && same(&pending.code, &code))
        else {
            return false;
        };
        state.pending.remove(index);
        true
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
        assert_eq!(made.fingerprint.len(), "sha384:".len() + 96);
        assert!(digest_matches(&made.fingerprint, &made.cert_der));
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

    /// An identity file that is there but cannot be used is never replaced:
    /// the listener stays off and the file stays as it was. Only a missing
    /// file makes a new identity.
    #[test]
    fn an_unusable_identity_is_kept_not_replaced() {
        let dir = dir("identity-kept");
        let path = dir.join(IDENTITY_FILE);
        std::fs::write(
            &path,
            "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let error = load_or_create_identity(&dir).err().expect("refused");
        assert!(error.contains("not a certificate and its key"), "{error}");
        assert!(std::fs::read_to_string(&path).unwrap().contains("AAAA"));
        // Unreadable (a folder in its place): refused, kept.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(load_or_create_identity(&dir).is_err());
        assert!(path.is_dir());
        std::fs::remove_dir(&path).unwrap();
        assert!(load_or_create_identity(&dir).is_ok(), "none: one is made");
        // No staging file is left beside it.
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A name paired again: the credential the earlier client held is no
    /// longer current. A revoked name's pending code no longer pairs, and a
    /// newer code for a name replaces the earlier one.
    #[test]
    fn a_name_paired_again_or_revoked_leaves_nothing_behind() {
        let dir = dir("replace");
        let auth = RemoteAuth::open(&dir);
        let code = auth.begin_pairing("tablet", Role::Admin).unwrap();
        let (_, _, first) = auth.pair_credential(&code, ip(1)).unwrap();
        assert!(auth.is_current(&first));
        let code = auth.begin_pairing("tablet", Role::Viewer).unwrap();
        let (_, role, second) = auth.pair_credential(&code, ip(1)).unwrap();
        assert_eq!(role, Role::Viewer);
        assert!(!auth.is_current(&first), "the admin it replaced is gone");
        assert!(auth.is_current(&second));

        let stale = auth.begin_pairing("phone", Role::Admin).unwrap();
        let fresh = auth.begin_pairing("phone", Role::Viewer).unwrap();
        assert_eq!(auth.pair(&stale, ip(2)), Err(Refusal::Unknown), "replaced");
        assert_eq!(auth.revoke("phone"), Ok(true), "its code withdrawn");
        assert_eq!(auth.revoke("phone"), Ok(false));
        assert_eq!(
            auth.pair(&fresh, ip(3)),
            Err(Refusal::Unknown),
            "revoked with its name"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Whether a code replaces a paired client is decided when it is made: a
    /// code for the name used since the caller last read the list still
    /// counts.
    #[test]
    fn a_code_says_whether_it_replaces_a_paired_client() {
        let dir = dir("replaces");
        let auth = RemoteAuth::open(&dir);
        let first = auth.begin_code("tablet", Role::Admin).unwrap();
        assert!(!first.replaces, "nobody paired as tablet yet");
        assert!(auth.clients().is_empty(), "what a caller reads first");
        auth.pair_credential(&first.code, ip(1)).unwrap();
        let second = auth.begin_code("tablet", Role::Viewer).unwrap();
        assert!(second.replaces, "paired meanwhile");
        assert!(!auth.begin_code("phone", Role::Viewer).unwrap().replaces);
        assert!(!format!("{second:?}").contains(&second.code));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Nothing is reported that is not written: a pairing that cannot be
    /// saved is refused and its code still works; a revocation that cannot
    /// be saved changes nothing and can be tried again.
    #[test]
    fn a_change_that_cannot_be_saved_is_not_reported() {
        let dir = dir("unsaved");
        let auth = RemoteAuth::open(&dir);
        let code = auth.begin_pairing("tablet", Role::Admin).unwrap();
        // A folder where the registry goes: it cannot be written.
        std::fs::create_dir(dir.join(CLIENTS_FILE)).unwrap();
        assert_eq!(auth.pair(&code, ip(1)), Err(Refusal::NotSaved));
        assert!(auth.clients().is_empty());
        std::fs::remove_dir(dir.join(CLIENTS_FILE)).unwrap();
        let (token, ..) = auth.pair(&code, ip(1)).expect("the code still works");

        // A revocation that cannot be written changes nothing: the client
        // stays paired and a code waiting for its name still works; a name
        // with only a code waiting has nothing to write, and loses it.
        let renewal = auth.begin_pairing("tablet", Role::Viewer).unwrap();
        let other = auth.begin_pairing("phone", Role::Viewer).unwrap();
        std::fs::remove_file(dir.join(CLIENTS_FILE)).unwrap();
        std::fs::create_dir(dir.join(CLIENTS_FILE)).unwrap();
        assert!(auth.revoke("tablet").is_err());
        assert!(auth.authenticate(&token, ip(1)).is_ok(), "still paired");
        assert_eq!(auth.revoke("phone"), Ok(true), "a waiting code withdrawn");
        std::fs::remove_dir(dir.join(CLIENTS_FILE)).unwrap();
        assert_eq!(auth.pair(&other, ip(1)), Err(Refusal::Unknown));
        let (renewed, role, _) = auth.pair(&renewal, ip(1)).expect("the code survived");
        assert_eq!(role, Role::Viewer);
        let renewal = auth.begin_pairing("tablet", Role::Admin).unwrap();
        assert_eq!(auth.revoke("tablet"), Ok(true), "tried again");
        assert_eq!(auth.authenticate(&renewed, ip(1)), Err(Refusal::Unknown));
        assert_eq!(
            auth.pair(&renewal, ip(1)),
            Err(Refusal::Unknown),
            "its code went with it"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A client file that is there but cannot be read lets nobody in, and
    /// is neither moved aside nor written over by a pairing.
    #[test]
    fn an_unreadable_client_file_is_kept_and_blocks_pairing() {
        let dir = dir("unreadable");
        std::fs::create_dir(dir.join(CLIENTS_FILE)).unwrap();
        let auth = RemoteAuth::open(&dir);
        assert!(auth.clients().is_empty());
        assert!(auth.begin_pairing("tablet", Role::Admin).is_err());
        assert!(dir.join(CLIENTS_FILE).is_dir(), "left where it is");
        assert!(!dir.join(CLIENTS_UNREAD_FILE).exists());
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

    /// Five failures within a minute lock an address out for a minute;
    /// failures further apart never add up to a lockout, however many.
    #[test]
    fn failures_count_within_one_minute() {
        let mut state = State::default();
        let from = ip(11);
        let start = Instant::now();
        // One every 40 s: never five in a minute.
        for n in 0..10u64 {
            let now = start + Duration::from_secs(40 * n);
            assert!(!RemoteAuth::locked(&mut state, from, now), "failure {n}");
            RemoteAuth::failed(&mut state, from, now);
        }
        // Five within a minute: locked, for a minute.
        let burst = start + Duration::from_secs(1000);
        for n in 0..MAX_FAILURES as u64 {
            RemoteAuth::failed(&mut state, from, burst + Duration::from_secs(n));
        }
        let fifth = burst + Duration::from_secs(MAX_FAILURES as u64 - 1);
        assert!(RemoteAuth::locked(&mut state, from, fifth));
        assert!(RemoteAuth::locked(
            &mut state,
            from,
            fifth + LOCKOUT - Duration::from_secs(1)
        ));
        assert!(!RemoteAuth::locked(&mut state, from, fifth + LOCKOUT));
        // Over: the count starts again from nothing.
        RemoteAuth::failed(&mut state, from, fifth + LOCKOUT);
        assert!(!RemoteAuth::locked(&mut state, from, fifth + LOCKOUT));
        // Nothing left to remember is not kept.
        assert!(!RemoteAuth::locked(&mut state, ip(12), fifth + LOCKOUT * 3));
        assert!(state.failures.is_empty());
    }

    /// A code is only issued when it can be used: past the waiting codes'
    /// limit, or once every client's place is taken, the admin asking is
    /// told why and the codes already handed out keep working. A name
    /// waiting can always be given a new code, and a name paired needs no new
    /// client's place (still a waiting code's).
    #[test]
    fn a_code_is_refused_rather_than_issued_unusable() {
        let auth = RemoteAuth::open(&dir("capacity"));
        let codes: Vec<String> = (0..MAX_PENDING_CODES)
            .map(|n| auth.begin_pairing(&format!("w{n}"), Role::Viewer).unwrap())
            .collect();
        let refused = auth.begin_pairing("one-more", Role::Viewer).unwrap_err();
        assert!(refused.contains("already waiting"), "{refused}");
        let again = auth.begin_pairing("w1", Role::Operator).unwrap();
        for code in [&codes[0], &again, &codes[2], &codes[3]] {
            auth.pair(code, ip(2)).unwrap();
        }

        // Fill the remaining places but one, by pairing.
        for n in MAX_PENDING_CODES..MAX_CLIENTS - 1 {
            let code = auth.begin_pairing(&format!("c{n}"), Role::Viewer).unwrap();
            auth.pair(&code, ip(2)).unwrap();
        }
        auth.begin_pairing("last", Role::Viewer).unwrap();
        let last = auth.begin_pairing("last", Role::Viewer).unwrap();
        let refused = auth.begin_pairing("no-room", Role::Viewer).unwrap_err();
        assert!(refused.contains("clients are paired"), "{refused}");
        let renewed = auth.begin_pairing("w0", Role::Admin).unwrap();
        auth.pair(&last, ip(2)).unwrap();
        auth.pair(&renewed, ip(2)).unwrap();
        assert_eq!(auth.state.lock().unwrap().clients.len(), MAX_CLIENTS);

        // Should a waiting code ever find no place: told so, and kept.
        auth.state.lock().unwrap().clients.pop();
        let code = auth.begin_pairing("late", Role::Viewer).unwrap();
        {
            let mut state = auth.state.lock().unwrap();
            let mut extra = state.clients[0].clone();
            extra.name = "squatter".into();
            state.clients.push(extra);
        }
        assert_eq!(auth.pair(&code, ip(2)), Err(Refusal::Full));
        auth.state.lock().unwrap().clients.pop();
        auth.pair(&code, ip(2)).unwrap();

        // A file read with more clients than kept: no code for anyone.
        {
            let mut state = auth.state.lock().unwrap();
            let mut extra = state.clients[0].clone();
            extra.name = "over".into();
            state.clients.push(extra);
        }
        assert!(auth.begin_pairing("w0", Role::Viewer).is_err());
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
            r#"{"version":1,"clients":[{"name":"x","role":"local","token_hash":"sha384:00"}]}"#,
        )
        .unwrap();
        let auth = RemoteAuth::open(&dir);
        assert!(auth.clients().is_empty());
        // It is out of the way of the next pairing, not written over.
        assert!(!dir.join(CLIENTS_FILE).exists());
        assert!(dir.join(CLIENTS_UNREAD_FILE).exists());
        let code = auth.begin_pairing("y", Role::Viewer).unwrap();
        auth.pair(&code, ip(1)).unwrap();
        assert!(
            std::fs::read_to_string(dir.join(CLIENTS_UNREAD_FILE))
                .unwrap()
                .contains(r#""name":"x""#)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The file an engine wrote before hashes named their algorithm: no
    /// version, a bare SHA-256. Nobody is let in, and it is kept aside.
    #[test]
    fn a_client_file_of_the_earlier_format_lets_nobody_in() {
        let dir = dir("earlier");
        let earlier = json!({
            "clients": [{"name": "x", "role": "admin", "token_sha256": "0".repeat(64)}],
        });
        std::fs::write(dir.join(CLIENTS_FILE), earlier.to_string()).unwrap();
        let auth = RemoteAuth::open(&dir);
        assert!(auth.clients().is_empty());
        assert!(dir.join(CLIENTS_UNREAD_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A hash says which algorithm made it, and is checked with that one:
    /// a file written when another digest was preferred still lets its
    /// clients in. One of an unknown kind, or of another format version,
    /// lets nobody in.
    #[test]
    fn a_token_hash_is_checked_with_the_algorithm_it_names() {
        let token = "a-token";
        let sha512 = labelled_digest("sha512", token.as_bytes()).unwrap();
        assert_eq!(sha512.len(), "sha512:".len() + 128);
        let file = |version: u64, hash: &str| {
            json!({
                "version": version,
                "clients": [{"name": "x", "role": "admin", "token_hash": hash}],
            })
            .to_string()
        };

        let dir = dir("labelled");
        std::fs::write(dir.join(CLIENTS_FILE), file(1, &sha512)).unwrap();
        let auth = RemoteAuth::open(&dir);
        assert_eq!(
            auth.authenticate(token, ip(1)),
            Ok((Role::Admin, "x".to_string()))
        );
        assert_eq!(auth.authenticate("another", ip(1)), Err(Refusal::Unknown));

        // Written by hand in capitals, with a space: the same hash.
        let shouted = format!(" {} ", sha512.to_ascii_uppercase());
        std::fs::write(dir.join(CLIENTS_FILE), file(1, &shouted)).unwrap();
        let auth = RemoteAuth::open(&dir);
        assert_eq!(
            auth.authenticate(token, ip(1)),
            Ok((Role::Admin, "x".to_string()))
        );

        let md5 = format!("md5:{}", "0".repeat(32));
        let short = "sha384:00".to_string();
        let bare = "0".repeat(96);
        let empty = "sha384:".to_string();
        let unlabelled = ":".to_string();
        for (version, hash) in [
            (1, &md5),
            (1, &short),
            (1, &bare),
            (1, &empty),
            (1, &unlabelled),
            (2, &sha512),
        ] {
            std::fs::write(dir.join(CLIENTS_FILE), file(version, hash)).unwrap();
            let auth = RemoteAuth::open(&dir);
            assert!(auth.clients().is_empty(), "version {version}, {hash}");
            for guess in [token, "", hash.as_str()] {
                assert_eq!(auth.authenticate(guess, ip(2)), Err(Refusal::Unknown));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What is written carries the format version and SHA-384 hashes, and
    /// a new identity is a P-384 key.
    #[test]
    fn what_is_stored_names_its_algorithms() {
        let dir = dir("stored");
        let auth = RemoteAuth::open(&dir);
        let code = auth.begin_pairing("x", Role::Viewer).unwrap();
        auth.pair(&code, ip(1)).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join(CLIENTS_FILE)).unwrap())
                .unwrap();
        assert_eq!(doc["version"], 1);
        let hash = doc["clients"][0]["token_hash"].as_str().unwrap();
        assert!(
            hash.starts_with("sha384:") && hash.len() == 7 + 96,
            "{hash}"
        );

        let identity = load_or_create_identity(&dir).unwrap();
        let holds = |der: &[u8], oid: &[u8]| der.windows(oid.len()).any(|w| w == oid);
        assert!(holds(&identity.key_der, &IDENTITY_CURVE_OID));
        // The certificate is signed ecdsa-with-SHA384 (1.2.840.10045.4.3.3).
        let ecdsa_sha384 = [0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03];
        assert!(holds(&identity.cert_der, &ecdsa_sha384));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
