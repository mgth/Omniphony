//! The Studio's outgoing HTTPS: the release check and the SOFA catalogue.
//!
//! Both build their client here, so every request the Studio makes to the web
//! negotiates the same TLS, chosen by [`POLICY`] rather than by `ureq`'s
//! defaults (TLS 1.2 allowed, `ring` with no post-quantum key exchange,
//! AES-128 suites offered).
//!
//! The policy is a table of algorithm names, resolved against the `aws-lc-rs`
//! provider when the first client is built. Replacing an algorithm, or
//! reordering the preference, is an edit to the table; the code that builds
//! the connection does not name any algorithm. A name the provider does not
//! know is an error on the first request, and `policy_resolves` catches it
//! before it ships.
//!
//! The table follows the workspace's crypto rules: TLS 1.3 only; the hybrid
//! `X25519MLKEM768` exchange first, then the classical P-384, X25519 and
//! P-256; AES-256-GCM and ChaCha20-Poly1305 only. Checked on 2026-12-12, every
//! host the Studio reaches accepts it: `api.github.com` (release check) and
//! `sofacoustics.org` (SOFA catalogue) negotiate TLS 1.3 with X25519, since
//! neither offers the hybrid group yet; GitHub's release-asset hosts
//! (`objects.githubusercontent.com`, `release-assets.githubusercontent.com`)
//! negotiate `X25519MLKEM768`.
//!
//! Server certificates are checked against the Mozilla roots bundled at build
//! time (`webpki-roots`), as `ureq` did before.
//!
//! The client speaks HTTPS and nothing else: a plain `http://` URL, including
//! one a server redirects to, is refused before any connection is opened, so
//! no answer reaches the Studio without passing through the policy. Every
//! client of the Studio is built here, which `only_this_module_builds_clients`
//! holds to.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustls::crypto::CryptoProvider;
use rustls::{ClientConfig, RootCertStore, SupportedProtocolVersion};

/// Algorithms by name, in order of preference.
///
/// Names are rustls' own spellings of the IANA registries (`{:?}` of
/// `ProtocolVersion`, `NamedGroup` and `CipherSuite`).
#[derive(Clone, Copy, Debug)]
pub struct TlsPolicy {
    pub versions: &'static [&'static str],
    pub kx_groups: &'static [&'static str],
    pub cipher_suites: &'static [&'static str],
}

/// The policy of every outgoing HTTPS request.
pub const POLICY: TlsPolicy = TlsPolicy {
    versions: &["TLSv1_3"],
    kx_groups: &["X25519MLKEM768", "secp384r1", "X25519", "secp256r1"],
    cipher_suites: &["TLS13_AES_256_GCM_SHA384", "TLS13_CHACHA20_POLY1305_SHA256"],
};

/// A policy turned into what rustls takes.
struct Resolved {
    provider: CryptoProvider,
    versions: Vec<&'static SupportedProtocolVersion>,
}

/// Look up every name of `policy` in the `aws-lc-rs` provider, keeping the
/// policy's order. Any name it does not know is an error, never skipped: a
/// policy that silently lost its first choice would still connect, with less
/// than it says.
fn resolve(policy: &TlsPolicy) -> Result<Resolved, String> {
    use rustls::crypto::aws_lc_rs::{ALL_CIPHER_SUITES, ALL_KX_GROUPS, default_provider};

    fn pick<T: Copy>(
        kind: &str,
        names: &[&str],
        all: &[T],
        name_of: impl Fn(&T) -> String,
    ) -> Result<Vec<T>, String> {
        if names.is_empty() {
            return Err(format!("TLS policy: no {kind}"));
        }
        names
            .iter()
            .map(|name| {
                all.iter()
                    .find(|item| name_of(item) == *name)
                    .copied()
                    .ok_or_else(|| format!("TLS policy: unknown {kind} {name}"))
            })
            .collect()
    }

    let versions = pick(
        "protocol version",
        policy.versions,
        rustls::ALL_VERSIONS,
        |v| format!("{:?}", v.version),
    )?;
    let kx_groups = pick("key exchange group", policy.kx_groups, ALL_KX_GROUPS, |g| {
        format!("{:?}", g.name())
    })?;
    let cipher_suites = pick(
        "cipher suite",
        policy.cipher_suites,
        ALL_CIPHER_SUITES,
        |s| format!("{:?}", s.suite()),
    )?;
    Ok(Resolved {
        provider: CryptoProvider {
            cipher_suites,
            kx_groups,
            ..default_provider()
        },
        versions,
    })
}

fn build_config(policy: &TlsPolicy) -> Result<ClientConfig, String> {
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    build_config_with_roots(policy, roots)
}

