//! The authenticated listener end to end (`docs/remote-control.md`, part B):
//! a real engine listener, a real TLS client that pins the certificate, a
//! pairing asked over loopback and the roles it hands out.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use renderer::test_support::fixture_control;
use rosc::{OscMessage, OscPacket, OscType};
use runtime_control::osc_contract;
use runtime_control::osc_contract::stream::{MAX_PACKET, frame, read_frame};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};

use super::OscSender;
use super::test_support::{SERIAL, free_port_on_both, listen_on_both, test_sender};

/// One OSC stream connection, plain or inside TLS.
struct Wire<S> {
    stream: S,
}

impl<S: Read + Write> Wire<S> {
    fn send(&mut self, addr: &str, args: Vec<OscType>) {
        let bytes = rosc::encoder::encode(&OscPacket::Message(OscMessage {
            addr: addr.to_string(),
            args,
        }))
        .unwrap();
        self.stream.write_all(&frame(&bytes).unwrap()).unwrap();
        self.stream.flush().unwrap();
    }

    /// Every message up to `last` (included); `None` if the connection ends
    /// or stays silent first.
    fn until(&mut self, last: &str) -> Option<Vec<OscMessage>> {
        let mut messages = Vec::new();
        loop {
            let packet = read_frame(&mut self.stream, MAX_PACKET).ok()??;
            let (_, packet) = rosc::decoder::decode_udp(&packet).expect("an OSC packet");
            let mut found = false;
            flatten(packet, &mut |msg| {
                found |= msg.addr == last;
                messages.push(msg);
            });
            if found {
                return Some(messages);
            }
        }
    }

    /// Whether the engine has ended this connection: a sync it is sent goes
    /// unanswered (a live connection answers it, whatever its role).
    fn is_disconnected(&mut self) -> bool {
        let bytes = rosc::encoder::encode(&OscPacket::Message(OscMessage {
            addr: osc_contract::SYNC.to_string(),
            args: vec![OscType::Int(99)],
        }))
        .unwrap();
        let sent = self
            .stream
            .write_all(&frame(&bytes).unwrap())
            .and_then(|()| self.stream.flush());
        sent.is_err() || self.until(osc_contract::SYNC_ACK).is_none()
    }

    /// The next message alone.
    fn next(&mut self) -> Option<OscMessage> {
        let packet = read_frame(&mut self.stream, MAX_PACKET).ok()??;
        match rosc::decoder::decode_udp(&packet).ok()?.1 {
            OscPacket::Message(msg) => Some(msg),
            OscPacket::Bundle(_) => None,
        }
    }
}

fn flatten(packet: OscPacket, out: &mut impl FnMut(OscMessage)) {
    match packet {
        OscPacket::Message(msg) => out(msg),
        OscPacket::Bundle(bundle) => bundle.content.into_iter().for_each(|p| flatten(p, out)),
    }
}

fn text(msg: &OscMessage, index: usize) -> String {
    match msg.args.get(index) {
        Some(OscType::String(text)) => text.clone(),
        other => panic!("{}: argument {index} is {other:?}", msg.addr),
    }
}

fn s(text: &str) -> OscType {
    OscType::String(text.to_string())
}

/// Trusts the one certificate whose digest is `fingerprint`, as a paired
/// client does.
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
        if super::remote_auth::digest_matches(&self.fingerprint, end_entity.as_ref()) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("not the pinned certificate".into()))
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

type Tls = Wire<StreamOwned<ClientConnection, TcpStream>>;

fn tls_connect(port: u16, fingerprint: &str) -> Tls {
    tls_connect_with(port, fingerprint, super::tls::provider())
}

fn tls_connect_with(port: u16, fingerprint: &str, provider: Arc<CryptoProvider>) -> Tls {
    let config = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned {
            fingerprint: fingerprint.to_string(),
            provider,
        }))
        .with_no_client_auth();
    let name = ServerName::from(std::net::IpAddr::from(Ipv4Addr::LOCALHOST));
    let conn = ClientConnection::new(Arc::new(config), name).unwrap();
    let socket = TcpStream::connect(("127.0.0.1", port)).expect("the authenticated listener");
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    Wire {
        stream: StreamOwned::new(conn, socket),
    }
}

/// An engine with both listeners, and a connection to the loopback one.
struct Bench {
    _sender: OscSender,
    local: Wire<TcpStream>,
    control: Arc<renderer::live_params::RendererControl>,
    dir: PathBuf,
}

