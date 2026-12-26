//! The asking side of a pairing (`docs/remote-control.md`, part B): what
//! `orender pair` does, and any tool on the engine's machine may.
//!
//! The requests go to the running engine over the loopback stream transport,
//! which only a program on this machine reaches; the engine answers each to
//! its sender alone.

use std::io::Write;
use std::net::{Ipv4Addr, TcpStream};
use std::time::Duration;

use rosc::{OscMessage, OscPacket, OscType};
use runtime_control::osc_contract;
use runtime_control::osc_contract::stream::{frame, read_frame};

/// The engine's remote-control identity (its certificate and private key),
/// in its config directory.
pub const IDENTITY_FILE: &str = "remote-identity.pem";
/// The engine's paired clients, in its config directory.
pub const CLIENTS_FILE: &str = "remote-clients.json";
/// Both, as `orender hand-remote-files` hands them over.
pub const CREDENTIAL_FILES: [&str; 2] = [IDENTITY_FILE, CLIENTS_FILE];

/// What to ask the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingRequest {
    /// A one-time code for a new client `name`, as `role` (`viewer`,
    /// `operator` or `admin`).
    Begin { name: String, role: String },
    /// The paired clients.
    List,
    /// Forget the client `name`, and end its connections.
    Revoke { name: String },
}

/// The engine's answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PairingAnswer {
    /// The one-time code, after [`PairingRequest::Begin`].
    pub code: Option<String>,
    /// How long the code lasts.
    pub expires_seconds: Option<u64>,
    /// The engine's certificate fingerprint, `<digest>:<hex>` (`sha384`
    /// today), which a client pins.
    pub fingerprint: Option<String>,
    /// The authenticated listener's port.
    pub port: Option<u16>,
    /// The paired clients, `(name, role)`.
    pub clients: Vec<(String, String)>,
}

/// The answer to one request is small; anything else on the connection is
/// not for us.
const REPLY_MAX: usize = 256 * 1024;
const PATIENCE: Duration = Duration::from_secs(5);

/// Ask the engine listening on `control_port` of this machine, at the
/// loopback address `host` it takes its control at (`127.0.0.1`, or the
/// `127.0.0.2` its `osc_bind` names: two engines may share a port number on
/// two such addresses). `Err` carries what to tell the user: no engine
/// there, or the engine's own refusal.
pub fn ask(
    host: Ipv4Addr,
    control_port: u16,
    request: &PairingRequest,
) -> Result<PairingAnswer, String> {
    let text = |text: &str| OscType::String(text.to_string());
    let (addr, args) = match request {
        PairingRequest::Begin { name, role } => {
            (osc_contract::PAIR_BEGIN, vec![text(name), text(role)])
        }
        PairingRequest::List => (osc_contract::PAIR_LIST, Vec::new()),
        PairingRequest::Revoke { name } => (osc_contract::PAIR_REVOKE, vec![text(name)]),
    };
    let mut stream = TcpStream::connect((host, control_port)).map_err(|e| {
        format!("no engine answers on {host}:{control_port} ({e}); is orender running?")
    })?;
    let io = |e: std::io::Error| format!("the engine did not answer: {e}");
    stream.set_read_timeout(Some(PATIENCE)).map_err(io)?;
    stream.set_write_timeout(Some(PATIENCE)).map_err(io)?;
    let packet = rosc::encoder::encode(&OscPacket::Message(OscMessage {
        addr: addr.to_string(),
        args,
    }))
    .map_err(|e| e.to_string())?;
    stream.write_all(&frame(&packet).map_err(io)?).map_err(io)?;
    loop {
        let packet = read_frame(&mut stream, REPLY_MAX)
            .map_err(io)?
            .ok_or("the engine closed the connection without answering")?;
        if let Ok((_, OscPacket::Message(message))) = crate::osc::decode::decode_datagram(&packet)
            && message.addr == osc_contract::PAIR_REPLY
        {
            let Some(OscType::String(json)) = message.args.first() else {
                return Err("the engine's answer is malformed".into());
            };
            return parse(json);
        }
    }
}

fn parse(json: &str) -> Result<PairingAnswer, String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("the engine's answer is malformed: {e}"))?;
    if value["ok"] != true {
        return Err(value["error"]
            .as_str()
            .unwrap_or("the engine refused")
            .to_string());
    }
    let string = |key: &str| value[key].as_str().map(str::to_string);
    Ok(PairingAnswer {
        code: string("code"),
        expires_seconds: value["expiresSeconds"].as_u64(),
        fingerprint: string("fingerprint"),
        port: value["port"]
            .as_u64()
            .and_then(|port| u16::try_from(port).ok()),
        clients: value["clients"]
            .as_array()
            .map(|clients| {
                clients
                    .iter()
                    .filter_map(|client| {
                        Some((
                            client["name"].as_str()?.to_string(),
                            client["role"].as_str()?.to_string(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// The link a client opens to pair: where the engine is, its certificate's
/// fingerprint and the code.
pub fn pairing_link(host: &str, answer: &PairingAnswer) -> Option<String> {
    Some(format!(
        "omniphony://{host}:{}/?fp={}&code={}",
        answer.port?,
        answer.fingerprint.as_deref()?,
        answer.code.as_deref()?
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever holds the local port answers through the nesting guard: a
    /// reply nested deep enough to overflow the decoder's stack (12,000
    /// bundles, under the reply bound) is refused, not decoded.
    #[test]
    fn a_deeply_nested_reply_is_refused_before_it_is_decoded() {
        use std::net::TcpListener;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let fake = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_frame(&mut stream, REPLY_MAX).unwrap();
            let deep = runtime_control::osc_contract::nesting::nested_bundles(12_000);
            assert!(deep.len() < REPLY_MAX);
            stream.write_all(&frame(&deep).unwrap()).unwrap();
        });
        let refused = ask(Ipv4Addr::LOCALHOST, port, &PairingRequest::List).unwrap_err();
        assert!(refused.contains("without answering"), "{refused}");
        fake.join().unwrap();
    }

    #[test]
    fn a_refusal_is_the_engines_own_words() {
        assert_eq!(
            parse(r#"{"ok":false,"error":"no such client"}"#),
            Err("no such client".to_string())
        );
    }

    #[test]
    fn a_code_makes_a_link() {
        let answer = parse(
            r#"{"ok":true,"code":"ABCD-EFGH-JKLM","expiresSeconds":600,"fingerprint":"ab12","port":9443}"#,
        )
        .unwrap();
        assert_eq!(answer.expires_seconds, Some(600));
        assert_eq!(
            pairing_link("htpc.local", &answer).as_deref(),
            Some("omniphony://htpc.local:9443/?fp=ab12&code=ABCD-EFGH-JKLM")
        );
        assert_eq!(pairing_link("htpc.local", &PairingAnswer::default()), None);
    }
}
