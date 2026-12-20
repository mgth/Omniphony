//! The Studio's outgoing HTTPS: the release check and the SOFA catalogue.
//!
//! Both build their client here, so every request the Studio makes to the web
//! negotiates the same TLS, chosen by [`POLICY`] rather than by `ureq`'s
//! defaults (TLS 1.2 allowed, AES-128 suites offered).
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
//! P-256; AES-256-GCM and ChaCha20-Poly1305 only. Checked on 2026-12-19, every
//! host the Studio reaches accepts it: `api.github.com` (release check)
//! negotiates TLS 1.3 with X25519 and `sofacoustics.org` (SOFA catalogue) with
//! P-384, since neither offers the hybrid group yet; GitHub's release-asset
//! hosts (`objects.githubusercontent.com`,
//! `release-assets.githubusercontent.com`) negotiate `X25519MLKEM768`.
//!
//! Server certificates are checked against the Mozilla roots bundled at build
//! time (`webpki-roots`), as `ureq` did before.
//!
//! `ureq` takes the policy as a rustls `CryptoProvider` and builds the client
//! configuration itself, offering every protocol version rustls knows. A
//! rustls client only offers a version it has a cipher suite for, so the
//! provider's suites are what holds the connection to the policy's versions:
//! [`resolve`] refuses a policy whose suites and versions disagree, and
//! `tls12_server_is_refused` checks it end to end. `ureq` is built without a
//! provider of its own (`rustls-no-provider`), so neither `ring` nor a second
//! `aws-lc-rs` configuration is compiled in.
//!
//! The client speaks HTTPS and nothing else: a plain `http://` URL, including
//! one a server redirects to, is refused before any connection is opened, so
//! no answer reaches the Studio without passing through the policy. Every
//! client of the Studio is built here, which `only_this_module_builds_clients`
//! holds to.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustls::crypto::CryptoProvider;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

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

/// Look up every name of `policy` in the `aws-lc-rs` provider, keeping the
/// policy's order. Any name it does not know is an error, never skipped: a
/// policy that silently lost its first choice would still connect, with less
/// than it says.
///
/// The suites must also match the versions exactly: `ureq` offers every
/// version that has a suite, so a suite for a version the policy leaves out
/// would bring that version back, and a version with no suite would never be
/// offered.
fn resolve(policy: &TlsPolicy) -> Result<CryptoProvider, String> {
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
    for suite in &cipher_suites {
        let version = suite.version().version;
        if !versions.iter().any(|v| v.version == version) {
            return Err(format!(
                "TLS policy: cipher suite {:?} is for {version:?}, which the policy leaves out",
                suite.suite()
            ));
        }
    }
    for version in &versions {
        if !cipher_suites
            .iter()
            .any(|s| s.version().version == version.version)
        {
            return Err(format!(
                "TLS policy: no cipher suite for {:?}",
                version.version
            ));
        }
    }
    Ok(CryptoProvider {
        cipher_suites,
        kx_groups,
        ..default_provider()
    })
}