impl Bench {
    fn new(tag: &str) -> Self {
        Self::prepared(tag, |_| {})
    }

    /// As [`Bench::new`], with the config directory filled by `prepare`
    /// before the engine opens its listener.
    fn prepared(tag: &str, prepare: impl FnOnce(&std::path::Path)) -> Self {
        Self::built(tag, true, prepare)
    }

    /// An engine whose config sets no `render.remote_control_port`.
    fn without_listener(tag: &str) -> Self {
        Self::built(tag, false, |_| {})
    }

    fn built(tag: &str, remote: bool, prepare: impl FnOnce(&std::path::Path)) -> Self {
        let dir = std::env::temp_dir().join(format!("remote-tests-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        prepare(&dir);
        let control = fixture_control();
        let mut sender = test_sender();
        sender.attach_renderer_control(Arc::clone(&control));
        sender.set_remote_control(remote.then(|| SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)));
        sender.set_remote_control_dir(dir.clone());
        // Both transports: the local client connects over the stream one.
        let port = listen_on_both(
            &mut sender,
            std::iter::repeat_with(free_port_on_both).take(8),
        )
        .expect("no port free on both transports for the test listener");
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        Self {
            _sender: sender,
            local: Wire { stream },
            control,
            dir,
        }
    }

    /// Ask the engine something about pairing, from its own machine.
    fn ask(&mut self, addr: &str, args: Vec<OscType>) -> serde_json::Value {
        self.local.send(addr, args);
        let reply = self
            .local
            .until(osc_contract::PAIR_REPLY)
            .expect("a pairing request is answered");
        serde_json::from_str(&text(reply.last().unwrap(), 0)).unwrap()
    }

    /// Pair a new client: its connection, its token, the listener's port and
    /// the certificate's fingerprint.
    fn pair(&mut self, name: &str, role: &str) -> (Tls, String, u16, String) {
        let reply = self.ask(osc_contract::PAIR_BEGIN, vec![s(name), s(role)]);
        assert_eq!(reply["ok"], true, "{reply}");
        let port = reply["port"].as_u64().unwrap() as u16;
        let fingerprint = reply["fingerprint"].as_str().unwrap().to_string();
        let mut client = tls_connect(port, &fingerprint);
        client.send(osc_contract::PAIR, vec![s(reply["code"].as_str().unwrap())]);
        let token = client.next().expect("the token");
        assert_eq!(token.addr, osc_contract::PAIR_TOKEN);
        let ok = client.next().expect("the admission");
        assert_eq!(ok.addr, osc_contract::AUTH_OK);
        assert_eq!((text(&ok, 0), text(&ok, 1)), (role.into(), name.into()));
        (client, text(&token, 0), port, fingerprint)
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The refusals a client got for what it sent before a sync: `(address,
/// code)`, in order.
fn refusals(client: &mut Tls) -> Vec<(String, String)> {
    client.send(osc_contract::SYNC, vec![OscType::Int(1)]);
    client
        .until(osc_contract::SYNC_ACK)
        .expect("the sync is acked")
        .iter()
        .filter(|m| m.addr == osc_contract::STATE_CONTROL_ERROR)
        .map(|m| (text(m, 0), text(m, 1)))
        .collect()
}

#[test]
fn a_paired_administrator_controls_the_engine_but_never_its_bridges() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("admin");
    let (mut admin, token, port, fingerprint) = bench.pair("tablet", "admin");

    admin.send(osc_contract::REGISTER, vec![]);
    admin
        .until(osc_contract::STATE_SNAPSHOT_COMPLETE)
        .expect("the snapshot reaches an authenticated client");

    admin.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.25)]);
    admin.send(osc_contract::CONTROL_FILE_LIST, vec![s("hrtf")]);
    admin.send(
        osc_contract::CONTROL_RENDER_BRIDGE_PATH,
        vec![s("/usr/lib/evil.so")],
    );
    // Pairing is asked from the engine's machine, whatever the role.
    admin.send(osc_contract::PAIR_BEGIN, vec![s("friend"), s("admin")]);
    let seen = {
        admin.send(osc_contract::SYNC, vec![OscType::Int(1)]);
        admin.until(osc_contract::SYNC_ACK).expect("acked")
    };
    let errors: Vec<_> = seen
        .iter()
        .filter(|m| m.addr == osc_contract::STATE_CONTROL_ERROR)
        .map(|m| (text(m, 0), text(m, 1)))
        .collect();
    assert_eq!(
        errors,
        [(
            osc_contract::CONTROL_RENDER_BRIDGE_PATH.to_string(),
            osc_contract::CONTROL_ERROR_NOT_ALLOWED.to_string()
        )],
        "only the bridge path is refused to an administrator"
    );
    assert!(
        seen.iter().any(|m| m.addr == osc_contract::STATE_FILE_LIST),
        "an administrator lists the engine's stores"
    );
    let refused = seen
        .iter()
        .find(|m| m.addr == osc_contract::PAIR_REPLY)
        .expect("the pairing request is answered");
    let refused: serde_json::Value = serde_json::from_str(&text(refused, 0)).unwrap();
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(bench.control.live.read().master_gain, 0.25);

    // The token admits the client again, on a new connection.
    let mut again = tls_connect(port, &fingerprint);
    again.send(osc_contract::AUTH, vec![s(&token)]);
    let ok = again.next().expect("the admission");
    assert_eq!(ok.addr, osc_contract::AUTH_OK);
    assert_eq!(text(&ok, 0), "admin");

    // Another token does not, and the connection ends there.
    let mut stranger = tls_connect(port, &fingerprint);
    stranger.send(osc_contract::AUTH, vec![s("not-a-token")]);
    assert_eq!(
        stranger.next().map(|m| m.addr),
        Some(osc_contract::AUTH_REFUSED.to_string())
    );
    assert!(stranger.next().is_none(), "a refused connection is closed");

    let reply = bench.ask(osc_contract::PAIR_LIST, vec![]);
    assert_eq!(reply["clients"][0]["name"], "tablet", "{reply}");
    // A test is never the Windows service.
    assert_eq!(reply["service"], false, "{reply}");
    assert_eq!(reply["instance"], bench._sender.instance_epoch, "{reply}");
    // A paired engine's answers say nothing of a listener that is off.
    assert!(reply.get("listener").is_none(), "{reply}");

    // Revoking the client ends its connections and its token.
    let reply = bench.ask(osc_contract::PAIR_REVOKE, vec![s("tablet")]);
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(admin.is_disconnected(), "a revoked client is disconnected");
    let mut late = tls_connect(port, &fingerprint);
    late.send(osc_contract::AUTH, vec![s(&token)]);
    assert_eq!(
        late.next().map(|m| m.addr),
        Some(osc_contract::AUTH_REFUSED.to_string())
    );
    drop(bench);
}

