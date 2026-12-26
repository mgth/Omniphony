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

    /// [`Self::send`], `false` once the connection no longer takes it.
    fn try_send(&mut self, addr: &str, args: Vec<OscType>) -> bool {
        let bytes = rosc::encoder::encode(&OscPacket::Message(OscMessage {
            addr: addr.to_string(),
            args,
        }))
        .unwrap();
        self.stream
            .write_all(&frame(&bytes).unwrap())
            .and_then(|()| self.stream.flush())
            .is_ok()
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
    /// Disconnected within a few seconds: what ends it runs just after
    /// whatever the test did last was answered.
    fn is_disconnected_soon(&mut self) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if self.is_disconnected() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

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
    sender: OscSender,
    local: Wire<TcpStream>,
    /// The loopback control port, both transports.
    port: u16,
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
            sender,
            local: Wire { stream },
            port,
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

    /// A new loopback connection, as a relay opens one for a remote client's
    /// session: held to `role` from its first packet.
    fn relayed(&self, role: &str, name: &str) -> Wire<TcpStream> {
        self.relayed_session(role, name).0
    }

    /// [`Self::relayed`], with the engine's number for the session.
    fn relayed_session(&self, role: &str, name: &str) -> (Wire<TcpStream>, i64) {
        let mut wire = self.loopback();
        wire.send(osc_contract::RELAY_SESSION, vec![s(role), s(name)]);
        let ok = wire.next().expect("the relay packet is answered first");
        assert_eq!(ok.addr, osc_contract::RELAY_SESSION_OK);
        assert_eq!(text(&ok, 0), role);
        let Some(OscType::Long(session)) = ok.args.get(1) else {
            panic!("the answer numbers the session: {ok:?}");
        };
        assert_eq!(
            ok.args.get(2),
            Some(&OscType::Long(super::inbound::engine_instance())),
            "and names the engine's instance"
        );
        (wire, *session)
    }

    /// Revoke the relayed session the word `args` names, as a relay does:
    /// on a connection of its own, which the engine then closes.
    fn revoke_relayed(&self, args: Vec<OscType>) {
        let mut word = self.loopback();
        word.send(osc_contract::RELAY_SESSION_REVOKED, args);
        assert_eq!(word.next().map(|m| m.addr), None, "closed, not answered");
    }

    /// A new plain loopback connection.
    fn loopback(&self) -> Wire<TcpStream> {
        let stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        Wire { stream }
    }

    /// Pair a new client: its connection, its token, the listener's port and
    /// the certificate's fingerprint.
    fn pair(&mut self, name: &str, role: &str) -> (Tls, String, u16, String) {
        let reply = self.ask(osc_contract::PAIR_BEGIN, vec![s(name), s(role)]);
        pair_with(&reply, name, role)
    }
}

/// Pair the client `name` as `role` with the code in `reply` (a
/// `PAIR_BEGIN` answer): its connection, its token, the listener's port and
/// the certificate's fingerprint.
fn pair_with(reply: &serde_json::Value, name: &str, role: &str) -> (Tls, String, u16, String) {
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

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The refusals a client got for what it sent before a sync: `(address,
/// code)`, in order.
fn refusals<S: Read + Write>(client: &mut Wire<S>) -> Vec<(String, String)> {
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
    assert_eq!(reply["instance"], bench.sender.instance_epoch, "{reply}");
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
    let instance = bench.sender.instance_epoch;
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
    // A code says whether it replaces a client paired under its name.
    let reply = bench.ask(osc_contract::PAIR_BEGIN, vec![s("tablet"), s("viewer")]);
    assert_eq!(reply["replaces"], true, "{reply}");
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
    assert_eq!(reply["replaces"], false, "{reply}");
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
    // A listener of its own: not while another test relays or yields.
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("repair");
    let (mut admin, token, port, fingerprint) = bench.pair("tablet", "admin");
    assert!(refusals(&mut admin).is_empty());
    let (mut viewer, ..) = bench.pair("tablet", "viewer");
    // Ended once the new client has its answer.
    assert!(
        admin.is_disconnected_soon(),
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

impl<S: Read + Write> Wire<S> {
    /// These controls, guarded for what `bench` runs.
    fn send_guarded(&mut self, bench: &Bench, controls: Vec<(&str, Vec<OscType>)>) {
        self.send_guarded_for(&bench.control, 0, controls);
    }

    /// These controls, guarded for what the engine of `control` runs, its
    /// profile generation moved by `stale`.
    fn send_guarded_for(
        &mut self,
        control: &renderer::live_params::RendererControl,
        stale: i32,
        controls: Vec<(&str, Vec<OscType>)>,
    ) {
        let guard = (
            osc_contract::CONTROL_GUARD,
            vec![
                OscType::Int(control.instance_epoch()),
                OscType::Int(control.profile_generation() as i32 + stale),
            ],
        );
        let content = std::iter::once(guard).chain(controls);
        let bundle = super::guard::tests::bundle(
            content
                .map(|(addr, args)| {
                    OscPacket::Message(OscMessage {
                        addr: addr.into(),
                        args,
                    })
                })
                .collect(),
        );
        self.stream.write_all(&frame(&bundle).unwrap()).unwrap();
        self.stream.flush().unwrap();
    }
}

/// A guard gives no right: each control of a guarded bundle is refused to a
/// role that may not send it alone, whatever its place, and the others are
/// applied as they would be alone.
#[test]
fn a_guarded_bundle_gives_no_more_than_its_controls_alone() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("guarded-roles");
    let before = bench.control.live.read().master_gain;
    let gain = |value: f32| (osc_contract::CONTROL_GAIN, vec![OscType::Float(value)]);
    let bridge = (
        osc_contract::CONTROL_RENDER_BRIDGE_PATH,
        vec![s("/usr/lib/evil.so")],
    );
    let save = (osc_contract::CONTROL_SAVE_CONFIG, vec![]);
    let refused = |addrs: &[&str]| -> Vec<(String, String)> {
        let code = osc_contract::CONTROL_ERROR_NOT_ALLOWED;
        addrs.iter().map(|a| (a.to_string(), code.into())).collect()
    };
    let bridges = bench.control.bridge_paths();

    let (mut viewer, ..) = bench.pair("wall display", "viewer");
    viewer.send_guarded(&bench, vec![gain(0.1), save.clone()]);
    assert_eq!(
        refusals(&mut viewer),
        refused(&[
            osc_contract::CONTROL_GAIN,
            osc_contract::CONTROL_SAVE_CONFIG
        ])
    );
    assert_eq!(bench.control.live.read().master_gain, before);

    let (mut operator, ..) = bench.pair("phone", "operator");
    operator.send_guarded(&bench, vec![bridge.clone(), gain(0.5), save]);
    assert_eq!(
        refusals(&mut operator),
        refused(&[
            osc_contract::CONTROL_RENDER_BRIDGE_PATH,
            osc_contract::CONTROL_SAVE_CONFIG
        ])
    );
    assert_eq!(bench.control.live.read().master_gain, 0.5);

    // A session relayed for a remote client keeps to that client's role.
    let mut relayed = bench.relayed("admin", "tablet");
    relayed.send_guarded(&bench, vec![bridge, gain(0.25)]);
    assert_eq!(
        refusals(&mut relayed),
        refused(&[osc_contract::CONTROL_RENDER_BRIDGE_PATH])
    );
    assert_eq!(bench.control.live.read().master_gain, 0.25);
    assert_eq!(bench.control.bridge_paths(), bridges);
    drop(bench);
}

/// While a measurement session owns the renderer, a guarded bundle's controls
/// are each refused, as they are alone.
#[test]
fn a_measurement_holds_off_a_guarded_bundle() {
    use osc_contract::measurement as protocol;
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("guarded-measurement");
    let mut ask = |request_id: u64, command: protocol::Command| {
        let request = protocol::Request {
            version: protocol::VERSION,
            request_id,
            command,
        };
        let json = serde_json::to_string(&request).unwrap();
        bench.local.send(protocol::REQUEST_ADDRESS, vec![s(&json)]);
        let seen = bench.local.until(protocol::REPLY_ADDRESS).expect("a reply");
        let reply: protocol::Response =
            serde_json::from_str(&text(seen.last().unwrap(), 0)).unwrap();
        reply.reply
    };
    let protocol::Reply::Snapshot { snapshot } = ask(1, protocol::Command::Discover {}) else {
        panic!("a snapshot");
    };
    let begun = ask(
        2,
        protocol::Command::Begin {
            expected_revision: snapshot.revision,
            bypass_output_filters: false,
        },
    );
    assert!(
        matches!(begun, protocol::Reply::Session { .. }),
        "{begun:?}"
    );

    let before = bench.control.live.read().master_gain;
    let (mut operator, ..) = bench.pair("phone", "operator");
    let gain = (osc_contract::CONTROL_GAIN, vec![OscType::Float(0.5)]);
    let metering = (
        osc_contract::CONTROL_METERING_RATE_HZ,
        vec![OscType::Float(5.0)],
    );
    operator.send_guarded(&bench, vec![gain, metering]);
    let not_allowed = |addr: &str| {
        let code = osc_contract::CONTROL_ERROR_NOT_ALLOWED;
        (addr.to_string(), code.to_string())
    };
    assert_eq!(
        refusals(&mut operator),
        [
            not_allowed(osc_contract::CONTROL_GAIN),
            not_allowed(osc_contract::CONTROL_METERING_RATE_HZ)
        ]
    );
    assert_eq!(bench.control.live.read().master_gain, before);
    drop(bench);
}

/// A credential revoked while its client's bundle is being applied ends the
/// bundle there, as it would the same controls sent one by one.
#[test]
fn a_revocation_ends_the_bundle_being_applied() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("guarded-revoked");
    let (mut operator, ..) = bench.pair("phone", "operator");
    let gain = |value: f32| (osc_contract::CONTROL_GAIN, vec![OscType::Float(value)]);
    let reached = std::sync::atomic::AtomicUsize::new(0);
    let revoked = super::guard::tests::BetweenControls::run(move |from| {
        // Before the second control.
        if let super::peer::Peer::Tcp(peer) = from
            && reached.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1
        {
            peer.revoke();
        }
    });
    operator.send_guarded(&bench, vec![gain(0.5), gain(0.25), gain(0.125)]);
    assert!(operator.is_disconnected());
    bench.local.send(osc_contract::SYNC, vec![OscType::Int(7)]);
    bench
        .local
        .until(osc_contract::SYNC_ACK)
        .expect("the dispatcher goes on");
    drop(revoked);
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

/// A player's engine on a machine whose renderer service keeps remote
/// control, and does not stand by for it, tells a client to start the
/// service: `failed`, never to set a port, whatever its own config says;
/// an engine whose config gives no address says `unconfigured`.
#[test]
fn a_pairing_refusal_advises_the_service_or_the_config() {
    use super::keeper::{Keeper, service_reason};
    let msg = OscMessage {
        addr: osc_contract::PAIR_LIST.into(),
        args: vec![],
    };
    let answer = |keeper| {
        super::pairing_answer(
            &msg,
            runtime_control::remote_policy::Role::Local,
            Err(&super::listener_off(keeper)),
        )
    };
    for service in [
        sys::RendererService::Stopped,
        sys::RendererService::Running,
        sys::RendererService::Unknown,
    ] {
        let reply = answer(Keeper::Service(service_reason(service)));
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["listener"], "failed", "{service:?}: {reply}");
        assert!(
            reply["error"]
                .as_str()
                .unwrap()
                .contains("needs it running"),
            "{reply}"
        );
    }
    let reply = answer(Keeper::Nobody("set render.remote_control_port".into()));
    assert_eq!(reply["listener"], "unconfigured", "{reply}");
}

/// The renderer service the engines of a test see, until it is dropped. Taken
/// under [`SERIAL`].
struct ServiceSeen;
impl ServiceSeen {
    fn set(service: sys::RendererService) -> Self {
        Self::see(service);
        Self
    }
    fn see(service: sys::RendererService) {
        *super::TEST_RENDERER_SERVICE
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = service;
    }
}
impl Drop for ServiceSeen {
    fn drop(&mut self) {
        Self::see(sys::RendererService::NotInstalled);
    }
}

/// With the renderer service installed and not standing by for it, an
/// engine that is not the service opens no listener, though its config asks
/// for one, and a client asking it to pair is told why: `failed`, with the
/// service's reason, never to set a port; and the answer names the engine.
#[test]
fn a_players_engine_leaves_remote_control_to_the_service() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _service = ServiceSeen::set(sys::RendererService::Stopped);
    let mut bench = Bench::new("service-keeps-it");
    assert!(
        bench.sender.remote_front.is_none(),
        "no listener of its own"
    );
    let reply = bench.ask(osc_contract::PAIR_LIST, vec![]);
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["listener"], "failed", "{reply}");
    let error = reply["error"].as_str().unwrap();
    assert!(error.contains("needs it running"), "{error}");
    assert!(error.contains("not running"), "{error}");
    assert_eq!(reply["instance"], bench.sender.instance_epoch, "{reply}");
}

