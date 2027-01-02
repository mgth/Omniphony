# Cryptography inventory

Every place Omniphony uses cryptography, what it uses, how long the keys
live, and what it depends on. Update it with any change that touches one of
these, and add a row for anything new.

Three things use cryptography today:

- the engine's **authenticated control listener** and Studio's connection
  to it ([remote-control.md](remote-control.md), part B);
- **Studio's outgoing HTTPS** to the public web: the release check
  (`api.github.com` and GitHub's release-asset hosts) and the SOFA
  catalogue (`sofacoustics.org`), both built by
  `omniphony-studio-egui/core/src/host/https.rs` under a policy of their own
  (below);
- the release and integration **builds on Ubuntu 22.04**, which check the
  signature of the package archive PipeWire comes from (below).

Everything else on the control surface is loopback-only or unauthenticated
UDP by design.

## The authenticated listener

| What | Algorithm | Where it is chosen | Lifetime |
|---|---|---|---|
| Protocol | TLS 1.3 only | `orender_engine::osc::tls::server_config`, Studio `osc::secure::open` | per connection |
| Key exchange, in the order Studio offers | `X25519MLKEM768` (hybrid post-quantum), then `secp384r1`, `X25519`, `secp256r1` | `osc::tls::provider` (engine), `osc::secure::provider` (Studio): the same list | per connection |
| Record protection and handshake hash | `TLS_AES_256_GCM_SHA384`, alone | same two functions | per connection |
| Engine identity | ECDSA P-384 key, self-signed certificate signed with SHA-384 (a new identity; an existing file is kept as it is) | `osc::remote_auth::load_or_create_identity` | until `remote-identity.pem` is deleted |
| Certificate fingerprint (what a client pins) | SHA-384, written `sha384:<hex>` | `osc::remote_auth::DIGEST` | as long as the identity |
| Client token | 256 random bits, hex | `osc::remote_auth::RemoteAuth::pair` | until revoked |
| Token hash kept by the engine | SHA-384, written `sha384:<hex>` | `osc::remote_auth::DIGEST` | as long as the token |
| Pairing code | 12 symbols of a 32-symbol alphabet (60 bits) | `osc::remote_auth::RemoteAuth::begin_code` | 10 minutes, one use, 5 wrong tries per minute and address; dropped earlier when withdrawn alone (`withdraw_code`), replaced by a newer code for its name, or its name revoked |
| Random source | the operating system's, through `aws-lc-rs` | `aws_lc_rs::rand::SystemRandom` | — |

### Why these

- **Hybrid key exchange first.** The traffic of a control session can be
  recorded now and attacked later. With `X25519MLKEM768` it stays private
  unless both X25519 and ML-KEM-768 are broken. The classical groups remain
  for a client that has not got the hybrid one, the 384-bit curve before the
  256-bit ones. A TLS server takes the first group of its client's list
  that it has: the engine's list bounds what is accepted, and the order is
  Studio's. A third-party client that lists a classical group first gets
  that group, even if it has the hybrid one further down.
- **One suite.** `TLS_AES_128_GCM_SHA256` is out for its key size, and
  `TLS_CHACHA20_POLY1305_SHA256` because TLS 1.3 ties it to SHA-256 for the
  handshake and the key schedule. Neither is offered or accepted. If
  AES-GCM has to go, ChaCha20-Poly1305 is one line away in both `provider`
  functions.
- **P-384 for the identity.** The identity is a long-lived key: a client
  pins it once and trusts it for years. The libraries we use can carry a
  post-quantum signature in a TLS certificate only on its own (`rcgen` 0.14
  makes ML-DSA certificates and `rustls`' `aws-lc-rs` provider verifies
  them), not as a hybrid with a classical one, and our rules want ML-DSA
  only in a hybrid; a 256-bit curve is not where a long-lived key should
  start either. P-384 is a stopgap, to be replaced by a hybrid ML-DSA
  identity when `rustls` and `rcgen` have one; see "Changing an algorithm"
  for what that takes.
- **SHA-384** for the fingerprint, the token hashes, the certificate's
  signature and the handshake: no 256-bit digest anywhere in the listener.

### Changing an algorithm

Nothing stored or exchanged fixes an algorithm or a size:

- A fingerprint and a token hash carry the name of their digest
  (`sha384:…`), and are checked with the digest they name. Both ends accept
  `sha384` and `sha512`; a new one is a line in `digest_algorithm` on each
  side, and `DIGEST` picks the one new values are written with. Hashes
  already written keep working.
- `remote-identity.pem` holds a PKCS#8 key and a certificate, which say what
  they are. An identity of another kind is read as it is, and the engine
  says so in its log at every start; only a new identity is made with the
  current algorithm. Replacing an identity means deleting the file: every
  client must then be paired again, because the fingerprint it pinned is
  gone. The engine never does that on its own: a `remote-identity.pem`
  that cannot be read, or is not a certificate and its key, keeps the
  authenticated listener off and is left as it is; a new identity is made
  only when there is no file.
- Both credential files are their owner's only: mode 0600 on Unix; on
  Windows a protected DACL (SYSTEM, administrators, owner; nothing
  inherited from the shared config directory), set when the file is created
  and set again each time the engine reads it, on the very handle it reads
  from (opened without following a link, its type and owner checked there);
  if any of that fails, nothing is read. The installer and Studio
  grant the config directory inheritably, never recursively. A credential
  file owned by another account (one a user left at that name before the
  engine wrote it) is never read: the listener stays off, or nobody is let
  in and nothing can be paired, until an administrator deletes it. A client
  list that cannot be read is kept as it is, and blocks pairing too. On
  Windows the two files change owner only when the renderer service is
  installed (to its account) or removed (to the account removing it):
  `orender hand-remote-files`, elevated, sets the owner and the protected
  DACL together on one handle, after the same checks as a read, with the
  folder held where it is, and only for a file of SYSTEM's, the
  administrators', its own account's or the service's, to which no other
  account has access already. No key is made, read or copied for it.
- `remote-clients.json` (engine) and `remote-engines.json` (Studio) carry a
  `version`. A file of another version, or one that does not read at all,
  is not guessed at: the engine lets nobody in, Studio asks to pair again,
  and the file is moved aside (`remote-clients.unread.json`,
  `remote-engines.unread.json`) so that the next pairing does not write
  over it.
- The pairing link is `omniphony://host:port/?fp=<digest>:<hex>&code=<code>`.
- The key-exchange and suite lists are one function on each side.

The algorithms are not selectable from `config.yaml`. The lists above are
the policy; a configuration key could only weaken it, and both ends would
have to agree on it.

### Not post-quantum yet

The engine's signature in the handshake is classical (ECDSA P-384). An
attacker who can forge it in real time could impersonate the engine to a
client; recorded traffic stays protected by the key exchange. This is the
part to revisit first.

## Dependencies

| Crate | Used for | Notes |
|---|---|---|
| `rustls` 0.23 | TLS 1.3, both ends | `aws_lc_rs` provider named explicitly on every configuration; no process-wide default is installed |
| `aws-lc-rs` 1 (`aws-lc-sys`) | key exchange, AEAD, signatures, digests, random | AWS-LC built from C at compile time: `cc` on the common targets, cmake otherwise; `prebuilt-nasm` so a Windows build needs no NASM. The two Arch recipes (`packaging/arch`) always build this bundled copy (`AWS_LC_SYS_USE_SYSTEM=0`): an AWS-LC update reaches those packages only when `aws-lc-sys` is updated in the lockfiles and they are rebuilt. Every other build leaves the choice to the crate, which links a usable AWS-LC installed on the system if it finds one, and builds its own otherwise |
| `rcgen` 0.14 | the self-signed certificate | engine only (and Studio's tests); 0.14 can also make ML-DSA keys and certificates with the `aws_lc_rs` feature we build it with, which nothing of ours uses (see the P-384 note above) |
| `ureq` 3 | Studio's outgoing HTTPS client | built with `rustls-no-provider`: takes the `aws-lc-rs` provider `host/https.rs` resolves from the policy, and has none of its own |
| `webpki-roots` | the Mozilla roots Studio's HTTPS client checks servers against | bundled at build time |

### Studio's outgoing HTTPS

Both callers, the release check (`host/services/updates.rs`) and the SOFA
catalogue browser and download (`host/commands/sofa.rs`), get their client
from `host/https.rs`, which resolves a table of algorithm names (`POLICY`)
into an `aws-lc-rs` provider for `ureq`: TLS 1.3 only; key exchange
`X25519MLKEM768`, then P-384, X25519, P-256; AES-256-GCM and
ChaCha20-Poly1305 only. A name the provider does not know fails the first
request (and a test), rather than being skipped. `ureq` 3 builds the
`rustls` configuration itself and enables every protocol version; a rustls
client only offers a version it has a cipher suite for, so the provider's
TLS 1.3-only suites keep it to TLS 1.3 (the policy is refused if its suites
and versions disagree, and a test checks that a TLS 1.2-only server is
refused). `ureq` brings no provider of its own, so `ring` is not compiled
into Studio. Servers are checked
against the public web PKI (`webpki-roots`); a plain `http://` URL, a
redirect to one included, is refused before any connection. This client
carries no secret of ours: what it protects is the integrity of what is
downloaded (a release notice, a SOFA file) and the privacy of what is asked.
On 2026-12-19 the GitHub API negotiated X25519 and `sofacoustics.org`
P-384 (neither offers the hybrid group yet), GitHub's release-asset hosts
`X25519MLKEM768`.

### Build time: the PipeWire package archive

The release and integration builds on Ubuntu 22.04 install PipeWire's
development package from the `pipewire-debian/pipewire-upstream` PPA. Its key
(RSA-4096, fingerprint `FC43B7352BCC0EC8AF2EEB8B25088A0359807596`) is kept in
the repository, `.github/keys/pipewire-upstream-ppa.asc`, and apt accepts that
archive's index under that key alone (`signed-by`,
`.github/actions/install-linux-deps/install.sh`). The key is the archive
owner's, so its algorithm is not ours to choose. It has no expiry date and
lives until they rotate it; the builds then fail until the new one is reviewed
and committed. No download of a key at build time replaces it.

### Not cryptography: store names

Studio names a file it uploads to an engine's store after where it is on
this machine (`engine_files::store_name`): its own name tagged with the
first 32 bits of the SHA-384 of its absolute path. That digest only tells
two local files of the same name apart; nothing is checked or protected
with it, and a collision only makes two files share a name, as every
upload did before.