/// A waiting code is taken back by naming it, and nothing else goes with
/// it: not a code for the name made since, not a client paired under the
/// name, and not one that used the code first.
#[test]
fn withdrawing_a_code_takes_back_that_code_alone() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("withdraw");
    let begin = |bench: &mut Bench, name: &str| {
        let reply = bench.ask(osc_contract::PAIR_BEGIN, vec![s(name), s("viewer")]);
        assert_eq!(reply["ok"], true, "{reply}");
        let port = reply["port"].as_u64().unwrap() as u16;
        let fingerprint = reply["fingerprint"].as_str().unwrap().to_string();
        (
            reply["code"].as_str().unwrap().to_string(),
            port,
            fingerprint,
        )
    };
    let withdraw = |bench: &mut Bench, name: &str, code: &str| {
        let reply = bench.ask(osc_contract::PAIR_WITHDRAW, vec![s(name), s(code)]);
        assert_eq!(reply["ok"], true, "{reply}");
        reply
    };
    let names = |reply: &serde_json::Value| -> Vec<String> {
        reply["clients"]
            .as_array()
            .unwrap()
            .iter()
            .map(|client| client["name"].as_str().unwrap().to_string())
            .collect()
    };

    // A code replaced by a newer one for the name is not waiting; the newer
    // one is, and nothing else is.
    let (first, port, fingerprint) = begin(&mut bench, "tablet");
    let (second, ..) = begin(&mut bench, "tablet");
    assert_eq!(withdraw(&mut bench, "tablet", &first)["withdrawn"], false);
    assert_eq!(withdraw(&mut bench, "phone", &second)["withdrawn"], false);
    assert_eq!(withdraw(&mut bench, "tablet", &second)["withdrawn"], true);
    let mut late = tls_connect(port, &fingerprint);
    late.send(osc_contract::PAIR, vec![s(&second)]);
    assert_eq!(
        late.next().map(|m| m.addr),
        Some(osc_contract::AUTH_REFUSED.to_string()),
        "a withdrawn code pairs nobody"
    );

    // A code for a paired name, withdrawn: the client stays, connected.
    let (mut phone, ..) = bench.pair("phone", "viewer");
    let (again, ..) = begin(&mut bench, "phone");
    let reply = withdraw(&mut bench, "phone", &again);
    assert_eq!(reply["withdrawn"], true, "{reply}");
    assert_eq!(names(&reply), ["phone"]);
    assert!(refusals(&mut phone).is_empty(), "the phone is still in");

    // A code used first: it no longer waits, and the client it paired stays.
    let (used, ..) = begin(&mut bench, "laptop");
    let mut laptop = tls_connect(port, &fingerprint);
    laptop.send(osc_contract::PAIR, vec![s(&used)]);
    assert_eq!(
        laptop.next().map(|m| m.addr),
        Some(osc_contract::PAIR_TOKEN.to_string())
    );
    assert_eq!(
        laptop.next().map(|m| m.addr),
        Some(osc_contract::AUTH_OK.to_string())
    );
    let reply = withdraw(&mut bench, "laptop", &used);
    assert_eq!(reply["withdrawn"], false, "{reply}");
    assert!(names(&reply).contains(&"laptop".to_string()), "{reply}");
    assert!(refusals(&mut laptop).is_empty(), "the laptop is still in");
    drop(bench);
}