/// An engine whose config asks for no listener says so in words a client
/// can act on, and every answer names the engine's instance, refusals
/// included: a client tells it from an engine that takes the port after it.
#[test]
fn a_pairing_request_says_the_listener_is_not_set_and_names_the_engine() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::without_listener("unset");
    let instance = bench.sender.instance_epoch;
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

/// What a client is sent that its role decides: controls that need more
/// than a viewer, more than an operator, or a path no remote client names,
/// and a pairing request. Nothing here stops, restarts or yields the engine.
fn role_corpus() -> Vec<(&'static str, Vec<OscType>)> {
    vec![
        (osc_contract::CONTROL_STATE_REFRESH, vec![]),
        (osc_contract::CONTROL_GAIN, vec![OscType::Float(0.5)]),
        (osc_contract::CONTROL_FILE_LIST, vec![s("hrtf")]),
        (
            osc_contract::CONTROL_RENDER_BRIDGE_PATH,
            vec![s("/usr/lib/evil.so")],
        ),
        (
            osc_contract::CONTROL_RENDER_INPUT_PIPE,
            vec![s("/tmp/not-a-pipe")],
        ),
        (
            osc_contract::CONTROL_OBJECT_TEST_CLIP,
            vec![s("/etc/passwd")],
        ),
        (osc_contract::PAIR_BEGIN, vec![s("friend"), s("admin")]),
    ]
}

/// What `client` was refused and answered for [`role_corpus`]: the control
/// errors, and whether the pairing request was granted.
fn corpus_answers<S: Read + Write>(client: &mut Wire<S>) -> (Vec<(String, String)>, bool) {
    for (addr, args) in role_corpus() {
        client.send(addr, args);
    }
    client.send(osc_contract::SYNC, vec![OscType::Int(7)]);
    let seen = client.until(osc_contract::SYNC_ACK).expect("acked");
    let errors = seen
        .iter()
        .filter(|m| m.addr == osc_contract::STATE_CONTROL_ERROR)
        .map(|m| (text(m, 0), text(m, 1)))
        .collect();
    let paired = seen
        .iter()
        .find(|m| m.addr == osc_contract::PAIR_REPLY)
        .map(|m| serde_json::from_str::<serde_json::Value>(&text(m, 0)).unwrap())
        .expect("the pairing request is answered")["ok"]
        == true;
    (errors, paired)
}

/// A loopback connection that carries a relayed session gets, role by role,
/// exactly what a client of the authenticated listener paired with that
/// role gets: the engine's own checks, never a local client's rights.
#[test]
fn a_relayed_session_gets_what_a_direct_one_gets_role_by_role() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("relay-roles");
    for role in ["viewer", "operator", "admin"] {
        let (mut direct, ..) = bench.pair(&format!("direct {role}"), role);
        let mut relayed = bench.relayed(role, &format!("relayed {role}"));
        let direct = corpus_answers(&mut direct);
        let relayed = corpus_answers(&mut relayed);
        assert_eq!(relayed, direct, "{role}");
        assert!(!direct.1, "{role}: no remote client pairs another one");
        let refused: Vec<_> = direct.0.iter().map(|(addr, _)| addr.as_str()).collect();
        for path in [
            osc_contract::CONTROL_RENDER_BRIDGE_PATH,
            osc_contract::CONTROL_RENDER_INPUT_PIPE,
            osc_contract::CONTROL_OBJECT_TEST_CLIP,
        ] {
            assert!(refused.contains(&path), "{role}: {path} refused");
        }
    }
    // The same corpus from a plain loopback client: the bridge path and the
    // pipe are local controls, and pairing is its to ask. (The clip and the
    // pipe fail on their own, as files that are not there.)
    let mut local = bench.loopback();
    let (errors, paired) = corpus_answers(&mut local);
    assert!(paired, "a local client pairs");
    assert!(
        !errors
            .iter()
            .any(|(_, code)| code == osc_contract::CONTROL_ERROR_NOT_ALLOWED),
        "nothing is refused to a local client for its role: {errors:?}"
    );
    drop(bench);
}

/// The relay's packet counts only as a local connection's first: said later,
/// or on the authenticated listener, it changes nothing; one that names no
/// remote role ends the connection rather than leave it local.
#[test]
fn a_relay_packet_only_ever_lowers_a_new_local_connection() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("relay-misuse");

    // Not first: still local, so it may still pair.
    let mut late = bench.loopback();
    late.send(osc_contract::SYNC, vec![OscType::Int(1)]);
    late.until(osc_contract::SYNC_ACK).expect("acked");
    late.send(osc_contract::RELAY_SESSION, vec![s("viewer"), s("late")]);
    late.send(osc_contract::SYNC, vec![OscType::Int(2)]);
    let seen = late.until(osc_contract::SYNC_ACK).expect("acked");
    assert!(
        !seen
            .iter()
            .any(|m| m.addr == osc_contract::RELAY_SESSION_OK),
        "not answered: nothing changed"
    );
    assert!(corpus_answers(&mut late).1, "still a local client");

    // A first packet naming `local`, a role that is none, or no name: the
    // connection ends before anything it sent is acted on.
    let before = bench.control.live.read().master_gain;
    for args in [
        vec![s("local"), s("sneaky")],
        vec![s("root"), s("sneaky")],
        vec![s("admin")],
        vec![s("admin"), s("  ")],
        vec![OscType::Int(2), s("sneaky")],
    ] {
        let mut wire = bench.loopback();
        wire.send(osc_contract::RELAY_SESSION, args.clone());
        wire.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.125)]);
        assert_eq!(wire.next().map(|m| m.addr), None, "{args:?}: not answered");
        assert!(wire.is_disconnected(), "{args:?}");
    }
    assert_eq!(bench.control.live.read().master_gain, before);

    // An authenticated client that says it is relayed keeps its own role:
    // a viewer stays a viewer, and nothing it says makes it local.
    let (mut viewer, ..) = bench.pair("wall", "viewer");
    viewer.send(osc_contract::RELAY_SESSION, vec![s("admin"), s("wall")]);
    viewer.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.75)]);
    let seen = {
        viewer.send(osc_contract::SYNC, vec![OscType::Int(3)]);
        viewer.until(osc_contract::SYNC_ACK).expect("acked")
    };
    assert!(
        !seen
            .iter()
            .any(|m| m.addr == osc_contract::RELAY_SESSION_OK)
    );
    viewer.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.75)]);
    assert_eq!(
        refusals(&mut viewer),
        [(
            osc_contract::CONTROL_GAIN.to_string(),
            osc_contract::CONTROL_ERROR_NOT_ALLOWED.to_string()
        )]
    );
    // A relayed session saying it again keeps the role it started with.
    let mut relayed = bench.relayed("viewer", "relayed wall");
    relayed.send(osc_contract::RELAY_SESSION, vec![s("admin"), s("x")]);
    relayed.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.75)]);
    assert_eq!(
        refusals(&mut relayed),
        [(
            osc_contract::CONTROL_GAIN.to_string(),
            osc_contract::CONTROL_ERROR_NOT_ALLOWED.to_string()
        )]
    );
    assert_eq!(bench.control.live.read().master_gain, before);
    drop(bench);
}

/// A relay ends a revoked client's session as the engine ends one of its
/// own, on a connection of its own: the word is not queued behind what the
/// session sent. Here the session's reader is held in the middle of a
/// packet, where a word sent on the session itself would never be read; the
/// session still ends, and what it sent is never acted on.
#[test]
fn a_relay_revokes_the_session_it_carries() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let bench = Bench::new("relay-revoked");
    let before = bench.control.live.read().master_gain;
    let (mut relayed, session) = bench.relayed_session("admin", "tablet");
    let (mut other, _) = bench.relayed_session("admin", "phone");

    let gain = rosc::encoder::encode(&OscPacket::Message(OscMessage {
        addr: osc_contract::CONTROL_GAIN.to_string(),
        args: vec![OscType::Float(0.0625)],
    }))
    .unwrap();
    let gain = frame(&gain).unwrap();
    let (head, tail) = gain.split_at(gain.len() / 2);
    relayed.stream.write_all(head).unwrap();
    relayed.stream.flush().unwrap();

    bench.revoke_relayed(revocation(session));
    // The engine closed the session: what is still sent is not read.
    let _ = relayed.stream.write_all(tail);
    assert_eq!(relayed.next().map(|m| m.addr), None, "the session ended");
    assert_eq!(bench.control.live.read().master_gain, before);
    // Only that session.
    assert!(!other.is_disconnected(), "another relayed session goes on");
    drop(bench);
}

/// What a relayed session sent whole, and the engine read and queued, is
/// dropped when the session is revoked before it is dispatched: revoked,
/// not merely closed (a closed connection's queue is still dispatched).
#[test]
fn a_relay_revocation_drops_what_the_session_queued() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("relay-revoked-queued");
    let before = bench.control.live.read().master_gain;
    let (mut relayed, session) = bench.relayed_session("admin", "tablet");

    let hold = DispatchHold::new(session as u64);
    relayed.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.0625)]);
    hold.reached();
    bench.revoke_relayed(revocation(session));
    drop(hold);

    assert!(relayed.is_disconnected(), "the session ended");
    // Dispatched in order: once the local client's sync is answered, the
    // held packet has been dealt with.
    bench.local.send(osc_contract::SYNC, vec![OscType::Int(7)]);
    bench
        .local
        .until(osc_contract::SYNC_ACK)
        .expect("the dispatcher goes on");
    assert_eq!(bench.control.live.read().master_gain, before);
    drop(bench);
}

/// Stream connections whose packets the dispatcher stops at, each with
/// whether it has: see [`DispatchHold`].
static DISPATCH_HOLDS: std::sync::Mutex<Vec<(u64, bool)>> = std::sync::Mutex::new(Vec::new());
static DISPATCH_HELD: std::sync::Condvar = std::sync::Condvar::new();