/// A rustls client configuration made from [`POLICY`] and the bundled roots
/// the way `ureq` makes its own (every protocol version, the provider's
/// suites deciding which are offered). The agent never uses it: the network
/// test connects with it to report what each host negotiates. What the agent
/// itself offers is checked on the wire, by `agent_offers_the_policy`.
#[cfg(test)]
fn build_config(policy: &TlsPolicy) -> Result<rustls::ClientConfig, String> {
    use rustls::{ClientConfig, RootCertStore};

    let provider = resolve(policy)?;
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    Ok(ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(rustls::ALL_VERSIONS)
        .map_err(|e| format!("TLS policy: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

/// [`POLICY`]'s provider, resolved once and shared.
fn policy_provider() -> Result<Arc<CryptoProvider>, String> {
    static PROVIDER: OnceLock<Result<Arc<CryptoProvider>, String>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| resolve(&POLICY).map(Arc::new))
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
    pub fn get(&self, url: &str) -> Request {
        Request(self.0.get(url))
    }
}

/// A request from a [`Client`]: headers, then [`Request::call`]. It wraps
/// `ureq`'s request builder rather than handing it out, because that one can
/// override the agent's configuration for one request (`.config()`), and
/// with it `https_only`, without naming `ureq`.
pub struct Request(ureq::RequestBuilder<ureq::typestate::WithoutBody>);

impl Request {
    /// Set a request header.
    pub fn header(self, name: &str, value: &str) -> Self {
        Request(self.0.header(name, value))
    }

    /// Send the request. A status of 400 or more is an error, as in ureq 2.
    pub fn call(self) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
        self.0.call()
    }
}

/// A [`Client`] with these timeouts: `connect` to open the connection, `read`
/// for each read from it (headers and body alike, so a long download is not
/// cut short while data keeps coming).
pub fn agent(connect: Duration, read: Duration) -> Result<Client, String> {
    Ok(Client(agent_with(
        policy_provider()?,
        RootCerts::WebPki,
        connect,
        read,
    )))
}

fn agent_with(
    provider: Arc<CryptoProvider>,
    roots: RootCerts,
    connect: Duration,
    read: Duration,
) -> ureq::Agent {
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(provider)
        .root_certs(roots)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        // ureq follows a redirect to `http://` unless told not to, which would
        // hand the caller an answer no TLS ever protected.
        .https_only(true)
        // ureq 3 reads a proxy from the environment by default; ureq 2 did
        // not, and nothing in the Studio asks for one.
        .proxy(None)
        .timeout_connect(Some(connect))
        .timeout_per_read(Some(read))
        .build()
        .new_agent()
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

    /// The resolved provider, in the policy's order. What the agent actually
    /// sends is checked on the wire by `agent_offers_the_policy`.
    #[test]
    fn provider_has_tls13_hybrid_first_and_strong_suites_only() {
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
        // A suite for a version the policy leaves out would bring that
        // version back through ureq, which offers every version that has one.
        assert!(
            bad(TlsPolicy {
                cipher_suites: &[
                    "TLS13_AES_256_GCM_SHA384",
                    "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384"
                ],
                ..POLICY
            })
            .contains("which the policy leaves out")
        );
        assert!(
            bad(TlsPolicy {
                versions: &["TLSv1_3", "TLSv1_2"],
                ..POLICY
            })
            .contains("no cipher suite for TLSv1_2")
        );
    }

    /// What a client offered in its ClientHello, by rustls' names.
    #[derive(Debug, Default)]
    struct Offer {
        cipher_suites: Vec<String>,
        groups: Vec<String>,
    }

    /// Serves the one certificate and records each ClientHello's offer.
    #[derive(Debug)]
    struct Recorder {
        key: Arc<rustls::sign::CertifiedKey>,
        offers: Arc<std::sync::Mutex<Vec<Offer>>>,
    }

    impl rustls::server::ResolvesServerCert for Recorder {
        fn resolve(
            &self,
            hello: rustls::server::ClientHello<'_>,
        ) -> Option<Arc<rustls::sign::CertifiedKey>> {
            let offer = Offer {
                cipher_suites: names(hello.cipher_suites(), |s| format!("{s:?}")),
                groups: names(hello.named_groups().unwrap_or_default(), |g| {
                    format!("{g:?}")
                }),
            };
            self.offers.lock().unwrap().push(offer);
            Some(self.key.clone())
        }
    }

    /// A TLS server on loopback speaking `versions`, with a certificate from a
    /// throwaway CA, that answers every request with `response`. Returns its
    /// port, the CA's certificate, and what each client offered.
    fn tls_server(
        response: String,
        versions: &[&'static rustls::SupportedProtocolVersion],
    ) -> (
        u16,
        ureq::tls::Certificate<'static>,
        Arc<std::sync::Mutex<Vec<Offer>>>,
    ) {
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
        let ca_cert = ureq::tls::Certificate::from_der(ca.der()).to_owned();

        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let certified = rustls::sign::CertifiedKey::from_der(
            vec![cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            &provider,
        )
        .unwrap();
        let offers = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(versions)
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(Recorder {
                key: Arc::new(certified),
                offers: offers.clone(),
            }));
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
        (port, ca_cert, offers)
    }

    /// [`agent`]'s client, trusting only `ca`.
    fn test_agent(ca: ureq::tls::Certificate<'static>) -> Client {
        let timeout = Duration::from_secs(5);
        Client(agent_with(
            policy_provider().unwrap(),
            RootCerts::Specific(Arc::new(vec![ca])),
            timeout,
            timeout,
        ))
    }

    /// The control for the redirect test: the same server, answering instead
    /// of redirecting, is reachable through the policy.
    #[test]
    fn agent_reaches_a_tls13_server() {
        let body = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
        let (port, ca, _) = tls_server(body.to_string(), &[&rustls::version::TLS13]);
        let answer = test_agent(ca)
            .get(&format!("https://127.0.0.1:{port}/"))
            .call()
            .unwrap()
            .into_body()
            .read_to_string()
            .unwrap();
        assert_eq!(answer, "ok");
    }

    /// What the agent offers on the wire, read from its ClientHello: `ureq`
    /// builds the rustls configuration itself, so this, not the provider, is
    /// what a server sees. The policy's suites and groups, in its order, and
    /// nothing else.
    #[test]
    fn agent_offers_the_policy() {
        let body = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
        let (port, ca, offers) = tls_server(body.to_string(), &[&rustls::version::TLS13]);
        test_agent(ca)
            .get(&format!("https://127.0.0.1:{port}/"))
            .call()
            .unwrap();
        let offers = offers.lock().unwrap();
        let [offer] = offers.as_slice() else {
            panic!("expected one handshake: {offers:?}");
        };
        assert_eq!(offer.cipher_suites, POLICY.cipher_suites, "{offer:?}");
        assert_eq!(offer.groups, POLICY.kx_groups, "{offer:?}");
    }

    /// A server that only speaks TLS 1.2 is refused, though ureq builds its
    /// configuration with every version: the policy's suites are TLS 1.3
    /// only, so the client never offers 1.2, and the server, which has 1.2
    /// suites for this key, answers the hello with a `protocol_version`
    /// alert. (rustls' error reaches ureq's caller through `io::Error`.)
    #[test]
    fn tls12_server_is_refused() {
        let body = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
        let (port, ca, _) = tls_server(body.to_string(), &[&rustls::version::TLS12]);
        let error = test_agent(ca)
            .get(&format!("https://127.0.0.1:{port}/"))
            .call()
            .unwrap_err();
        assert!(error.to_string().contains("ProtocolVersion"), "{error}");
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
        let (port, ca, _) = tls_server(redirect, &[&rustls::version::TLS13]);
        let error = test_agent(ca)
            .get(&format!("https://127.0.0.1:{port}/"))
            .call()
            .unwrap_err();
        assert!(matches!(error, ureq::Error::RequireHttpsOnly(_)), "{error}");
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
        assert!(matches!(error, ureq::Error::RequireHttpsOnly(_)), "{error}");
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

        let config = Arc::new(build_config(&POLICY).unwrap());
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

            // And through the agent itself, which builds its own
            // configuration from the provider: any HTTP answer, an error
            // status included, means the TLS handshake went through.
            let timeout = Duration::from_secs(10);
            match agent(timeout, timeout)
                .unwrap()
                .get(&format!("https://{host}/"))
                .call()
            {
                Ok(_) | Err(ureq::Error::StatusCode(_)) => {}
                Err(error) => panic!("{host} through the agent: {error}"),
            }
        }
    }
}