/// A request meant for another engine instance (one that took the control
/// port after the one a client read) is refused and changes nothing; one
/// meant for this instance, or naming none, is carried out.
#[test]
fn a_request_meant_for_another_instance_changes_nothing() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("instance");
    let instance = bench._sender.instance_epoch;
    let other = OscType::Int(instance.wrapping_add(1));
    let (mut tablet, ..) = bench.pair("tablet", "viewer");
    let reply = bench.ask(osc_contract::PAIR_REVOKE, vec![s("tablet"), other.clone()]);
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["instance"], instance, "{reply}");
    let reply = bench.ask(
        osc_contract::PAIR_BEGIN,
        vec![s("phone"), s("viewer"), other],
    );
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(reply.get("code").is_none(), "{reply}");
    assert!(refusals(&mut tablet).is_empty(), "the tablet is still in");
    let reply = bench.ask(
        osc_contract::PAIR_REVOKE,
        vec![s("tablet"), OscType::Int(instance)],
    );
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(
        tablet.is_disconnected(),
        "revoked on the engine it was meant for"
    );

    // A withdrawal meant for another instance leaves the code waiting.
    let reply = bench.ask(osc_contract::PAIR_BEGIN, vec![s("phone"), s("viewer")]);
    let code = reply["code"].as_str().unwrap().to_string();
    let other = OscType::Int(instance.wrapping_add(1));
    let reply = bench.ask(
        osc_contract::PAIR_WITHDRAW,
        vec![s("phone"), s(&code), other.clone()],
    );
    assert_eq!(reply["ok"], false, "{reply}");
    // The instance is the last argument: an integer before it is not.
    let reply = bench.ask(
        osc_contract::PAIR_WITHDRAW,
        vec![s("phone"), s(&code), other, OscType::Int(instance)],
    );
    assert_eq!(reply["withdrawn"], true, "the code still waited: {reply}");
    drop(bench);
}

/// Pairing a name again replaces the client it named: the admin
/// connection still open under that name ends, its token stops working, and
/// the new client has only the role it was paired with now.
#[test]
fn pairing_a_name_again_ends_the_connections_it_had() {
    let mut bench = Bench::new("repair");
    let (mut admin, token, port, fingerprint) = bench.pair("tablet", "admin");
    assert!(refusals(&mut admin).is_empty());
    let (mut viewer, ..) = bench.pair("tablet", "viewer");
    assert!(
        admin.is_disconnected(),
        "the replaced admin is disconnected"
    );
    let mut late = tls_connect(port, &fingerprint);
    late.send(osc_contract::AUTH, vec![s(&token)]);
    assert_eq!(
        late.next().map(|m| m.addr),
        Some(osc_contract::AUTH_REFUSED.to_string())
    );
    assert!(refusals(&mut viewer).is_empty(), "the new client is in");
    drop(bench);
}