/// Called by the dispatcher with each packet it is about to dispatch: one
/// from a held connection waits, in the dispatcher's hands, until the hold
/// is dropped (or ten seconds, so a failed test does not wedge the others).
pub(super) fn dispatch_hold_point(from: &super::peer::Peer) {
    let super::peer::Peer::Tcp(peer) = from else {
        return;
    };
    let id = peer.id();
    let mut holds = DISPATCH_HOLDS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(hold) = holds.iter_mut().find(|(held, _)| *held == id) else {
        return;
    };
    hold.1 = true;
    DISPATCH_HELD.notify_all();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while holds.iter().any(|(held, _)| *held == id) {
        let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return;
        };
        holds = DISPATCH_HELD
            .wait_timeout(holds, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

/// The dispatcher stops before the next packet of stream connection `id`
/// (a relayed session's number) until this is dropped.
struct DispatchHold(u64);

impl DispatchHold {
    fn new(id: u64) -> Self {
        DISPATCH_HOLDS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, false));
        Self(id)
    }

    /// Wait until the dispatcher holds a packet of the connection: read
    /// whole, queued, and not dispatched.
    fn reached(&self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut holds = DISPATCH_HOLDS.lock().unwrap_or_else(|e| e.into_inner());
        while !holds.iter().any(|&(held, at)| held == self.0 && at) {
            let left = deadline
                .checked_duration_since(std::time::Instant::now())
                .expect("the dispatcher reaches the held connection's packet");
            holds = DISPATCH_HELD
                .wait_timeout(holds, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

impl Drop for DispatchHold {
    fn drop(&mut self) {
        DISPATCH_HOLDS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|&(held, _)| held != self.0);
        DISPATCH_HELD.notify_all();
    }
}

/// The word is only taken as the first packet of a local connection, and
/// only ends a relayed session: said by a relayed session, later on a
/// connection, or naming another kind of connection, it changes nothing.
#[test]
fn only_a_local_connection_revokes_a_relayed_session() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("relay-revoke-misuse");
    let (mut target, session) = bench.relayed_session("viewer", "wall");

    // From a relayed session (whatever it says, it is not local).
    let mut relayed = bench.relayed("admin", "tablet");
    relayed.send(osc_contract::RELAY_SESSION_REVOKED, revocation(session));
    assert!(!relayed.is_disconnected(), "ignored, not acted on");
    assert!(!target.is_disconnected());

    // From a client of the authenticated listener, as the first packet it
    // sends once admitted: an admin is still not local.
    let (mut admin, _, _, _) = bench.pair("desk", "admin");
    admin.send(osc_contract::RELAY_SESSION_REVOKED, revocation(session));
    assert!(!admin.is_disconnected(), "ignored, not acted on");
    assert!(!target.is_disconnected());

    // Not the first packet of a local connection.
    let mut late = bench.loopback();
    late.send(osc_contract::SYNC, vec![OscType::Int(1)]);
    late.until(osc_contract::SYNC_ACK).expect("acked");
    late.send(osc_contract::RELAY_SESSION_REVOKED, revocation(session));
    assert!(!late.is_disconnected(), "ignored, not acted on");
    assert!(!target.is_disconnected());

    // A number that is no relayed session's (the local connection's own
    // is never relayed), or no number, or another engine's instance (one
    // that held the port before, whose numbers may be this one's): the
    // connection closes, nothing else.
    let instance = OscType::Long(super::inbound::engine_instance());
    let other = OscType::Long(super::inbound::engine_instance() ^ 1);
    for word in [
        vec![OscType::Long(session + 1_000_000), instance.clone()],
        vec![OscType::Long(-1), instance.clone()],
        vec![OscType::Int(session as i32), instance.clone()],
        vec![OscType::String(session.to_string()), instance],
        vec![OscType::Long(session), other],
        vec![OscType::Long(session)],
    ] {
        bench.revoke_relayed(word);
    }
    assert!(!target.is_disconnected(), "no relayed session was named");
    drop(bench);
}

/// The revocation of this engine's relayed session `session`.
fn revocation(session: i64) -> Vec<OscType> {
    vec![
        OscType::Long(session),
        OscType::Long(super::inbound::engine_instance()),
    ]
}

/// A paired client's new connection, admitted with its token.
fn authed(port: u16, fingerprint: &str, token: &str) -> Tls {
    let mut client = tls_connect(port, fingerprint);
    client.send(osc_contract::AUTH, vec![s(token)]);
    let ok = client.next().expect("the admission");
    assert_eq!(ok.addr, osc_contract::AUTH_OK);
    client
}

/// A player's engine on `port`, as it comes up when the engine there has
/// yielded it: no authenticated listener of its own.
fn player_on(port: u16) -> (OscSender, Arc<renderer::live_params::RendererControl>) {
    let control = fixture_control();
    let mut player = test_sender();
    player.attach_renderer_control(Arc::clone(&control));
    player.start_listener(port, false).unwrap();
    assert!(
        player.is_listening() && player.stream_bound_at_start(),
        "the player takes both transports the standby released"
    );
    (player, control)
}

/// Standing by, the engine keeps its authenticated listener and relays the
/// clients it admits to the engine holding the control port, which holds
/// each to its role; every change of hands ends the sessions, and the
/// clients reconnect to whoever holds the port then.
#[test]
fn a_standby_engine_relays_its_clients_to_the_engine_holding_the_port() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("relay-handover");
    let (mut admin, admin_token, rport, fingerprint) = bench.pair("tablet", "admin");
    let (_, viewer_token, ..) = bench.pair("wall", "viewer");

    // Served by the engine itself.
    admin.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.25)]);
    assert!(refusals(&mut admin).is_empty());
    assert_eq!(bench.control.live.read().master_gain, 0.25);

    // The handover: the open sessions end; the listener stays.
    bench.sender.enter_standby();
    assert!(admin.is_disconnected(), "the handover ends the session");
    let (player, player_control) = player_on(bench.port);
    let player_before = player_control.live.read().master_gain;

    let mut admin = authed(rport, &fingerprint, &admin_token);
    admin.send(osc_contract::REGISTER, vec![]);
    admin
        .until(osc_contract::STATE_SNAPSHOT_COMPLETE)
        .expect("the player's engine registers the relayed client");
    admin.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.5)]);
    admin.send(
        osc_contract::CONTROL_RENDER_BRIDGE_PATH,
        vec![s("/usr/lib/evil.so")],
    );
    assert_eq!(
        refusals(&mut admin),
        [(
            osc_contract::CONTROL_RENDER_BRIDGE_PATH.to_string(),
            osc_contract::CONTROL_ERROR_NOT_ALLOWED.to_string()
        )]
    );
    assert_eq!(player_control.live.read().master_gain, 0.5, "the player's");
    assert_eq!(
        bench.control.live.read().master_gain,
        0.25,
        "not the standby's"
    );

    let mut viewer = authed(rport, &fingerprint, &viewer_token);
    viewer.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.0)]);
    assert_eq!(
        refusals(&mut viewer),
        [(
            osc_contract::CONTROL_GAIN.to_string(),
            osc_contract::CONTROL_ERROR_NOT_ALLOWED.to_string()
        )]
    );
    assert_eq!(player_control.live.read().master_gain, 0.5);
    assert_ne!(player_before, 0.5);

    // The player leaves: its relayed sessions end with it.
    drop(player);
    assert!(admin.is_disconnected(), "the player's engine is gone");
    assert!(viewer.is_disconnected());

    // The engine takes the port back: clients are its own again.
    bench.sender.resume().unwrap();
    assert!(bench.sender.is_listening());
    let mut admin = authed(rport, &fingerprint, &admin_token);
    admin.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.75)]);
    assert!(refusals(&mut admin).is_empty());
    assert_eq!(bench.control.live.read().master_gain, 0.75);
    let _ = sys::shutdown::take_resume_request();
    drop(bench);
}

/// A sync the engine would acknowledge directly is acknowledged through
/// the relay too, however near the packet bound: its acknowledgement, at
/// the bound exactly, is as the engine would have sent it.
#[test]
fn a_sync_at_the_packet_bound_is_acknowledged_through_the_relay() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("relay-big-sync");
    let (_, token, rport, fingerprint) = bench.pair("tablet", "admin");
    bench.sender.enter_standby();
    let (player, _) = player_on(bench.port);
    let mut admin = authed(rport, &fingerprint, &token);
    // `/omniphony/sync/ack`, its type tags and the blob's length take 28
    // bytes: the acknowledgement is `MAX_PACKET` long.
    let blob = vec![7u8; MAX_PACKET - 28];
    admin.send(osc_contract::SYNC, vec![OscType::Blob(blob.clone())]);
    let heard = admin.until(osc_contract::SYNC_ACK).expect("acknowledged");
    assert_eq!(heard.last().unwrap().args, [OscType::Blob(blob)]);
    drop(admin);
    drop(player);
    bench.sender.resume().unwrap();
    let _ = sys::shutdown::take_resume_request();
    drop(bench);
}

/// A resume that finds the port still held (the player does not yield)
/// stands by again for the same engine: the port did not change hands, and
/// the sessions relayed to it go on.
#[test]
fn a_failed_resume_keeps_the_relayed_sessions() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("relay-failed-resume");
    let (_, token, rport, fingerprint) = bench.pair("tablet", "admin");
    bench.sender.enter_standby();
    // A player that holds both transports and never answers a yield.
    let squatter = std::net::UdpSocket::bind(("127.0.0.1", bench.port)).unwrap();
    let engine = stand_in_engine(bench.port, Some(vec![s("admin")]));
    let mut admin = authed(rport, &fingerprint, &token);
    assert!(!admin.is_disconnected(), "relayed to the player");
    bench.sender.resume().unwrap();
    assert!(!bench.sender.is_listening(), "the player kept the port");
    bench.sender.enter_standby();
    assert!(!admin.is_disconnected(), "the session goes on");
    admin.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.5)]);
    assert!(!admin.is_disconnected());
    drop(admin);
    let seen = engine.join().unwrap();
    assert_eq!(
        on_connection(&seen, 0),
        [osc_contract::RELAY_SESSION, osc_contract::CONTROL_GAIN]
    );
    drop(squatter);
    bench.sender.resume().unwrap();
    let _ = sys::shutdown::take_resume_request();
    drop(bench);
}

/// Standing by with nobody on the control port (a player that went away
/// without a word), an admitted client is let go: nothing is served.
#[test]
fn a_relayed_session_ends_where_nobody_holds_the_port() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("relay-nobody");
    let (_, token, rport, fingerprint) = bench.pair("tablet", "admin");
    bench.sender.enter_standby();
    let mut admin = authed(rport, &fingerprint, &token);
    assert!(admin.is_disconnected());
    bench.sender.resume().unwrap();
    let _ = sys::shutdown::take_resume_request();
    drop(bench);
}

/// The session number a stand-in engine gives the relayed session.
const STAND_IN_SESSION: i64 = 77;
/// The stand-in's number for its process, which its revocations must name.
const STAND_IN_INSTANCE: i64 = 4242;

/// A stand-in for the engine on the control port while the engine under
/// test stands by. It takes the relayed connection, answers its first
/// packet with `answer` (or not at all) and every sync with its
/// acknowledgement, as an engine does; it also takes the connections a
/// relay opens to revoke the session. Once the relayed connection closes,
/// it hands back every packet it got, by connection (0 the relayed one).
fn stand_in_engine(
    port: u16,
    answer: Option<Vec<OscType>>,
) -> std::thread::JoinHandle<Vec<(usize, String, Vec<OscType>)>> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut readers = Vec::new();
        let mut first_done: Option<std::thread::JoinHandle<()>> = None;
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(10)))
                        .unwrap();
                    let conn = readers.len() + usize::from(first_done.is_some());
                    let seen = Arc::clone(&seen);
                    let answer = (conn == 0).then(|| answer.clone()).flatten();
                    let handle = std::thread::spawn(move || {
                        stand_in_connection(conn, stream, answer, &seen)
                    });
                    if conn == 0 {
                        first_done = Some(handle);
                    } else {
                        readers.push(handle);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if first_done.as_ref().is_some_and(|h| h.is_finished())
                        || std::time::Instant::now() >= deadline
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("{e}"),
            }
        }
        for handle in first_done.into_iter().chain(readers) {
            handle.join().unwrap();
        }
        std::mem::take(&mut *seen.lock().unwrap())
    })
}

fn stand_in_connection(
    conn: usize,
    mut stream: TcpStream,
    mut answer: Option<Vec<OscType>>,
    seen: &std::sync::Mutex<Vec<(usize, String, Vec<OscType>)>>,
) {
    let send = |stream: &mut TcpStream, addr: &str, args: Vec<OscType>| {
        let bytes = rosc::encoder::encode(&OscPacket::Message(OscMessage {
            addr: addr.into(),
            args,
        }))
        .unwrap();
        let _ = stream.write_all(&frame(&bytes).unwrap());
    };
    while let Ok(Some(packet)) = read_frame(&mut stream, MAX_PACKET) {
        let (_, packet) = rosc::decoder::decode_udp(&packet).unwrap();
        let mut syncs = Vec::new();
        let mut revoked = false;
        flatten(packet, &mut |m| {
            if m.addr == osc_contract::SYNC {
                syncs.push(m.args.clone());
            }
            revoked |= m.addr == osc_contract::RELAY_SESSION_REVOKED;
            seen.lock().unwrap().push((conn, m.addr, m.args));
        });
        if let Some(mut answer) = answer.take() {
            if answer.len() == 1 {
                answer.push(OscType::Long(STAND_IN_SESSION));
                answer.push(OscType::Long(STAND_IN_INSTANCE));
            }
            send(&mut stream, osc_contract::RELAY_SESSION_OK, answer);
        }
        for args in syncs {
            send(&mut stream, osc_contract::SYNC_ACK, args);
        }
        if revoked {
            return;
        }
    }
}

/// The packets of connection `conn`, without the syncs.
fn on_connection(seen: &[(usize, String, Vec<OscType>)], conn: usize) -> Vec<&str> {
    seen.iter()
        .filter(|(c, a, _)| *c == conn && a != osc_contract::SYNC)
        .map(|(_, a, _)| a.as_str())
        .collect()
}

