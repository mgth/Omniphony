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
    let Resolved { provider, versions } = resolve(policy)?;
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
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

/// An HTTP client that speaks [`POLICY`].
pub fn agent(connect: Duration, read: Duration) -> Result<ureq::Agent, String> {
    Ok(ureq::AgentBuilder::new()
        .tls_config(client_config()?)
        .timeout_connect(connect)
        .timeout_read(read)
        .build())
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