#[test]
fn a_viewer_watches_and_an_operator_keeps_to_the_live_controls() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("roles");
    let before = bench.control.live.read().master_gain;

    let (mut viewer, ..) = bench.pair("wall display", "viewer");
    viewer.send(osc_contract::REGISTER, vec![]);
    viewer
        .until(osc_contract::STATE_SNAPSHOT_COMPLETE)
        .expect("a viewer gets the state");
    viewer.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.1)]);
    assert_eq!(
        refusals(&mut viewer),
        [(
            osc_contract::CONTROL_GAIN.to_string(),
            osc_contract::CONTROL_ERROR_NOT_ALLOWED.to_string()
        )]
    );
    assert_eq!(bench.control.live.read().master_gain, before);

    let (mut operator, ..) = bench.pair("phone", "operator");
    operator.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.5)]);
    operator.send(osc_contract::CONTROL_SAVE_CONFIG, vec![]);
    assert_eq!(
        refusals(&mut operator),
        [(
            osc_contract::CONTROL_SAVE_CONFIG.to_string(),
            osc_contract::CONTROL_ERROR_NOT_ALLOWED.to_string()
        )]
    );
    assert_eq!(bench.control.live.read().master_gain, 0.5);
    drop(bench);
}

/// A client that pins another certificate does not talk to this engine, and
/// one that says nothing is not kept.
#[test]
fn a_client_pinning_another_certificate_refuses_the_engine() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("pin");
    let reply = bench.ask(osc_contract::PAIR_LIST, vec![]);
    let port = reply["port"].as_u64().unwrap() as u16;
    let mut client = tls_connect(port, &"0".repeat(64));
    let bytes = rosc::encoder::encode(&OscPacket::Message(OscMessage {
        addr: osc_contract::PAIR.into(),
        args: vec![s("AAAA-AAAA-AAAA")],
    }))
    .unwrap();
    assert!(
        client
            .stream
            .write_all(&frame(&bytes).unwrap())
            .and_then(|()| client.stream.flush())
            .is_err(),
        "the handshake fails before anything is sent"
    );
    drop(bench);
}

/// What a connection ends up with: the hybrid post-quantum key exchange and
/// AES-256-GCM with SHA-384 for a client that lists them first, as Studio
/// does; the first classical group of a client that has no hybrid one; and
/// nothing for a client that offers only a suite on SHA-256.
#[test]
fn the_key_exchange_is_hybrid_with_a_classical_fallback() {
    use rustls::crypto::aws_lc_rs::{cipher_suite, kx_group};
    use rustls::{CipherSuite, NamedGroup};

    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("kx");
    let (client, token, port, fingerprint) = bench.pair("tablet", "viewer");
    assert_eq!(
        client
            .stream
            .conn
            .negotiated_key_exchange_group()
            .map(|group| group.name()),
        Some(NamedGroup::X25519MLKEM768)
    );
    assert_eq!(
        client
            .stream
            .conn
            .negotiated_cipher_suite()
            .map(|suite| suite.suite()),
        Some(CipherSuite::TLS13_AES_256_GCM_SHA384)
    );
    drop(client);

    let classical = Arc::new(CryptoProvider {
        kx_groups: vec![kx_group::SECP384R1, kx_group::X25519, kx_group::SECP256R1],
        ..(*super::tls::provider()).clone()
    });
    let mut old = tls_connect_with(port, &fingerprint, classical);
    old.send(osc_contract::AUTH, vec![s(&token)]);
    assert_eq!(old.next().expect("admitted").addr, osc_contract::AUTH_OK);
    assert_eq!(
        old.stream
            .conn
            .negotiated_key_exchange_group()
            .map(|group| group.name()),
        Some(NamedGroup::secp384r1)
    );

    for suite in [
        cipher_suite::TLS13_AES_128_GCM_SHA256,
        cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
    ] {
        let weak = Arc::new(CryptoProvider {
            cipher_suites: vec![suite],
            ..(*super::tls::provider()).clone()
        });
        let mut refused = tls_connect_with(port, &fingerprint, weak);
        let StreamOwned { conn, sock } = &mut refused.stream;
        let mut handshake = Ok(());
        while conn.is_handshaking() && handshake.is_ok() {
            handshake = conn.complete_io(sock).map(|_| ());
        }
        assert!(handshake.is_err(), "{suite:?} is not accepted");
    }
}