/// The relay checks each packet itself before passing it on: what the
/// client's role may not send never reaches the engine on the port.
#[test]
fn the_relay_keeps_what_a_role_may_not_send_from_the_engine() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("relay-own-checks");
    let (_, token, rport, fingerprint) = bench.pair("phone", "operator");
    bench.sender.enter_standby();
    let engine = stand_in_engine(bench.port, Some(vec![s("operator")]));

    let mut operator = authed(rport, &fingerprint, &token);
    operator.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.5)]);
    operator.send(osc_contract::CONTROL_SAVE_CONFIG, vec![]);
    operator.send(osc_contract::CONTROL_FILE_LIST, vec![s("hrtf")]);
    // Ignored by an engine from anyone but a relay: dropped unanswered.
    operator.send(osc_contract::RELAY_SESSION_REVOKED, vec![]);
    operator.send(osc_contract::PAIR_BEGIN, vec![s("x"), s("admin")]);
    // Answered by the relay itself, each once the engine has acknowledged
    // what went before it, in order.
    let mut answers = Vec::new();
    for _ in 0..3 {
        answers.push(operator.next().expect("the relay answers").addr);
    }
    assert_eq!(
        answers,
        [
            osc_contract::STATE_CONTROL_ERROR,
            osc_contract::STATE_CONTROL_ERROR,
            osc_contract::PAIR_REPLY,
        ]
    );
    drop(operator);
    let seen = engine.join().unwrap();
    assert_eq!(
        on_connection(&seen, 0),
        [osc_contract::RELAY_SESSION, osc_contract::CONTROL_GAIN],
        "only the hello and what the operator may send"
    );
    assert_eq!(seen[0].2, vec![s("operator"), s("phone")]);
    bench.sender.resume().unwrap();
    let _ = sys::shutdown::take_resume_request();
    drop(bench);
}

/// A guarded bundle gets through the relay what it gets from the engine
/// directly: the controls the client may send are applied, each other one is
/// refused and never reaches the engine, and a guard that is no longer
/// current is said, with nothing applied. Only then does the client hear
/// more: the relay cannot tell the guard is stale, and refuses what it took
/// out as well.
#[test]
fn a_guarded_bundle_is_relayed_less_what_the_client_may_not_send() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("relay-guarded");
    let (_, token, rport, fingerprint) = bench.pair("phone", "operator");
    let gain = |value: f32| (osc_contract::CONTROL_GAIN, vec![OscType::Float(value)]);
    let save = (osc_contract::CONTROL_SAVE_CONFIG, vec![]);
    let bridge = (
        osc_contract::CONTROL_RENDER_BRIDGE_PATH,
        vec![s("/usr/lib/evil.so")],
    );
    let answer = |addr: &str, code: &str| (addr.to_string(), code.to_string());
    let not_allowed = osc_contract::CONTROL_ERROR_NOT_ALLOWED;
    bench.sender.enter_standby();
    let (player, player_control) = player_on(bench.port);

    let mut operator = authed(rport, &fingerprint, &token);
    operator.send_guarded_for(&player_control, 0, vec![gain(0.25)]);
    assert!(refusals(&mut operator).is_empty());
    assert_eq!(player_control.live.read().master_gain, 0.25);
    let mixed = vec![bridge.clone(), gain(0.5), save.clone()];
    operator.send_guarded_for(&player_control, 0, mixed);
    assert_eq!(
        refusals(&mut operator),
        [
            answer(osc_contract::CONTROL_RENDER_BRIDGE_PATH, not_allowed),
            answer(osc_contract::CONTROL_SAVE_CONFIG, not_allowed),
        ]
    );
    assert_eq!(player_control.live.read().master_gain, 0.5);
    // Validated for another profile: nothing is applied, and it is said,
    // whatever the relay took out.
    operator.send_guarded_for(&player_control, 1, vec![gain(0.75), save.clone()]);
    assert_eq!(
        refusals(&mut operator),
        [
            answer(
                osc_contract::CONTROL_GUARD,
                osc_contract::CONTROL_ERROR_STALE_DESTINATION
            ),
            answer(osc_contract::CONTROL_SAVE_CONFIG, not_allowed),
        ]
    );
    assert_eq!(player_control.live.read().master_gain, 0.5);
    drop(player);
    assert!(operator.is_disconnected());

    // What reaches the engine on the port.
    let engine = stand_in_engine(bench.port, Some(vec![s("operator")]));
    let mut operator = authed(rport, &fingerprint, &token);
    operator.send_guarded_for(&player_control, 0, vec![bridge, gain(0.5), save]);
    assert_eq!(refusals(&mut operator).len(), 2);
    drop(operator);
    let seen = engine.join().unwrap();
    assert_eq!(
        on_connection(&seen, 0),
        [
            osc_contract::RELAY_SESSION,
            osc_contract::CONTROL_GUARD,
            osc_contract::CONTROL_GAIN
        ],
        "only what the operator may send, behind its guard"
    );
    bench.sender.resume().unwrap();
    let _ = sys::shutdown::take_resume_request();
    drop(bench);
}

/// An engine on the port that does not answer the relay's first packet with
/// the role asked for (one that predates the relay, and would treat the
/// connection as local) is sent nothing more, and the client is let go.
#[test]
fn the_relay_sends_nothing_to_an_engine_that_did_not_take_the_role() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("relay-old-engine");
    let (_, token, rport, fingerprint) = bench.pair("phone", "viewer");
    bench.sender.enter_standby();
    for answer in [
        Some(vec![s("admin")]),
        Some(vec![]),
        Some(vec![s("viewer"), OscType::Int(77)]),
        // Without the engine's instance, which a revocation must name.
        Some(vec![s("viewer"), OscType::Long(77)]),
        None,
    ] {
        let engine = stand_in_engine(bench.port, answer.clone());
        let mut viewer = tls_connect(rport, &fingerprint);
        viewer.send(osc_contract::AUTH, vec![s(&token)]);
        viewer.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.5)]);
        // Admitted, then let go: nothing is served.
        let mut addresses = Vec::new();
        while let Some(msg) = viewer.next() {
            addresses.push(msg.addr);
        }
        assert_eq!(addresses, [osc_contract::AUTH_OK], "{answer:?}");
        let seen = engine.join().unwrap();
        assert_eq!(
            on_connection(&seen, 0),
            [osc_contract::RELAY_SESSION],
            "{answer:?}"
        );
        assert!(seen.iter().all(|(c, ..)| *c == 0), "{answer:?}");
    }
    bench.sender.resume().unwrap();
    let _ = sys::shutdown::take_resume_request();
    drop(bench);
}

/// Revoking a client while it is relayed ends its session, and the relay
/// tells the engine on the port, on a connection of its own, which drops
/// what it had not handled.
#[test]
fn revoking_a_relayed_client_ends_its_session() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("relay-revoke");
    let (_, token, rport, fingerprint) = bench.pair("tablet", "admin");
    bench.sender.enter_standby();
    let engine = stand_in_engine(bench.port, Some(vec![s("admin")]));
    let mut admin = authed(rport, &fingerprint, &token);
    admin.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.5)]);
    // The gain reached the stand-in before the revocation.
    std::thread::sleep(Duration::from_millis(200));
    let desk = bench.sender.remote_front.as_ref().unwrap().desk();
    assert_eq!(desk.revoke("tablet"), Ok(true));
    assert!(admin.is_disconnected());
    let seen = engine.join().unwrap();
    assert_eq!(
        on_connection(&seen, 0),
        [osc_contract::RELAY_SESSION, osc_contract::CONTROL_GAIN]
    );
    // On a connection of its own, naming the session.
    assert!(
        seen.iter().any(|(c, a, args)| *c == 1
            && a == osc_contract::RELAY_SESSION_REVOKED
            && *args
                == [
                    OscType::Long(STAND_IN_SESSION),
                    OscType::Long(STAND_IN_INSTANCE)
                ]),
        "{seen:?}"
    );
    let mut late = tls_connect(rport, &fingerprint);
    late.send(osc_contract::AUTH, vec![s(&token)]);
    assert_eq!(
        late.next().map(|m| m.addr),
        Some(osc_contract::AUTH_REFUSED.to_string())
    );
    bench.sender.resume().unwrap();
    let _ = sys::shutdown::take_resume_request();
    drop(bench);
}

/// The next connection on `listener`, which must come within `patience`.
fn accept_within(listener: &std::net::TcpListener, patience: Duration) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = std::time::Instant::now() + patience;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                listener.set_nonblocking(false).unwrap();
                return stream;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(std::time::Instant::now() < deadline, "no connection came");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("{e}"),
        }
    }
}

/// The relayed session's hello taken and answered on `listener`, as an
/// engine does: the connection, which then reads nothing more.
fn take_relayed_session(listener: &std::net::TcpListener) -> TcpStream {
    let (mut relayed, _) = listener.accept().unwrap();
    read_frame(&mut relayed, MAX_PACKET).unwrap().unwrap();
    let ok = rosc::encoder::encode(&OscPacket::Message(OscMessage {
        addr: osc_contract::RELAY_SESSION_OK.into(),
        args: vec![
            s("admin"),
            OscType::Long(STAND_IN_SESSION),
            OscType::Long(STAND_IN_INSTANCE),
        ],
    }))
    .unwrap();
    relayed.write_all(&frame(&ok).unwrap()).unwrap();
    relayed
}

/// A relayed client revoked just after it left: the engine on the port is
/// still told, as a direct client revoked as it left has what it queued
/// dropped.
#[test]
fn a_revocation_after_a_relayed_session_ended_still_reaches_the_engine() {
    revoked_after_the_session_ended("relay-revoke-after", false);
}

/// A relayed session the engine ended while keeping the port (as it ends
/// one that sent too much): a revocation just after still reaches it.
#[test]
fn a_revocation_after_the_engine_ended_a_relayed_session_still_reaches_it() {
    revoked_after_the_session_ended("relay-revoke-engine-ended", true);
}

/// Revoke a relayed client just after its session ended: ended by the
/// engine on the port when `engine_ends`, else by the client leaving.
fn revoked_after_the_session_ended(name: &str, engine_ends: bool) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new(name);
    let (_, token, rport, fingerprint) = bench.pair("tablet", "admin");
    bench.sender.enter_standby();
    let listener = std::net::TcpListener::bind(("127.0.0.1", bench.port)).unwrap();
    let mut admin = authed(rport, &fingerprint, &token);
    let mut relayed = take_relayed_session(&listener);
    if engine_ends {
        drop(relayed);
        // The relay ends the client's session with it, and records it, before
        // the client leaves (on Windows the relay's reader waits for that
        // last, as for a direct session).
        #[cfg(not(windows))]
        {
            let desk = bench.sender.remote_front.as_ref().unwrap().desk();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while desk.ended_relays() == 0 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "recorded as the engine ends it"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(admin.is_disconnected_soon(), "the session ends");
        drop(admin);
    } else {
        drop(admin);
        // The relay sees the client go, and closes the engine's connection.
        relayed
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert!(matches!(
            read_frame(&mut relayed, MAX_PACKET),
            Ok(None) | Err(_)
        ));
    }
    // Gone from the open sessions: only the record of the ended one can
    // still tell the engine.
    let desk = bench.sender.remote_front.as_ref().unwrap().desk();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while desk.open_sessions() > 0 || desk.ended_relays() == 0 {
        assert!(std::time::Instant::now() < deadline, "the session ends");
        std::thread::sleep(Duration::from_millis(10));
    }
    let words = std::thread::spawn(move || {
        let mut word = accept_within(&listener, Duration::from_secs(10));
        word.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        read_frame(&mut word, MAX_PACKET).unwrap().unwrap()
    });
    assert_eq!(desk.revoke("tablet"), Ok(true));
    let packet = words.join().unwrap();
    let (_, OscPacket::Message(word)) = rosc::decoder::decode_udp(&packet).unwrap() else {
        panic!("a message");
    };
    assert_eq!(word.addr, osc_contract::RELAY_SESSION_REVOKED);
    assert_eq!(
        word.args,
        [
            OscType::Long(STAND_IN_SESSION),
            OscType::Long(STAND_IN_INSTANCE)
        ]
    );
    bench.sender.resume().unwrap();
    let _ = sys::shutdown::take_resume_request();
    drop(bench);
}