fn build_config_with_roots(
    policy: &TlsPolicy,
    roots: RootCertStore,
) -> Result<ClientConfig, String> {
    let Resolved { provider, versions } = resolve(policy)?;
    Ok(ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&versions)
        .map_err(|e| format!("TLS policy: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

/// [`POLICY`]'s client configuration, built once and shared.
fn client_config() -> Result<Arc<ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| build_config(&POLICY).map(Arc::new))
        .clone()
}

/// An HTTPS client that speaks [`POLICY`].
///
/// It wraps the `ureq` agent rather than handing it out, so no code outside
/// this module has a reason to name `ureq` at all, and the guard test can
/// refuse every mention of it there.
#[derive(Clone)]
pub struct Client(ureq::Agent);

impl Client {
    /// A GET request to `url`, sent with `.call()`.
    pub fn get(&self, url: &str) -> ureq::Request {
        self.0.get(url)
    }
}

/// A [`Client`] with these timeouts.
pub fn agent(connect: Duration, read: Duration) -> Result<Client, String> {
    Ok(Client(agent_with(client_config()?, connect, read)))
}

fn agent_with(config: Arc<ClientConfig>, connect: Duration, read: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .tls_config(config)
        // ureq follows a redirect to `http://` unless told not to, which would
        // hand the caller an answer no TLS ever protected.
        .https_only(true)
        .timeout_connect(connect)
        .timeout_read(read)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names<T>(items: &[T], name_of: impl Fn(&T) -> String) -> Vec<String> {
        items.iter().map(name_of).collect()
    }

    #[test]
    fn policy_resolves() {
        build_config(&POLICY).expect("POLICY names only what aws-lc-rs provides");
    }

    /// What a connection will offer, read back from the built configuration
    /// rather than from the table, so a change in how it is built shows here.
    #[test]
    fn config_offers_tls13_hybrid_first_and_strong_suites_only() {
        let Resolved { versions, .. } = resolve(&POLICY).unwrap();
        assert_eq!(
            names(&versions, |v| format!("{:?}", v.version)),
            ["TLSv1_3"]
        );

        let config = build_config(&POLICY).unwrap();
        let provider = config.crypto_provider();
        assert_eq!(
            names(&provider.kx_groups, |g| format!("{:?}", g.name())),
            ["X25519MLKEM768", "secp384r1", "X25519", "secp256r1"],
        );
        assert_eq!(
            names(&provider.cipher_suites, |s| format!("{:?}", s.suite())),
            ["TLS13_AES_256_GCM_SHA384", "TLS13_CHACHA20_POLY1305_SHA256"],
        );
        for suite in &provider.cipher_suites {
            assert_eq!(suite.version().version, rustls::ProtocolVersion::TLSv1_3);
        }
    }

    #[test]
    fn unknown_or_missing_names_are_errors() {
        let bad = |policy: TlsPolicy| resolve(&policy).err().unwrap_or_default();
        assert!(
            bad(TlsPolicy {
                kx_groups: &["X25519MLKEM768", "nope"],
                ..POLICY
            })
            .contains("nope")
        );
        assert!(
            bad(TlsPolicy {
                cipher_suites: &["TLS13_RC4"],
                ..POLICY
            })
            .contains("TLS13_RC4")
        );
        assert!(
            bad(TlsPolicy {
                versions: &["SSLv3"],
                ..POLICY
            })
            .contains("SSLv3")
        );
        assert!(
            bad(TlsPolicy {
                kx_groups: &[],
                ..POLICY
            })
            .contains("no key exchange group")
        );
    }

    /// A TLS 1.3 server on loopback, with a certificate from a throwaway CA,
    /// that answers every request with `response`. Returns its port and the
    /// CA's root store.
    fn tls_server(response: String) -> (u16, RootCertStore) {
        use std::io::{Read, Write};

        let ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).unwrap();
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let issuer = rcgen::Issuer::new(ca_params, ca_key);
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).unwrap();
        let cert = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()])
            .unwrap()
            .signed_by(&key, &issuer)
            .unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(ca.der().clone()).unwrap();

        let server = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap();
        let server = Arc::new(server);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for sock in listener.incoming() {
                let Ok(mut sock) = sock else { return };
                let mut conn = rustls::ServerConnection::new(server.clone()).unwrap();
                let mut tls = rustls::Stream::new(&mut conn, &mut sock);
                let mut request = Vec::new();
                let mut byte = [0u8; 1];
                while !request.ends_with(b"\r\n\r\n") {
                    match tls.read(&mut byte) {
                        Ok(1) => request.push(byte[0]),
                        _ => break,
                    }
                }
                let _ = tls.write_all(response.as_bytes());
                let _ = tls.flush();
            }
        });
        (port, roots)
    }

    fn test_agent(roots: RootCertStore) -> ureq::Agent {
        let config = build_config_with_roots(&POLICY, roots).unwrap();
        let timeout = Duration::from_secs(5);
        agent_with(Arc::new(config), timeout, timeout)
    }

    /// The control for the redirect test: the same server, answering instead
    /// of redirecting, is reachable through the policy.
    #[test]
    fn agent_reaches_a_tls13_server() {
        let body = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
        let (port, roots) = tls_server(body.to_string());
        let answer = test_agent(roots)
            .get(&format!("https://127.0.0.1:{port}/"))
            .call()
            .unwrap()
            .into_string()
            .unwrap();
        assert_eq!(answer, "ok");
    }

    /// A redirect from HTTPS to plain HTTP is refused, and the plain address
    /// never sees a connection.
    #[test]
    fn redirect_to_plain_http_is_refused() {
        let plain = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let plain_port = plain.local_addr().unwrap().port();
        plain.set_nonblocking(true).unwrap();
        let redirect = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{plain_port}/\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let (port, roots) = tls_server(redirect);
        let error = test_agent(roots)
            .get(&format!("https://127.0.0.1:{port}/"))
            .call()
            .unwrap_err();
        assert_eq!(
            error.kind(),
            ureq::ErrorKind::InsecureRequestHttpsOnly,
            "{error}"
        );
        assert!(
            plain.accept().is_err(),
            "the plain HTTP address was contacted"
        );
    }

    /// A plain `http://` URL is refused outright.
    #[test]
    fn plain_http_url_is_refused() {
        let timeout = Duration::from_secs(1);
        let error = agent(timeout, timeout)
            .unwrap()
            .get("http://127.0.0.1:9/")
            .call()
            .unwrap_err();
        assert_eq!(
            error.kind(),
            ureq::ErrorKind::InsecureRequestHttpsOnly,
            "{error}"
        );
    }

    /// The lines of `text` that mention `ureq` as a word: a path, an import,
    /// a rename, a glob or a comment alike.
    fn ureq_mentions(text: &str) -> Vec<usize> {
        let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        let bytes = text.as_bytes();
        text.match_indices("ureq")
            .filter(|(at, _)| {
                let before = at.checked_sub(1).map(|i| bytes[i]);
                let after = bytes.get(at + 4).copied();
                !before.is_some_and(ident) && !after.is_some_and(ident)
            })
            .map(|(at, _)| text[..at].lines().count().max(1))
            .collect()
    }

    #[test]
    fn ureq_mentions_catches_every_way_in() {
        for (source, line) in [
            ("use ureq::Agent;\nfn f() { Agent::new(); }", 1),
            ("use ureq::Agent as Client;\nfn f() { Client::new(); }", 1),
            ("use ureq::{AgentBuilder};", 1),
            ("use ureq::*;", 1),
            ("use ureq as http;", 1),
            ("fn f() { let _ = ureq::Agent::new(); }", 1),
            ("fn f() {\n    ureq::get(\"http://x/\");\n}", 2),
            ("fn f() -> ureq::Agent { todo!() }", 1),
        ] {
            assert_eq!(ureq_mentions(source), [line], "{source}");
        }
        assert!(ureq_mentions("let sureq = 1; let ureq_like = 2;").is_empty());
    }

    /// Nothing else in the Studio builds an HTTP client or uses ureq's default
    /// one, which would leave the policy and `https_only` behind. No source of
    /// the workspace (the app, the core, the scene, the examples) other than
    /// this module mentions `ureq`: callers hold a [`Client`], so a mention
    /// elsewhere can only be a new way around it.
    #[test]
    fn only_this_module_builds_clients() {
        let core = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let workspace = core.parent().unwrap();
        let mut stack: Vec<_> = ["src", "core/src", "scene/src", "examples"]
            .iter()
            .map(|dir| workspace.join(dir))
            .filter(|dir| dir.is_dir())
            .collect();
        assert!(stack.len() >= 3, "workspace layout moved: {stack:?}");
        let mut offenders = Vec::new();
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "rs")
                    && path != core.join("src/host/https.rs")
                {
                    let text = std::fs::read_to_string(&path).unwrap();
                    for line in ureq_mentions(&text) {
                        offenders.push(format!("{}:{line}", path.display()));
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "use host::https::agent, and leave ureq to that module: {offenders:?}"
        );
    }

    /// The hosts the Studio reaches accept the policy. Network: run with
    /// `cargo test -p omniphony-studio-core https -- --ignored`.
    #[test]
    #[ignore = "needs the network"]
    fn reachable_hosts_accept_the_policy() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let config = client_config().unwrap();
        for host in [
            "api.github.com",
            "sofacoustics.org",
            "release-assets.githubusercontent.com",
        ] {
            let name = rustls::pki_types::ServerName::try_from(host).unwrap();
            let mut conn = rustls::ClientConnection::new(config.clone(), name).unwrap();
            let mut sock = TcpStream::connect((host, 443)).unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut tls = rustls::Stream::new(&mut conn, &mut sock);
            write!(
                tls,
                "HEAD / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let mut first = [0u8; 12];
            tls.read_exact(&mut first).unwrap();
            assert!(first.starts_with(b"HTTP/1.1 "), "{host}: {first:?}");
            eprintln!(
                "{host}: {:?} {:?} {:?}",
                conn.protocol_version().unwrap(),
                conn.negotiated_key_exchange_group().unwrap().name(),
                conn.negotiated_cipher_suite().unwrap().suite(),
            );
        }
    }
}