/// A message far larger than a TLS record crosses the authenticated
/// connection whole: a 600 KB upload in one chunk (a stream client's chunk
/// is up to 512 KiB, the rest in a second) is stored byte for byte, and the
/// connection stays up.
#[test]
fn a_large_upload_crosses_the_authenticated_connection() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("large");
    let stores = bench.dir.join("stores");
    std::fs::create_dir_all(&stores).unwrap();
    *super::dispatch::TEST_STORES_DIR.lock().unwrap() = Some(stores.clone());
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            *super::dispatch::TEST_STORES_DIR.lock().unwrap() = None;
        }
    }
    let _restore = Restore;
    let (mut admin, ..) = bench.pair("big", "admin");

    let mut wav = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
    wav.extend((0..600_000u32).map(|i| (i * 7 % 251) as u8));
    let (first, second) = wav.split_at(512 * 1024);
    admin.send(
        osc_contract::CONTROL_FILE_UPLOAD_BEGIN,
        vec![s("filters"), s("big.wav"), OscType::Int(wav.len() as i32)],
    );
    admin.send(
        osc_contract::CONTROL_FILE_UPLOAD_CHUNK,
        vec![OscType::Int(0), OscType::Blob(first.to_vec())],
    );
    admin.send(
        osc_contract::CONTROL_FILE_UPLOAD_CHUNK,
        vec![OscType::Int(1), OscType::Blob(second.to_vec())],
    );
    admin.send(osc_contract::CONTROL_FILE_UPLOAD_END, vec![OscType::Int(2)]);
    assert_eq!(refusals(&mut admin), Vec::<(String, String)>::new());
    assert_eq!(std::fs::read(stores.join("filters/big.wav")).unwrap(), wav);
}