/// A revocation whose session another sweep took first (another client's
/// revocation or re-pairing, between this one's change to the registry and
/// its own sweep) is answered only once that sweep has told the engine: what
/// the session queued is dropped before the revoking request hears back.
#[test]
fn a_revocation_waits_for_the_sweep_that_took_its_session() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("relay-revoke-raced");
    let (_, token, rport, fingerprint) = bench.pair("tablet", "admin");
    bench.sender.enter_standby();
    let listener = std::net::TcpListener::bind(("127.0.0.1", bench.port)).unwrap();
    let admin = authed(rport, &fingerprint, &token);
    let _relayed = take_relayed_session(&listener);
    drop(admin);
    let desk = bench.sender.remote_front.as_ref().unwrap().desk();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while desk.open_sessions() > 0 || desk.ended_relays() == 0 {
        assert!(std::time::Instant::now() < deadline, "the session ends");
        std::thread::sleep(Duration::from_millis(10));
    }
    // An engine slow to take the word: it closes the connection, which
    // is how it says it has, a while after reading it.
    let engine = std::thread::spawn(move || {
        let mut word = accept_within(&listener, Duration::from_secs(10));
        word.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        read_frame(&mut word, MAX_PACKET).unwrap().unwrap();
        std::thread::sleep(Duration::from_millis(800));
        let taken = std::time::Instant::now();
        drop(word);
        taken
    });
    // The revocation of "tablet" has changed the registry; before it
    // sweeps, another revocation does, and takes its session.
    assert_eq!(desk.auth.revoke("tablet"), Ok(true));
    let other = desk.clone();
    let other = std::thread::spawn(move || other.revoke("phone"));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while desk.ended_relays() > 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the other sweep takes it"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(desk.revoke("tablet"), Ok(false));
    let answered = std::time::Instant::now();
    let taken = engine.join().unwrap();
    assert!(
        taken <= answered,
        "answered before the engine took the word"
    );
    assert_eq!(other.join().unwrap(), Ok(false));
    bench.sender.resume().unwrap();
    let _ = sys::shutdown::take_resume_request();
    drop(bench);
}

/// An ended relayed session is forgotten once the port changes hands: its
/// number meant something only to the engine that gave it.
#[test]
fn an_ended_relayed_session_is_forgotten_when_the_port_changes_hands() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("relay-ended-route");
    let (_, token, rport, fingerprint) = bench.pair("tablet", "admin");
    bench.sender.enter_standby();
    let listener = std::net::TcpListener::bind(("127.0.0.1", bench.port)).unwrap();
    let admin = authed(rport, &fingerprint, &token);
    let relayed = take_relayed_session(&listener);
    drop(admin);
    let desk = bench.sender.remote_front.as_ref().unwrap().desk();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while desk.ended_relays() == 0 {
        assert!(std::time::Instant::now() < deadline, "the session ends");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(relayed);
    drop(listener);
    bench.sender.resume().unwrap();
    let _ = sys::shutdown::take_resume_request();
    assert_eq!(desk.ended_relays(), 0);
    drop(bench);
}

/// A relayed client that stops reading is let go once a write to it has
/// waited [`super::relay::CLIENT_PATIENCE`], on every system (the halves of the
/// TLS connection write through handles of their own), and the engine's
/// connection goes with it.
#[test]
fn a_relayed_client_that_stops_reading_is_let_go() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("relay-slow-client");
    let (_, token, rport, fingerprint) = bench.pair("tablet", "admin");
    bench.sender.enter_standby();
    let listener = std::net::TcpListener::bind(("127.0.0.1", bench.port)).unwrap();
    let _admin = authed(rport, &fingerprint, &token);
    let mut relayed = take_relayed_session(&listener);
    // State for the client, far more than the connection holds; the client
    // reads none of it.
    let state = rosc::encoder::encode(&OscPacket::Message(OscMessage {
        addr: "/omniphony/state/flood".into(),
        args: vec![OscType::Blob(vec![0; 256 << 10])],
    }))
    .unwrap();
    let framed = frame(&state).unwrap();
    let started = std::time::Instant::now();
    relayed
        .set_write_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut written = 0usize;
    while relayed.write_all(&framed).is_ok() {
        written += framed.len();
        assert!(written < 1 << 30, "the relay never let go");
    }
    assert!(
        started.elapsed() < super::relay::CLIENT_PATIENCE + Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    bench.sender.resume().unwrap();
    let _ = sys::shutdown::take_resume_request();
    drop(bench);
}

/// An engine dropped while it stands by takes its resume socket along: the
/// engine holding the port then finds nobody standing by.
#[test]
fn an_engine_dropped_standing_by_leaves_no_resume_socket() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("standby-drop");
    // As the yield handler makes it: polled, never blocking.
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    let port = socket.local_addr().unwrap().port();
    *super::RESUME_SOCKET.lock().unwrap() = Some((socket, None));
    bench.sender.enter_standby();
    drop(bench);
    assert!(super::RESUME_SOCKET.lock().unwrap().is_none());
    assert!(
        std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok(),
        "the resume socket is closed"
    );

    // Another engine's resume socket, made meanwhile, is left to it.
    let mut bench = Bench::new("standby-drop-other");
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    *super::RESUME_SOCKET.lock().unwrap() = Some((socket, None));
    bench.sender.enter_standby();
    // Made while this engine's standby still holds its own.
    let other = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let other_port = other.local_addr().unwrap().port();
    *super::RESUME_SOCKET.lock().unwrap() = Some((other, None));
    drop(bench);
    let kept = super::RESUME_SOCKET.lock().unwrap().take();
    assert_eq!(
        kept.map(|(s, _)| s.local_addr().unwrap().port()),
        Some(other_port)
    );
}

/// Asked to stand by again while it stands by, the engine goes on with the
/// resume socket it has, and leaves the process slot to whoever filled it.
#[test]
fn standing_by_again_keeps_the_resume_socket() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    *super::RESUME_SOCKET.lock().unwrap() = None;
    let mut bench = Bench::new("standby-twice");
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    let port = socket.local_addr().unwrap().port();
    *super::RESUME_SOCKET.lock().unwrap() = Some((socket, None));
    bench.sender.enter_standby();
    // As the yield handler makes them: polled, never blocking.
    let other = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    other.set_nonblocking(true).unwrap();
    let other_port = other.local_addr().unwrap().port();
    *super::RESUME_SOCKET.lock().unwrap() = Some((other, None));
    bench.sender.enter_standby();
    assert!(
        std::net::UdpSocket::bind(("127.0.0.1", port)).is_err(),
        "still standing by on its own socket"
    );
    let left = super::RESUME_SOCKET.lock().unwrap().take();
    assert_eq!(
        left.map(|(s, _)| s.local_addr().unwrap().port()),
        Some(other_port)
    );
    drop(bench);
    // Its probe found the control port free: not a request for the next
    // test.
    let _ = sys::shutdown::take_resume_request();
    assert!(
        std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok(),
        "closed with the engine"
    );
}

/// A revocation reaches the engine on the port at once, before the revoking
/// request is answered, even while the relay is held up writing to it (an
/// engine busy with what the client sent, which reads nothing more): the
/// engine then drops what it has not handled.
#[test]
fn a_revocation_reaches_a_busy_engine_before_it_is_answered() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("relay-revoke-busy");
    let (_, token, rport, fingerprint) = bench.pair("tablet", "admin");
    bench.sender.enter_standby();
    // An engine that answers the hello, then reads nothing more on that
    // connection; the word comes on another.
    let listener = std::net::TcpListener::bind(("127.0.0.1", bench.port)).unwrap();
    let engine = std::thread::spawn(move || {
        let (mut relayed, _) = listener.accept().unwrap();
        read_frame(&mut relayed, MAX_PACKET).unwrap().unwrap();
        let ok = rosc::encoder::encode(&OscPacket::Message(OscMessage {
            addr: osc_contract::RELAY_SESSION_OK.into(),
            args: vec![
                s("admin"),
                OscType::Long(STAND_IN_SESSION),
                OscType::Long(STAND_IN_INSTANCE),
            ],
        }))
        .unwrap();
        relayed.write_all(&frame(&ok).unwrap()).unwrap();
        let mut word = accept_within(&listener, Duration::from_secs(10));
        word.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let packet = read_frame(&mut word, MAX_PACKET).unwrap().unwrap();
        let taken = std::time::Instant::now();
        drop(word);
        let (_, OscPacket::Message(msg)) = rosc::decoder::decode_udp(&packet).unwrap() else {
            panic!("a message");
        };
        (msg, taken, relayed)
    });
    let mut admin = authed(rport, &fingerprint, &token);
    // More than the loopback connection holds, as a head-tracking feed the
    // relay passes on: the relay ends up blocked writing to the engine.
    let flood = std::thread::spawn(move || {
        for _ in 0..48 {
            if !admin.try_send("/flood/head", vec![OscType::Blob(vec![0; 900 << 10])]) {
                break;
            }
        }
    });
    std::thread::sleep(Duration::from_millis(800));
    let desk = bench.sender.remote_front.as_ref().unwrap().desk();
    let asked = std::time::Instant::now();
    assert_eq!(desk.revoke("tablet"), Ok(true));
    let answered = std::time::Instant::now();
    let (word, taken, _relayed) = engine.join().unwrap();
    assert_eq!(word.addr, osc_contract::RELAY_SESSION_REVOKED);
    assert_eq!(
        word.args,
        [
            OscType::Long(STAND_IN_SESSION),
            OscType::Long(STAND_IN_INSTANCE)
        ]
    );
    assert!(
        taken <= answered,
        "taken before the revocation was answered"
    );
    assert!(
        answered - asked < Duration::from_secs(5),
        "{:?}",
        answered - asked
    );
    let _ = flood.join();
    bench.sender.resume().unwrap();
    let _ = sys::shutdown::take_resume_request();
    drop(bench);
}

/// Outside standby the listener goes with the control port, as before: an
/// engine of this process that takes the port over (a player changing
/// tracks) binds the authenticated port the one it replaces let go.
#[test]
fn a_successor_in_the_process_takes_the_authenticated_port_too() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let bench = Bench::new("relay-successor");
    let reply = {
        let mut bench_local = bench.loopback();
        bench_local.send(osc_contract::PAIR_LIST, vec![]);
        let reply = bench_local
            .until(osc_contract::PAIR_REPLY)
            .expect("answered");
        serde_json::from_str::<serde_json::Value>(&text(reply.last().unwrap(), 0)).unwrap()
    };
    let rport = reply["port"].as_u64().unwrap() as u16;
    let mut successor = test_sender();
    successor.attach_renderer_control(fixture_control());
    successor.set_remote_control(Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, rport)));
    successor.set_remote_control_dir(bench.dir.clone());
    successor.start_listener(bench.port, true).unwrap();
    assert!(successor.is_listening());
    assert!(
        !bench.sender.remote_front.as_ref().unwrap().is_running(),
        "the replaced engine's listener ended with its control port"
    );
    assert!(
        successor
            .remote_front
            .as_ref()
            .is_some_and(|front| front.is_running()),
        "the successor bound the authenticated port"
    );
    drop(successor);
    drop(bench);
}

/// Ask a pairing question on `wire`, a local connection to some engine.
fn ask_on(wire: &mut Wire<TcpStream>, addr: &str, args: Vec<OscType>) -> serde_json::Value {
    wire.send(addr, args);
    let reply = wire
        .until(osc_contract::PAIR_REPLY)
        .expect("a pairing request is answered");
    serde_json::from_str(&text(reply.last().unwrap(), 0)).unwrap()
}

fn local_to(port: u16) -> Wire<TcpStream> {
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    Wire { stream }
}

/// The relay answers in the order the client sent: a packet the relay
/// refuses is answered after what the engine answers for the packets before
/// it, and a client's sync is acknowledged with its own arguments.
#[test]
fn the_relay_answers_in_the_order_the_client_sent() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::new("relay-order");
    let (_, token, rport, fingerprint) = bench.pair("phone", "operator");
    bench.sender.enter_standby();
    let (player, _player_control) = player_on(bench.port);

    let mut operator = authed(rport, &fingerprint, &token);
    operator.send(osc_contract::SYNC, vec![OscType::Int(1), s("first")]);
    operator.send(osc_contract::CONTROL_SAVE_CONFIG, vec![]);
    operator.send(osc_contract::SYNC, vec![OscType::Int(2)]);
    operator.send(osc_contract::PAIR_LIST, vec![]);
    operator.send(osc_contract::SYNC, vec![]);
    let mut seen = Vec::new();
    while seen.len() < 5 {
        let msg = operator.next().expect("answered");
        if [
            osc_contract::SYNC_ACK,
            osc_contract::STATE_CONTROL_ERROR,
            osc_contract::PAIR_REPLY,
        ]
        .contains(&msg.addr.as_str())
        {
            seen.push((msg.addr, msg.args));
        }
    }
    assert_eq!(
        seen[0],
        (
            osc_contract::SYNC_ACK.into(),
            vec![OscType::Int(1), s("first")]
        )
    );
    assert_eq!(seen[1].0, osc_contract::STATE_CONTROL_ERROR);
    assert_eq!(
        seen[2],
        (osc_contract::SYNC_ACK.into(), vec![OscType::Int(2)])
    );
    assert_eq!(seen[3].0, osc_contract::PAIR_REPLY);
    assert_eq!(seen[4], (osc_contract::SYNC_ACK.into(), vec![]));
    drop(operator);
    drop(player);
    bench.sender.resume().unwrap();
    let _ = sys::shutdown::take_resume_request();
    drop(bench);
}

/// Puts back, as the test ends, passed or not, the process-wide state a
/// handover leaves: the standby and resume requests, whether this process
/// yields, the resume socket a yield handler made, and what a standby said of
/// itself.
struct HandoverReset;

impl Drop for HandoverReset {
    fn drop(&mut self) {
        sys::shutdown::set_yieldable(false);
        let _ = sys::shutdown::take_standby_request();
        let _ = sys::shutdown::take_resume_request();
        *super::RESUME_SOCKET
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        for told in [&super::RESUME_TARGET, &super::RELAYED_BY] {
            *told.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
}

/// A yield request asked again (the requester resends it halfway through
/// its wait) and answered after the engine's loop took the first one: the
/// engine stands by once, on the resume socket both answers advertised, the
/// one the requester resumes it on; no second standby is left asked for, which
/// would stand it by again, with nobody to relay to, once it resumes.
#[test]
fn a_yield_asked_twice_stands_the_engine_by_once_on_the_same_socket() {
    use std::net::UdpSocket;
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = HandoverReset;
    sys::shutdown::set_yieldable(true);
    let _ = sys::shutdown::take_standby_request();
    let mut bench = Bench::new("yield-twice");
    let asker = UdpSocket::bind("127.0.0.1:0").unwrap();
    asker
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let request = rosc::encoder::encode(&OscPacket::Message(OscMessage {
        addr: osc_contract::CONTROL_YIELD_PORT.to_string(),
        args: vec![],
    }))
    .unwrap();
    let ask = || {
        asker.send_to(&request, ("127.0.0.1", bench.port)).unwrap();
        let mut buf = [0u8; 256];
        loop {
            let (len, _) = asker.recv_from(&mut buf).expect("the yield is answered");
            if let Ok((_, OscPacket::Message(reply))) = super::decode::decode_datagram(&buf[..len])
                && reply.addr == super::STANDBY_RESUME_REPLY
                && let Some(OscType::Int(port)) = reply.args.first()
            {
                return *port as u16;
            }
        }
    };
    // Taken by the engine's loop, which then stands it by: the handler asks
    // for it just after it answers.
    let standing_by = || {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !sys::shutdown::take_standby_request() {
            assert!(std::time::Instant::now() < deadline, "asked to stand by");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let first = ask();
    standing_by();
    let last = ask();
    assert_eq!(first, last, "one resume port per handover");
    // The handler asked again, before the listener stopped.
    bench.sender.enter_standby();
    // Held, so only `resume` brings the engine back, not its port probe.
    let taker = UdpSocket::bind(("127.0.0.1", bench.port)).unwrap();

    assert!(
        !sys::shutdown::take_standby_request(),
        "no standby left asked for"
    );
    let resume = rosc::encoder::encode(&OscPacket::Message(OscMessage {
        addr: osc_contract::CONTROL_RESUME.to_string(),
        args: vec![],
    }))
    .unwrap();
    asker.send_to(&resume, ("127.0.0.1", last)).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !sys::shutdown::take_resume_request() {
        assert!(
            std::time::Instant::now() < deadline,
            "resumed on the socket it advertised"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(taker);
    bench.sender.resume().unwrap();
    assert!(bench.sender.is_listening());
    drop(bench);
}

/// Two players ask for the port before it is free (review remark 12): each
/// is told the resume port the standby then listens on, so whichever of them
/// takes the control port reaches the pairing desk through it, and resumes
/// the standby.
#[test]
fn whichever_of_two_requesters_takes_the_port_reaches_the_standby() {
    use std::net::UdpSocket;
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = HandoverReset;
    sys::shutdown::set_yieldable(true);
    let _ = sys::shutdown::take_standby_request();
    let mut bench = Bench::new("yield-two-players");
    let request = rosc::encoder::encode(&OscPacket::Message(OscMessage {
        addr: osc_contract::CONTROL_YIELD_PORT.to_string(),
        args: vec![],
    }))
    .unwrap();
    let told: Vec<(u16, Option<u16>)> = (0..2)
        .map(|_| {
            let player = UdpSocket::bind("127.0.0.1:0").unwrap();
            player
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            player.send_to(&request, ("127.0.0.1", bench.port)).unwrap();
            let mut buf = [0u8; 256];
            let (len, _) = player.recv_from(&mut buf).expect("the yield is answered");
            match super::decode::decode_datagram(&buf[..len]) {
                Ok((_, OscPacket::Message(reply))) => super::yield_reply(&reply).unwrap(),
                other => panic!("{other:?}"),
            }
        })
        .collect();
    bench.sender.enter_standby();
    let holder = UdpSocket::bind(("127.0.0.1", bench.port)).unwrap();
    for (player, (resume, relay)) in told.into_iter().enumerate() {
        assert!(relay.is_some(), "the standby relays");
        let list = OscMessage {
            addr: osc_contract::PAIR_LIST.into(),
            args: vec![],
        };
        let reply = super::keeper::forward_pairing(&list, resume)
            .unwrap_or_else(|e| panic!("player {player}: {e}"));
        assert_eq!(super::answer_as(&reply, 1)["ok"], true, "player {player}");
    }
    drop(holder);
    bench.sender.resume().unwrap();
    drop(bench);
}

/// Player A quits and player B takes the port before the standby does
/// (review remark 13). B was told nothing, and its own authenticated listener
/// finds the port held; the standby's resume fails, and it says to B, as it
/// stands by again, that it relays and where: B's pairing requests then reach
/// it, a revocation ends the relayed client, and B resumes it as it leaves.
#[test]
fn a_player_that_took_the_port_between_owners_is_told_who_keeps_pairing() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = HandoverReset;
    let mut bench = Bench::new("announced");
    let (_, token, rport, fingerprint) = bench.pair("tablet", "operator");
    // Yielded to A, which has left; B finds the port free.
    let resume_port = super::prepare_standby_resume_port(None).unwrap();
    bench.sender.enter_standby();
    let player_dir = std::env::temp_dir().join(format!(
        "remote-tests-announced-player-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&player_dir);
    std::fs::create_dir_all(&player_dir).unwrap();
    let mut player = test_sender();
    player.attach_renderer_control(fixture_control());
    player.set_remote_control(Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, rport)));
    player.set_remote_control_dir(player_dir.clone());
    player.start_listener(bench.port, false).unwrap();
    assert!(player.is_listening() && player.stream_bound_at_start());
    let mut studio = local_to(bench.port);
    let reply = ask_on(&mut studio, osc_contract::PAIR_LIST, vec![]);
    assert_eq!(reply["listener"], "failed", "{reply}");

    // In another process: the resume does not reach B's listener directly.
    let release = super::LOCAL_RX_RELEASE.lock().unwrap().take();
    bench.sender.resume().unwrap();
    assert!(!bench.sender.is_listening(), "B holds the port");
    *super::LOCAL_RX_RELEASE.lock().unwrap() = release;
    bench.sender.enter_standby();
    let standing_by = std::time::Instant::now();
    let listed = loop {
        let reply = ask_on(&mut studio, osc_contract::PAIR_LIST, vec![]);
        if reply["ok"] == true {
            break reply;
        }
        assert!(
            standing_by.elapsed() < Duration::from_millis(1900),
            "told as the standby starts again, before its first probe: {reply}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(listed["clients"][0]["name"], "tablet", "{listed}");
    assert_eq!(listed["instance"], player.instance_epoch, "{listed}");

    let mut tablet = authed(rport, &fingerprint, &token);
    assert!(!tablet.is_disconnected(), "relayed to B");
    let revoked = ask_on(&mut studio, osc_contract::PAIR_REVOKE, vec![s("tablet")]);
    assert_eq!(revoked["ok"], true, "{revoked}");
    assert!(tablet.is_disconnected_soon(), "revoked through B");

    // B leaves: it resumes the standby, on the port the standby named.
    drop(studio);
    assert!(player.resumes_external_standby_on_drop());
    assert_eq!(*super::RESUME_TARGET.lock().unwrap(), Some(resume_port));
    drop(player);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !sys::shutdown::take_resume_request() {
        assert!(std::time::Instant::now() < deadline, "resumed");
        std::thread::sleep(Duration::from_millis(10));
    }
    bench.sender.resume().unwrap();
    assert!(bench.sender.is_listening());
    drop(bench);
    let _ = std::fs::remove_dir_all(player_dir);
}

/// Player A crashes and player B takes the port before the standby's probe
/// finds it free: the probe that finds it held tells B, with no resume asked.
#[test]
fn a_player_that_took_the_port_after_a_crash_is_told_by_the_probe() {
    told_by_the_probe("announced-probe", sys::RendererService::NotInstalled);
}

/// The same when the standby is the machine's renderer service: the player's
/// engine, which first says that remote control is the service's, forwards
/// pairing to it once told.
#[test]
fn a_player_that_took_the_port_after_a_crash_is_told_by_the_service() {
    told_by_the_probe("announced-service", sys::RendererService::Running);
}

fn told_by_the_probe(name: &str, service: sys::RendererService) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = HandoverReset;
    let mut bench = Bench::new(name);
    let _ = bench.pair("tablet", "operator");
    // Yielded to A, which has crashed; B finds the port free.
    super::prepare_standby_resume_port(None).unwrap();
    bench.sender.enter_standby();
    let _service = ServiceSeen::set(service);
    let (player, _) = player_on(bench.port);
    let mut studio = local_to(bench.port);
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let listed = loop {
        let reply = ask_on(&mut studio, osc_contract::PAIR_LIST, vec![]);
        if reply["ok"] == true {
            break reply;
        }
        // Until then, the reason is this engine's own.
        assert_eq!(
            reply["error"]
                .as_str()
                .unwrap()
                .contains("needs it running"),
            service != sys::RendererService::NotInstalled,
            "{reply}"
        );
        assert!(std::time::Instant::now() < deadline, "{reply}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(listed["clients"][0]["name"], "tablet", "{listed}");
    drop(studio);
    drop(player);
    bench.sender.resume().unwrap();
    drop(bench);
}

/// Who may tell an engine where its pairing requests go, and when it
/// listens: only the socket the word names, on loopback, and only an engine
/// with no pairing desk; the standby an engine displaced itself stays the
/// one it resumes.
#[test]
fn a_standbys_word_is_taken_from_that_standby_alone() {
    use super::peer::Peer;
    use super::{ListenerOff, Pairing, RELAYED_BY, RESUME_TARGET, standby_announced};
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = HandoverReset;
    let word = |args: Vec<OscType>| OscMessage {
        addr: osc_contract::YIELD_RESUME_PORT.into(),
        args,
    };
    let relays = word(vec![OscType::Int(40001), OscType::Int(9031)]);
    let from = |addr: &str| Peer::Udp(addr.parse().unwrap());
    let standby = from("127.0.0.1:40001");
    let off = || {
        Pairing::Off(ListenerOff {
            unconfigured: false,
            why: String::new(),
        })
    };
    let targets = || (*RESUME_TARGET.lock().unwrap(), *RELAYED_BY.lock().unwrap());
    *RESUME_TARGET.lock().unwrap() = None;
    *RELAYED_BY.lock().unwrap() = None;

    for stranger in ["127.0.0.1:40002", "127.0.0.2:40001", "192.168.1.5:40001"] {
        assert_eq!(standby_announced(&relays, &from(stranger), &off()), None);
    }
    let relays_nothing = word(vec![OscType::Int(40001)]);
    assert_eq!(standby_announced(&relays_nothing, &standby, &off()), None);
    let forwarding = Pairing::Forward { standby: 40009 };
    assert_eq!(standby_announced(&relays, &standby, &forwarding), None);
    assert_eq!(targets(), (None, None), "nothing recorded");

    assert_eq!(standby_announced(&relays, &standby, &off()), Some(40001));
    assert_eq!(targets(), (Some(40001), Some(9031)));

    // Another standby, displaced by this engine, is still resumed by it.
    *RESUME_TARGET.lock().unwrap() = Some(40007);
    *RELAYED_BY.lock().unwrap() = None;
    assert_eq!(standby_announced(&relays, &standby, &off()), Some(40001));
    assert_eq!(targets(), (Some(40007), None));
}

/// A pairing request forwarded to the standby is answered whatever the
/// registry holds (review remark 11): with every place taken by a name of
/// the longest kind (64 characters of four bytes each), the client list and
/// a revocation come back whole. The resume socket they leave through sends
/// as large a datagram as the engine's own: macOS starts a socket at 9,216
/// bytes, and the list runs past that. Linux starts one far above the
/// largest datagram, so there only the macOS run tells the send buffer's
/// part.
#[test]
fn a_full_registry_is_listed_through_the_standby() {
    use runtime_control::remote_policy::Role;
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = HandoverReset;
    let mut bench = Bench::new("standby-full-registry");
    let auth = Arc::clone(&bench.sender.remote_front.as_ref().unwrap().desk().auth);
    let name = |n: usize| format!("{n:02}{}", "\u{1D11E}".repeat(62));
    for n in 0..64 {
        let code = auth.begin_pairing(&name(n), Role::Viewer).unwrap();
        auth.pair(&code, std::net::IpAddr::from(Ipv4Addr::LOCALHOST))
            .unwrap();
    }
    let resume_port = super::prepare_standby_resume_port(None).unwrap();
    {
        let slot = super::RESUME_SOCKET.lock().unwrap();
        let (socket, _) = slot.as_ref().unwrap();
        assert!(
            socket2::SockRef::from(socket).send_buffer_size().unwrap()
                >= super::transport::TX_DATAGRAM_MAX,
            "the resume socket sends the largest datagram"
        );
    }
    bench.sender.enter_standby();

    let forward = |addr: &str, args: Vec<OscType>| {
        let reply = super::keeper::forward_pairing(
            &OscMessage {
                addr: addr.into(),
                args,
            },
            resume_port,
        )
        .expect("the standby answers");
        let Ok((_, OscPacket::Message(reply))) = super::decode::decode_datagram(&reply) else {
            panic!("a pairing reply");
        };
        serde_json::from_str::<serde_json::Value>(&text(&reply, 0)).unwrap()
    };
    let listed = forward(osc_contract::PAIR_LIST, vec![]);
    let names: Vec<_> = listed["clients"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names.len(), 64, "{listed}");
    assert!(names.contains(&name(63)));
    let revoked = forward(osc_contract::PAIR_REVOKE, vec![s(&name(63))]);
    assert_eq!(revoked["ok"], true, "{revoked}");
    assert_eq!(auth.clients().len(), 63);

    bench.sender.resume().unwrap();
    let _ = sys::shutdown::take_resume_request();
    drop(bench);
}

/// What cannot be decoded is answered through the relay as the engine
/// answers it directly (review remark 10): an `undecodable` error, in the
/// order sent, once in the engine's interval however many come.
#[test]
fn an_undecodable_packet_is_answered_through_the_relay_as_directly() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = HandoverReset;
    let mut bench = Bench::new("relay-undecodable");
    let (_, token, rport, fingerprint) = bench.pair("phone", "operator");
    // Two undecodable frames, then a sync: what comes back up to its ack.
    let answers = |client: &mut Tls| {
        for _ in 0..2 {
            client
                .stream
                .write_all(&frame(b"\x00\x01\x02\x03").unwrap())
                .unwrap();
        }
        client.send(osc_contract::SYNC, vec![OscType::Int(7)]);
        client.stream.flush().unwrap();
        client
            .until(osc_contract::SYNC_ACK)
            .expect("the sync is acknowledged")
            .into_iter()
            .filter(|msg| {
                [osc_contract::SYNC_ACK, osc_contract::STATE_CONTROL_ERROR]
                    .contains(&msg.addr.as_str())
            })
            .map(|msg| {
                let code = (msg.addr == osc_contract::STATE_CONTROL_ERROR)
                    .then(|| (text(&msg, 0), text(&msg, 1)));
                (msg.addr, code)
            })
            .collect::<Vec<_>>()
    };
    let expected = vec![
        (
            osc_contract::STATE_CONTROL_ERROR.to_string(),
            Some((
                String::new(),
                osc_contract::CONTROL_ERROR_UNDECODABLE.to_string(),
            )),
        ),
        (osc_contract::SYNC_ACK.to_string(), None),
    ];

    let mut direct = authed(rport, &fingerprint, &token);
    assert_eq!(
        answers(&mut direct),
        expected,
        "served by the engine itself"
    );
    drop(direct);

    bench.sender.enter_standby();
    let (player, _player_control) = player_on(bench.port);
    *super::relay::UNDECODABLE_ANSWERS.lock().unwrap() = super::WarnLimiter::new();
    let mut relayed = authed(rport, &fingerprint, &token);
    assert_eq!(answers(&mut relayed), expected, "relayed");
    assert!(!relayed.is_disconnected(), "the session goes on");
    drop(relayed);
    drop(player);
    bench.sender.resume().unwrap();
    let _ = sys::shutdown::take_resume_request();
    drop(bench);
}

/// The whole handover, as a player does it: the player's engine asks the
/// engine on the port to yield, is told the port the standby keeps
/// relaying on, opens no listener of its own, and sends the pairing
/// requests it is asked on to the standby, which answers them with its
/// registry. A client paired that way is relayed to the player's engine;
/// revoked that way, its session ends. A successor in the player's process
/// (a track change) does the same; the player quitting gives everything back.
#[test]
fn pairing_on_a_players_engine_goes_to_the_standby_that_relays() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    sys::shutdown::set_yieldable(true);
    let _ = sys::shutdown::take_standby_request();
    let mut bench = Bench::new("relay-pairing");
    let port = bench.port;
    let rport = bench.ask(osc_contract::PAIR_LIST, vec![])["port"]
        .as_u64()
        .unwrap() as u16;

    // The player's engine is in another process: it finds the port held,
    // not released by an engine of its own.
    *super::LOCAL_RX_RELEASE.lock().unwrap() = None;
    // The player's engine, configured for a listener of its own too.
    let player_control = fixture_control();
    let player = {
        let control = Arc::clone(&player_control);
        let dir = bench.dir.join("player");
        std::thread::spawn(move || {
            let mut player = test_sender();
            player.attach_renderer_control(control);
            player.set_remote_control(Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)));
            player.set_remote_control_dir(dir);
            player.start_listener(port, true).unwrap();
            player
        })
    };
    // The engine on the port stands by when asked, as its render loop does.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !sys::shutdown::take_standby_request() {
        assert!(std::time::Instant::now() < deadline, "asked to yield");
        std::thread::sleep(Duration::from_millis(10));
    }
    bench.sender.enter_standby();
    let player = player.join().unwrap();
    assert!(player.is_listening());
    assert!(
        player.remote_front.is_none(),
        "the player opened no listener"
    );
    assert_eq!(super::relayed_by().map(|(_, relay)| relay), Some(rport));

    // Pairing asked of the player's engine, answered by the standby.
    let mut studio = local_to(port);
    let reply = ask_on(
        &mut studio,
        osc_contract::PAIR_BEGIN,
        vec![s("laptop"), s("operator")],
    );
    assert_eq!(reply["port"].as_u64(), Some(u64::from(rport)), "{reply}");
    let (mut laptop, ..) = pair_with(&reply, "laptop", "operator");
    laptop.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.5)]);
    assert!(refusals(&mut laptop).is_empty());
    assert_eq!(
        player_control.live.read().master_gain,
        0.5,
        "relayed to the player's"
    );
    let listed = ask_on(&mut studio, osc_contract::PAIR_LIST, vec![]);
    assert!(
        listed["clients"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "laptop"),
        "{listed}"
    );