/// Two engines whose `osc_bind` names two loopback addresses, on one port
/// number (review remark 69): each takes its datagrams, its stream
/// connections and its pairing requests at its own address, and answers a
/// registered client from that address, the only one the client takes the
/// engine's datagrams from. Before, the stream transport and `orender pair`
/// went to 127.0.0.1 (the first engine's, for both), and replies came from
/// 127.0.0.1, which a Studio pointed at 127.0.0.2 dropped.
#[cfg(not(target_os = "macos"))] // only 127.0.0.1 is configured there
#[test]
fn engines_on_two_loopback_addresses_each_answer_at_their_own() {
    use crate::pairing_client::{PairingRequest, ask};
    use std::net::UdpSocket;
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let addresses = [Ipv4Addr::new(127, 0, 0, 2), Ipv4Addr::new(127, 0, 0, 3)];
    let dirs: Vec<PathBuf> = (0..2)
        .map(|i| {
            let dir = std::env::temp_dir().join(format!(
                "remote-tests-two-loopbacks-{i}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        })
        .collect();
    let start = |bind: Ipv4Addr, dir: &PathBuf, port: u16| {
        let mut sender =
            OscSender::listening_on(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1), bind).unwrap();
        sender.attach_renderer_control(fixture_control());
        sender.set_remote_control(Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)));
        sender.set_remote_control_dir(dir.clone());
        sender.start_listener(port, false).unwrap();
        (sender.is_listening() && sender.stream_bound_at_start()).then_some(sender)
    };
    // One port number free on both addresses and both transports.
    let (port, engines) = std::iter::repeat_with(free_port_on_both)
        .take(16)
        .find_map(|port| {
            let first = start(addresses[0], &dirs[0], port)?;
            let second = start(addresses[1], &dirs[1], port)?;
            Some((port, [first, second]))
        })
        .expect("no port free on both loopback addresses");

    let mut remote_ports = Vec::new();
    for address in addresses {
        // Datagrams: a client registered at the address hears the engine
        // from it.
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let register = rosc::encoder::encode(&OscPacket::Message(OscMessage {
            addr: osc_contract::REGISTER.to_string(),
            args: vec![],
        }))
        .unwrap();
        client.send_to(&register, (address, port)).unwrap();
        let mut buf = vec![0u8; 65_536];
        let (_, from) = client.recv_from(&mut buf).expect("the engine answers");
        assert_eq!(
            from.ip(),
            address,
            "answered from the address it was asked at"
        );

        // Stream and pairing: each engine's own listener, and its own
        // authenticated port.
        let answer = ask(
            address,
            port,
            &PairingRequest::Begin {
                name: "desk".into(),
                role: "viewer".into(),
            },
        )
        .expect("the engine at this address answers");
        remote_ports.push((
            answer.port.expect("the authenticated port"),
            answer.fingerprint.expect("the certificate"),
        ));
    }
    assert_ne!(
        remote_ports[0].0, remote_ports[1].0,
        "each address is its own engine's"
    );
    assert_ne!(
        remote_ports[0].1, remote_ports[1].1,
        "each its own identity"
    );
    drop(engines);
    for dir in dirs {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// An authenticated client may stay silent: the patience that bounds the
/// authentication ends with it. On Windows each duplicate of the socket has
/// its own timeouts, so lifting it on the accepted handle alone left the
/// reading half with it, and a client that only listens was dropped.
#[test]
fn a_silent_authenticated_client_outlasts_the_authentication_patience() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("silent");
    let (mut viewer, ..) = bench.pair("monitor", "viewer");
    std::thread::sleep(super::inbound::AUTH_PATIENCE + std::time::Duration::from_secs(1));
    assert!(
        !viewer.is_disconnected(),
        "a quiet connection is not a failed one"
    );
    drop(bench);
}

/// An identity this account may not read is another account's: the engine
/// runs without the authenticated listener, and whoever asks it for a pairing
/// is told why, not that the listener is not configured.
#[cfg(unix)]
#[test]
fn a_pairing_request_is_told_why_the_listener_is_off() {
    use std::os::unix::fs::PermissionsExt;
    // Root reads any file: nothing to refuse.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::prepared("other-account", |dir| {
        let identity = dir.join("remote-identity.pem");
        std::fs::write(&identity, "another account's").unwrap();
        std::fs::set_permissions(&identity, std::fs::Permissions::from_mode(0o000)).unwrap();
    });
    let reply = bench.ask(osc_contract::PAIR_LIST, vec![]);
    assert_eq!(reply["ok"], false);
    // The port is set: a client does not advise setting it.
    assert_eq!(reply["listener"], "failed", "{reply}");
    let error = reply["error"].as_str().unwrap();
    assert!(
        error.contains("the authenticated listener is off")
            && error.contains("private to the account"),
        "{error}"
    );
    assert!(
        !error.contains("remote_control_port"),
        "the port is set: {error}"
    );
    // Another account's identity is not this one's to delete.
    assert!(!error.contains("delete the file"), "{error}");
    assert_eq!(
        error.matches("the authenticated listener is off").count(),
        1,
        "{error}"
    );
    // The file is left as it was.
    assert_eq!(
        std::fs::metadata(bench.dir.join("remote-identity.pem"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0
    );
    drop(bench);
}

/// An engine whose config asks for no listener says so in words a client
/// can act on, and every answer names the engine's instance, refusals
/// included: a client tells it from an engine that takes the port after it.
#[test]
fn a_pairing_request_says_the_listener_is_not_set_and_names_the_engine() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::without_listener("unset");
    let instance = bench._sender.instance_epoch;
    for (addr, args) in [
        (osc_contract::PAIR_LIST, vec![]),
        (osc_contract::PAIR_BEGIN, vec![s("tablet"), s("viewer")]),
        (osc_contract::PAIR_REVOKE, vec![s("tablet")]),
    ] {
        let reply = bench.ask(addr, args);
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["listener"], "unconfigured", "{reply}");
        assert!(
            reply["error"]
                .as_str()
                .unwrap()
                .contains("remote_control_port"),
            "{reply}"
        );
        assert_eq!(reply["instance"], instance, "{reply}");
    }
    drop(bench);
}

/// A credential file refused for what it is (here, one with a second name)
/// is not another account's: the advice for that case is not given.
#[cfg(unix)]
#[test]
fn a_hard_linked_identity_is_not_called_another_accounts() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::prepared("hard-link", |dir| {
        let identity = dir.join("remote-identity.pem");
        std::fs::write(&identity, "linked").unwrap();
        std::fs::hard_link(&identity, dir.join("a-second-name")).unwrap();
    });
    let reply = bench.ask(osc_contract::PAIR_LIST, vec![]);
    assert_eq!(reply["ok"], false);
    let error = reply["error"].as_str().unwrap();
    assert!(error.contains("a hard link"), "{error}");
    assert!(!error.contains("private to the account"), "{error}");
    drop(bench);
}