    // A relayed session asks the player's engine: not from this machine.
    let mut relayed = local_to(port);
    relayed.send(osc_contract::RELAY_SESSION, vec![s("admin"), s("x")]);
    assert_eq!(relayed.next().unwrap().addr, osc_contract::RELAY_SESSION_OK);
    let refused = ask_on(&mut relayed, osc_contract::PAIR_LIST, vec![]);
    assert_eq!(refused["ok"], false, "{refused}");

    // A successor in the player's process takes the port the same way.
    let mut successor = test_sender();
    successor.attach_renderer_control(Arc::clone(&player_control));
    successor.set_remote_control(Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)));
    successor.set_remote_control_dir(bench.dir.join("player"));
    successor.start_listener(port, true).unwrap();
    assert!(successor.is_listening() && successor.remote_front.is_none());
    drop(player);
    assert!(
        super::relayed_by().is_some(),
        "a track change keeps the relay"
    );
    let mut studio = local_to(port);

    // Revoked through the successor: the relayed session ends.
    let revoked = ask_on(&mut studio, osc_contract::PAIR_REVOKE, vec![s("laptop")]);
    assert_eq!(revoked["ok"], true, "{revoked}");
    assert!(laptop.is_disconnected());

    // A resume while the player still holds the port (early, or sent by
    // another program) fails, and the engine stands by again: on the same
    // resume socket, so pairing through the player still reaches it.
    // The player is another process: its port is not given back in-process.
    let players = super::LOCAL_RX_RELEASE.lock().unwrap().take();
    sys::shutdown::set_yieldable(false);
    let _ = bench.sender.resume();
    assert!(!bench.sender.is_listening(), "the port is the player's");
    *super::LOCAL_RX_RELEASE.lock().unwrap() = players;
    let _ = sys::shutdown::take_standby_request();
    bench.sender.enter_standby();
    sys::shutdown::set_yieldable(true);
    let listed = ask_on(&mut studio, osc_contract::PAIR_LIST, vec![]);
    assert_eq!(listed["ok"], true, "{listed}");
    assert_eq!(listed["port"].as_u64(), Some(u64::from(rport)), "{listed}");

    // The player quits: the standby is told to resume, and the relay is no
    // longer this process's.
    drop(successor);
    assert!(super::relayed_by().is_none());
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !sys::shutdown::take_resume_request() {
        assert!(std::time::Instant::now() < deadline, "told to resume");
        std::thread::sleep(Duration::from_millis(10));
    }
    bench.sender.resume().unwrap();
    assert!(bench.sender.is_listening());
    sys::shutdown::set_yieldable(false);
    drop(bench);
}

/// A standby bound to every address hears the yield request of a player
/// bound to another loopback address (review remark 9): it relays to the
/// address the player asked from, where the player's stream transport
/// listens, not to `127.0.0.1`, where nothing does. Its relayed clients then
/// reach the player's engine; before, each session ended at its first packet.
#[cfg(target_os = "linux")]
// only 127.0.0.1 exists on macOS; Windows lets a
// loopback address be bound beside a wildcard one on other terms
#[test]
fn a_standby_on_every_address_relays_to_the_players_own() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = HandoverReset;
    sys::shutdown::set_yieldable(true);
    let _ = sys::shutdown::take_standby_request();
    let player_address = Ipv4Addr::new(127, 0, 0, 2);
    let dir = std::env::temp_dir().join(format!(
        "remote-tests-relay-mixed-bind-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut standby = OscSender::listening_on(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1),
        Ipv4Addr::UNSPECIFIED,
    )
    .unwrap();
    standby.attach_renderer_control(fixture_control());
    standby.set_remote_control(Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)));
    standby.set_remote_control_dir(dir.clone());
    let port = listen_on_both(
        &mut standby,
        std::iter::repeat_with(free_port_on_both).take(8),
    )
    .expect("no port free on both transports for the standby");

    // Paired with the engine on the port, before the player comes.
    let mut local = local_to(port);
    let reply = ask_on(
        &mut local,
        osc_contract::PAIR_BEGIN,
        vec![s("tablet"), s("operator")],
    );
    let (_, token, rport, fingerprint) = pair_with(&reply, "tablet", "operator");
    drop(local);

    // The player's engine, in another process, on its own loopback address.
    *super::LOCAL_RX_RELEASE.lock().unwrap() = None;
    let player_control = fixture_control();
    let player = {
        let control = Arc::clone(&player_control);
        std::thread::spawn(move || {
            let mut player =
                OscSender::listening_on(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1), player_address)
                    .unwrap();
            player.attach_renderer_control(control);
            player.start_listener(port, true).unwrap();
            player
        })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !sys::shutdown::take_standby_request() {
        assert!(std::time::Instant::now() < deadline, "asked to yield");
        std::thread::sleep(Duration::from_millis(10));
    }
    standby.enter_standby();
    let player = player.join().unwrap();
    assert!(
        player.is_listening() && player.stream_bound_at_start(),
        "the player takes the port, both transports"
    );
    assert_eq!(super::relayed_by().map(|(_, relay)| relay), Some(rport));

    // Relayed to the player's engine, at its address.
    let mut tablet = authed(rport, &fingerprint, &token);
    tablet.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.5)]);
    assert!(refusals(&mut tablet).is_empty());
    assert!(!tablet.is_disconnected(), "the session goes on");
    assert_eq!(
        player_control.live.read().master_gain,
        0.5,
        "relayed to the player's"
    );

    // The player quits: the standby comes back.
    drop(player);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !sys::shutdown::take_resume_request() {
        assert!(std::time::Instant::now() < deadline, "told to resume");
        std::thread::sleep(Duration::from_millis(10));
    }
    standby.resume().unwrap();
    assert!(standby.is_listening());
    drop(standby);
    let _ = std::fs::remove_dir_all(dir);
}

/// Where a standby relays: its own address when it is bound to a loopback
/// one (only a player there can have asked it, an older one too, which asks
/// from `127.0.0.1`), else the loopback address the request came from, and
/// never an outside one.
#[test]
fn a_standby_relays_to_the_address_the_player_listens_on() {
    use super::relay_address;
    let two = Ipv4Addr::new(127, 0, 0, 2);
    let three = Ipv4Addr::new(127, 0, 0, 3);
    assert_eq!(relay_address(two, Some(Ipv4Addr::LOCALHOST)), two);
    assert_eq!(relay_address(two, None), two);
    assert_eq!(relay_address(Ipv4Addr::UNSPECIFIED, Some(three)), three);
    assert_eq!(
        relay_address(Ipv4Addr::UNSPECIFIED, None),
        Ipv4Addr::LOCALHOST
    );
    let lan = Ipv4Addr::new(192, 168, 1, 5);
    assert_eq!(relay_address(lan, Some(lan)), Ipv4Addr::LOCALHOST);
}

/// The player's engine answers for itself the pairing requests it passes
/// on: Studio reads one engine's list and acts on that engine. Its answers
/// name its own instance, not the standby's; a request naming the instance
/// it was meant for goes on when that is the player's engine, without the
/// argument (the standby is another instance), and is refused by the
/// player's engine itself when it names another, with nothing changed; and
/// withdrawing a code goes on like the other requests.
#[test]
fn a_players_engine_answers_for_itself_the_pairing_it_passes_on() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = HandoverReset;
    sys::shutdown::set_yieldable(true);
    let _ = sys::shutdown::take_standby_request();
    let mut bench = Bench::new("relay-pairing-instance");
    let port = bench.port;
    let standby_instance = bench.sender.instance_epoch;
    *super::LOCAL_RX_RELEASE.lock().unwrap() = None;
    let player = std::thread::spawn(move || {
        let mut player = test_sender();
        player.attach_renderer_control(fixture_control());
        player.start_listener(port, true).unwrap();
        player
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !sys::shutdown::take_standby_request() {
        assert!(std::time::Instant::now() < deadline, "asked to yield");
        std::thread::sleep(Duration::from_millis(10));
    }
    bench.sender.enter_standby();
    let player = player.join().unwrap();
    assert!(super::relayed_by().is_some(), "the standby relays");
    let instance = player.instance_epoch;
    assert_ne!(instance, standby_instance, "two engines, two instances");
    let mine = || OscType::Int(instance);
    let names = |reply: &serde_json::Value| -> Vec<String> {
        reply["clients"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_string())
            .collect()
    };

    let mut studio = local_to(port);
    let listed = ask_on(&mut studio, osc_contract::PAIR_LIST, vec![mine()]);
    assert_eq!(listed["ok"], true, "{listed}");
    assert_eq!(listed["instance"], instance, "the player's: {listed}");

    // A code, then withdrawn, both meant for the player's engine.
    let begun = ask_on(
        &mut studio,
        osc_contract::PAIR_BEGIN,
        vec![s("laptop"), s("viewer"), mine()],
    );
    assert_eq!(begun["ok"], true, "{begun}");
    assert_eq!(begun["instance"], instance, "{begun}");
    let code = begun["code"].as_str().unwrap().to_string();
    let withdrawn = ask_on(
        &mut studio,
        osc_contract::PAIR_WITHDRAW,
        vec![s("laptop"), s(&code), mine()],
    );
    assert_eq!(withdrawn["ok"], true, "{withdrawn}");
    assert_eq!(withdrawn["withdrawn"], true, "{withdrawn}");
    assert_eq!(withdrawn["instance"], instance, "{withdrawn}");

    // A client paired through the player's engine; a revocation meant for
    // another engine (here the standby's own instance) changes nothing.
    let begun = ask_on(
        &mut studio,
        osc_contract::PAIR_BEGIN,
        vec![s("phone"), s("viewer")],
    );
    let _phone = pair_with(&begun, "phone", "viewer");
    let refused = ask_on(
        &mut studio,
        osc_contract::PAIR_REVOKE,
        vec![s("phone"), OscType::Int(standby_instance)],
    );
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["error"], super::ANOTHER_INSTANCE, "{refused}");
    assert_eq!(refused["instance"], instance, "{refused}");
    let listed = ask_on(&mut studio, osc_contract::PAIR_LIST, vec![]);
    assert_eq!(names(&listed), vec!["phone".to_string()], "{listed}");
    let revoked = ask_on(
        &mut studio,
        osc_contract::PAIR_REVOKE,
        vec![s("phone"), mine()],
    );
    assert_eq!(revoked["ok"], true, "{revoked}");
    assert!(names(&revoked).is_empty(), "{revoked}");

    drop(studio);
    drop(player);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !sys::shutdown::take_resume_request() {
        assert!(std::time::Instant::now() < deadline, "told to resume");
        std::thread::sleep(Duration::from_millis(10));
    }
    bench.sender.resume().unwrap();
    drop(bench);
}

/// The standby's answer, passed back by the engine that forwarded the
/// request, names that engine; an answer that is not a pairing reply's
/// object is refused, never passed on half read.
#[test]
fn a_forwarded_answer_names_the_engine_that_passes_it_on() {
    let packet = |json: &str| {
        rosc::encoder::encode(&OscPacket::Message(OscMessage {
            addr: osc_contract::PAIR_REPLY.into(),
            args: vec![s(json)],
        }))
        .unwrap()
    };
    let answer = super::answer_as(&packet(r#"{"ok":true,"instance":1,"clients":[]}"#), 9);
    assert_eq!(answer["instance"], 9, "{answer}");
    assert_eq!(answer["ok"], true, "{answer}");
    for unreadable in [
        packet(r#""a string""#),
        packet("not json"),
        b"\x00garbage".to_vec(),
    ] {
        let answer = super::answer_as(&unreadable, 9);
        assert_eq!(answer["ok"], false, "{answer}");
        assert_eq!(answer["instance"], 9, "{answer}");
    }
    // Meant for this engine: goes on without the argument; for another:
    // refused here, naming this one.
    let ask = |args: Vec<OscType>| OscMessage {
        addr: osc_contract::PAIR_REVOKE.into(),
        args,
    };
    let sent = super::for_this_instance(ask(vec![s("x"), OscType::Int(9)]), 9).unwrap();
    assert_eq!(sent.args, vec![s("x")]);
    let sent = super::for_this_instance(ask(vec![s("x")]), 9).unwrap();
    assert_eq!(sent.args, vec![s("x")]);
    let refused = super::for_this_instance(ask(vec![s("x"), OscType::Int(8)]), 9).unwrap_err();
    assert_eq!(refused["ok"], false);
    assert_eq!(refused["instance"], 9);
}

/// The standby that relayed has gone (the renderer service was stopped
/// while the player plays): a pairing request on the player's engine is
/// answered with why, in time, and nothing else changes.
#[test]
fn pairing_on_a_players_engine_says_when_the_standby_is_gone() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // The process-wide state goes back as it was, the test passed or not.
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            *super::RESUME_TARGET.lock().unwrap() = None;
            *super::RELAYED_BY.lock().unwrap() = None;
        }
    }
    let _reset = Reset;
    let gone = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let gone_port = gone.local_addr().unwrap().port();
    *super::RESUME_TARGET.lock().unwrap() = Some(gone_port);
    *super::RELAYED_BY.lock().unwrap() = Some(9);
    let (player, _) = player_on(free_port_on_both());
    assert!(
        super::relayed_by().is_some(),
        "counted on while it is there"
    );
    drop(gone);
    let mut studio = local_to(player.rx_port);
    let asked = std::time::Instant::now();
    let reply = ask_on(&mut studio, osc_contract::PAIR_LIST, vec![]);
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(
        reply["error"].as_str().unwrap().contains("standing by"),
        "{reply}"
    );
    assert_eq!(reply["instance"], player.instance_epoch, "{reply}");
    assert!(asked.elapsed() < Duration::from_secs(3), "said at once");
    // Its port is free: the engines started here from now on no longer
    // count on it.
    assert!(super::relayed_by().is_none());
    drop(player);
}

/// A standby that stopped with nobody asking to pair since is not counted
/// on by the next engine started here (a track change): it opens the listener
/// its config asks for, whose port is free again.
#[test]
fn an_engine_does_not_count_on_a_standby_that_stopped() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = HandoverReset;
    let gone = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let gone_port = gone.local_addr().unwrap().port();
    drop(gone);
    *super::RESUME_TARGET.lock().unwrap() = Some(gone_port);
    *super::RELAYED_BY.lock().unwrap() = Some(9);
    let mut bench = Bench::new("standby-stopped");
    assert!(super::relayed_by().is_none());
    let _ = bench.pair("tablet", "viewer");
    drop(bench);
}

/// A client's pairing requests forwarded to the standby are answered in the
/// order it sent them, and the refusal of a request past what may wait comes
/// after the answers to those before it: a begin then five lists, the
/// standby slow on the begin.
#[test]
fn forwarded_pairing_answers_keep_the_clients_order() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let standby = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    standby
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let port = standby.local_addr().unwrap().port();
    let answering = std::thread::spawn(move || {
        let mut buf = [0u8; 1024];
        let mut first = true;
        while let Ok((len, asker)) = standby.recv_from(&mut buf) {
            let (_, OscPacket::Message(asked)) = rosc::decoder::decode_udp(&buf[..len]).unwrap()
            else {
                panic!("a message");
            };
            if std::mem::take(&mut first) {
                std::thread::sleep(Duration::from_millis(300));
            }
            let reply = serde_json::json!({ "ok": true, "asked": format!("{:?}", asked.args) });
            let bytes = rosc::encoder::encode(&OscPacket::Message(OscMessage {
                addr: osc_contract::PAIR_REPLY.into(),
                args: vec![OscType::String(reply.to_string())],
            }))
            .unwrap();
            standby.send_to(&bytes, asker).unwrap();
        }
    });
    let client = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let src = super::peer::Peer::Udp(client.local_addr().unwrap());
    let socket = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
    let asks = [osc_contract::PAIR_BEGIN]
        .into_iter()
        .chain([osc_contract::PAIR_LIST; 5]);
    // Each tagged with its rank, which the stand-in echoes (a text: an
    // integer last would name an instance).
    for (rank, addr) in asks.enumerate() {
        let msg = OscMessage {
            addr: addr.into(),
            args: vec![s(&rank.to_string())],
        };
        // As the dispatcher does with an answer given at once.
        if let Some(now) = super::forward_pairing(msg, port, 7, src.clone(), Arc::clone(&socket)) {
            let bytes = super::pair_reply_packet(&now).unwrap();
            src.send(&socket, &bytes).unwrap();
        }
    }
    let mut heard = Vec::new();
    let mut buf = [0u8; 1024];
    for _ in 0..6 {
        let (len, _) = client.recv_from(&mut buf).expect("an answer to each");
        let (_, OscPacket::Message(reply)) = rosc::decoder::decode_udp(&buf[..len]).unwrap() else {
            panic!("a message");
        };
        let reply: serde_json::Value = serde_json::from_str(&text(&reply, 0)).unwrap();
        assert_eq!(
            reply["instance"], 7,
            "named by the engine forwarding: {reply}"
        );
        heard.push(reply["asked"].as_str().map(str::to_string));
    }
    // The n-th answer is the n-th request's, or its refusal.
    for (rank, answer) in heard.iter().enumerate() {
        if let Some(asked) = answer {
            assert_eq!(*asked, format!("{:?}", [s(&rank.to_string())]), "{heard:?}");
        }
    }
    assert!(heard[0].is_some(), "the begin is forwarded: {heard:?}");
    assert!(heard.iter().any(Option::is_none), "one too many: {heard:?}");
    answering.join().unwrap();
    assert!(
        super::FORWARD_LINES.lock().unwrap().is_empty(),
        "the line is gone"
    );
}
