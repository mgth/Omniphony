//! Pairing another machine with the engine on this one (#1048): the
//! requests `orender pair` sends, sent by Studio instead
//! (`docs/remote-control.md`, part B).
//!
//! The engine answers `/omniphony/pair/{begin,list,revoke}` only to a client
//! on its own machine, and only while its authenticated listener runs; when
//! it does not, its refusal says why. Each request opens its own loopback
//! connection to the engine's stream transport on the control port, as
//! `orender pair` does, and reads the one answer addressed to it: the
//! listener's link, datagrams or stream, never carries a code.
//!
//! What `begin` answers is a one-time credential for ten minutes. Nothing
//! here logs it, and [`Answer`]'s `Debug` leaves it out.

use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use rosc::{OscMessage, OscPacket, OscType};

use crate::osc_contract;
use crate::osc_contract::stream::{frame, read_frame};

/// What to ask the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// A one-time code for a new client `name`, as `role` (`viewer`,
    /// `operator` or `admin`).
    Begin { name: String, role: String },
    /// The paired clients.
    List,
    /// Forget the client `name`, and end its connections.
    Revoke { name: String },
}

/// A paired client, as the engine lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    pub name: String,
    pub role: String,
}

/// The engine's answer to a request it accepted.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Answer {
    /// The one-time code, after [`Request::Begin`]. A credential: never
    /// logged, never written down.
    pub code: Option<String>,
    /// How long the code lasts.
    pub expires_seconds: Option<u64>,
    /// The engine's certificate fingerprint, `<digest>:<hex>`, which the new
    /// client pins.
    pub fingerprint: Option<String>,
    /// The authenticated listener's port.
    pub port: Option<u16>,
    /// The paired clients, after [`Request::List`] or [`Request::Revoke`].
    pub clients: Option<Vec<Client>>,
    /// Whether the engine runs as the Windows service, after
    /// [`Request::List`]; `None` from an engine before it said.
    pub service: Option<bool>,
    /// The engine instance that answered (its heartbeat epoch); `None` from
    /// an engine before it said.
    pub instance: Option<i32>,
}

impl std::fmt::Debug for Answer {
    /// Everything but the code, which only says whether there is one.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Answer")
            .field("code", &self.code.as_ref().map(|_| "<withheld>"))
            .field("expires_seconds", &self.expires_seconds)
            .field("fingerprint", &self.fingerprint)
            .field("port", &self.port)
            .field("clients", &self.clients)
            .field("service", &self.service)
            .field("instance", &self.instance)
            .finish()
    }
}

/// Why a request got no answer to use. Studio's own cases are named, for
/// the UI to say in the user's language; the engine's refusal and the
/// system's errors are their own words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The engine answered no, in its own words (the listener is off and
    /// why, a name it does not take, a client it does not know).
    Refused {
        why: String,
        /// The refusal is for the authenticated listener being off, and
        /// which way; `None` for another refusal, or from an engine before
        /// it said.
        listener: Option<ListenerOff>,
        /// The engine instance that answered.
        instance: Option<i32>,
    },
    /// The target is not on this machine: Studio asks only there.
    NotHere,
    /// Nothing answers on the port: the system's words.
    NoEngine(String),
    /// The connection failed before the answer: the system's words.
    Broken(String),
    /// The engine closed the connection, or sent everything but an answer.
    NoAnswer,
    /// The answer is not what the contract says.
    Malformed,
}

/// Why the engine has no authenticated listener, as it says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenerOff {
    /// The config gives it no address: `render.remote_control_port` is not
    /// set, or `render.remote_control_bind` is not an IPv4 address.
    Unconfigured,
    /// It is set, and the listener could not be opened: the engine says why.
    Failed,
}

impl Failure {
    /// A refusal, in the engine's words, with nothing more said.
    pub fn refused(why: &str) -> Self {
        Self::Refused {
            why: why.to_string(),
            listener: None,
            instance: None,
        }
    }
}

/// The engine instance an answer or a refusal came from, if it said.
pub fn instance(result: &Result<Answer, Failure>) -> Option<i32> {
    match result {
        Ok(answer) => answer.instance,
        Err(Failure::Refused { instance, .. }) => *instance,
        Err(_) => None,
    }
}

/// An answer is small; anything bigger on the connection is not for us.
const REPLY_MAX: usize = 256 * 1024;
/// A loopback engine answers at once; this only bounds a stuck one: each
/// step, and the whole exchange.
const PATIENCE: Duration = Duration::from_secs(5);
/// Packets the engine may send before the answer (a stream client is a
/// client like any other); past this many, it is not answering.
const PACKETS_MAX: usize = 4096;

/// Ask the engine at `target`, an address on this machine: its control port,
/// whose stream transport takes the request. Blocks on the network: call it
/// from a job.
pub fn ask(target: SocketAddr, request: &Request) -> Result<Answer, Failure> {
    if !target.ip().is_loopback() {
        return Err(Failure::NotHere);
    }
    let text = |text: &str| OscType::String(text.to_string());
    let (addr, args) = match request {
        Request::Begin { name, role } => (osc_contract::PAIR_BEGIN, vec![text(name), text(role)]),
        Request::List => (osc_contract::PAIR_LIST, Vec::new()),
        Request::Revoke { name } => (osc_contract::PAIR_REVOKE, vec![text(name)]),
    };
    let deadline = Instant::now() + PATIENCE;
    let unreachable = |e: std::io::Error| Failure::Broken(e.to_string());
    let mut stream = TcpStream::connect_timeout(&target, PATIENCE)
        .map_err(|e| Failure::NoEngine(e.to_string()))?;
    // Connecting took some of the time: writing and reading share the rest.
    let left = deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or(Failure::NoAnswer)?;
    stream.set_write_timeout(Some(left)).map_err(unreachable)?;
    let packet = rosc::encoder::encode(&OscPacket::Message(OscMessage {
        addr: addr.to_string(),
        args,
    }))
    .map_err(|_| Failure::Malformed)?;
    stream
        .write_all(&frame(&packet).map_err(unreachable)?)
        .map_err(unreachable)?;
    for _ in 0..PACKETS_MAX {
        // Whatever else the engine sends, the answer comes in time or not
        // at all: a process that only talks does not hold a job.
        let left = deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or(Failure::NoAnswer)?;
        stream.set_read_timeout(Some(left)).map_err(unreachable)?;
        let packet = read_frame(&mut stream, REPLY_MAX)
            .map_err(|e| match e.kind() {
                // Out of time: the engine did not answer.
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => Failure::NoAnswer,
                _ => unreachable(e),
            })?
            .ok_or(Failure::NoAnswer)?;
        if let Some(json) = reply_json(&packet) {
            return parse(&json);
        }
    }
    Err(Failure::NoAnswer)
}

/// The JSON of a `/omniphony/pair/reply`, or `None` for any other packet.
/// What nests deeper than the contract allows is not decoded (see
/// `osc::decode_datagram`).
fn reply_json(packet: &[u8]) -> Option<String> {
    crate::osc_contract::nesting::check(packet).ok()?;
    match rosc::decoder::decode_udp(packet).ok()?.1 {
        OscPacket::Message(message) if message.addr == osc_contract::PAIR_REPLY => {
            match message.args.into_iter().next() {
                Some(OscType::String(json)) => Some(json),
                // A reply without its JSON: malformed, not a refusal.
                _ => Some(String::new()),
            }
        }
        _ => None,
    }
}

/// Read the engine's reply. A refusal is the engine's own words.
pub(crate) fn parse(json: &str) -> Result<Answer, Failure> {
    let value: serde_json::Value = serde_json::from_str(json).map_err(|_| Failure::Malformed)?;
    let instance = value["instance"]
        .as_i64()
        .and_then(|instance| i32::try_from(instance).ok());
    if value["ok"] != true {
        return Err(Failure::Refused {
            // An engine that refuses says why; one that does not is
            // reported as it is, without words of Studio's.
            why: value["error"].as_str().unwrap_or_default().to_string(),
            listener: match value["listener"].as_str() {
                Some("unconfigured") => Some(ListenerOff::Unconfigured),
                Some("failed") => Some(ListenerOff::Failed),
                _ => None,
            },
            instance,
        });
    }
    let string = |key: &str| value[key].as_str().map(str::to_string);
    Ok(Answer {
        code: string("code").filter(|code| !code.is_empty()),
        expires_seconds: value["expiresSeconds"].as_u64(),
        fingerprint: string("fingerprint"),
        port: value["port"]
            .as_u64()
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port != 0),
        clients: value["clients"].as_array().map(|clients| {
            clients
                .iter()
                .filter_map(|client| {
                    Some(Client {
                        name: client["name"].as_str()?.to_string(),
                        role: client["role"].as_str()?.to_string(),
                    })
                })
                .collect()
        }),
        service: value["service"].as_bool(),
        instance,
    })
}

/// The link the new client opens, as `orender pair --host` prints it: where
/// the engine is, its certificate's fingerprint, and the code.
pub fn link(host: &str, port: u16, fingerprint: &str, code: &str) -> String {
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    format!("omniphony://{host}:{port}/?fp={fingerprint}&code={code}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpListener};

    /// An engine on loopback that answers the first request with `reply`,
    /// after `noise` packets of something else, and hands back what it was
    /// asked.
    pub(crate) fn fake_engine(
        reply: &'static str,
        noise: usize,
    ) -> (SocketAddr, std::thread::JoinHandle<OscMessage>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let engine = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let asked = read_frame(&mut stream, REPLY_MAX).unwrap().unwrap();
            let asked = match rosc::decoder::decode_udp(&asked).unwrap().1 {
                OscPacket::Message(message) => message,
                OscPacket::Bundle(_) => panic!("a bundle"),
            };
            let send = |stream: &mut TcpStream, addr: &str, json: &str| {
                let packet = rosc::encoder::encode(&OscPacket::Message(OscMessage {
                    addr: addr.into(),
                    args: vec![OscType::String(json.into())],
                }))
                .unwrap();
                stream.write_all(&frame(&packet).unwrap()).unwrap();
            };
            for _ in 0..noise {
                send(&mut stream, osc_contract::STATE_CAPABILITIES, "{}");
            }
            send(&mut stream, osc_contract::PAIR_REPLY, reply);
            asked
        });
        (addr, engine)
    }

    fn text(message: &OscMessage, index: usize) -> String {
        match message.args.get(index) {
            Some(OscType::String(text)) => text.clone(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_code_is_asked_for_by_name_and_role() {
        let (addr, engine) = fake_engine(
            r#"{"ok":true,"code":"ABCD-EFGH-JKLM","expiresSeconds":600,"fingerprint":"sha384:ab","port":9443}"#,
            3,
        );
        let answer = ask(
            addr,
            &Request::Begin {
                name: "tablet".into(),
                role: "operator".into(),
            },
        )
        .unwrap();
        let asked = engine.join().unwrap();
        assert_eq!(asked.addr, osc_contract::PAIR_BEGIN);
        assert_eq!(
            (text(&asked, 0), text(&asked, 1)),
            ("tablet".into(), "operator".into())
        );
        assert_eq!(answer.code.as_deref(), Some("ABCD-EFGH-JKLM"));
        assert_eq!(answer.expires_seconds, Some(600));
        assert_eq!(answer.port, Some(9443));
        assert_eq!(answer.fingerprint.as_deref(), Some("sha384:ab"));
    }

    #[test]
    fn the_list_says_which_engine_answers() {
        let (addr, engine) = fake_engine(
            r#"{"ok":true,"clients":[{"name":"tablet","role":"viewer"},{"role":"admin"}],"port":9443,"fingerprint":"sha384:ab","service":true}"#,
            0,
        );
        let answer = ask(addr, &Request::List).unwrap();
        assert_eq!(engine.join().unwrap().addr, osc_contract::PAIR_LIST);
        assert_eq!(
            answer.clients,
            Some(vec![Client {
                name: "tablet".into(),
                role: "viewer".into()
            }]),
            "a client without a name is skipped"
        );
        assert_eq!(answer.service, Some(true));
        // An engine before the field says nothing about it.
        assert_eq!(parse(r#"{"ok":true,"clients":[]}"#).unwrap().service, None);
    }

    #[test]
    fn a_revocation_names_the_client() {
        let (addr, engine) = fake_engine(r#"{"ok":true,"clients":[]}"#, 0);
        let answer = ask(
            addr,
            &Request::Revoke {
                name: "tablet".into(),
            },
        )
        .unwrap();
        let asked = engine.join().unwrap();
        assert_eq!(asked.addr, osc_contract::PAIR_REVOKE);
        assert_eq!(text(&asked, 0), "tablet");
        assert_eq!(answer.clients, Some(Vec::new()));
    }

    /// An engine whose listener is off says why, and which way; Studio
    /// shows its words.
    #[test]
    fn a_refusal_is_the_engines_own_words() {
        let (addr, engine) = fake_engine(
            r#"{"ok":false,"error":"the authenticated listener is off: set render.remote_control_port","listener":"unconfigured","instance":7}"#,
            0,
        );
        let refusal = ask(addr, &Request::List);
        assert_eq!(
            refusal,
            Err(Failure::Refused {
                why: "the authenticated listener is off: set render.remote_control_port".into(),
                listener: Some(ListenerOff::Unconfigured),
                instance: Some(7),
            })
        );
        assert_eq!(instance(&refusal), Some(7));
        engine.join().unwrap();
        assert!(matches!(
            parse(r#"{"ok":false,"error":"no","listener":"failed"}"#),
            Err(Failure::Refused {
                listener: Some(ListenerOff::Failed),
                instance: None,
                ..
            })
        ));
        // Another refusal, or one from an engine before the word.
        assert_eq!(parse(r#"{"ok":false}"#), Err(Failure::refused("")));
        assert_eq!(parse("not json"), Err(Failure::Malformed));
        // An answer names its engine too.
        assert_eq!(instance(&parse(r#"{"ok":true,"instance":-3}"#)), Some(-3));
        assert_eq!(instance(&parse(r#"{"ok":true}"#)), None);
    }

    #[test]
    fn no_engine_is_unreachable_and_another_machine_is_not_asked() {
        // A port nothing listens on: bound, then released.
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        assert!(matches!(
            ask(
                SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                &Request::List
            ),
            Err(Failure::NoEngine(_))
        ));
        assert_eq!(
            ask(SocketAddr::from(([192, 0, 2, 1], 9000)), &Request::List),
            Err(Failure::NotHere)
        );
    }

    /// An engine that hangs up, or talks of everything but the answer, gave
    /// no answer: Studio's words, not a refusal.
    #[test]
    fn an_engine_that_hangs_up_gave_no_answer() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let engine = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_frame(&mut stream, REPLY_MAX).unwrap();
        });
        assert_eq!(ask(addr, &Request::List), Err(Failure::NoAnswer));
        engine.join().unwrap();
    }

    /// An engine that takes the request and says nothing gave no answer,
    /// once the wait is over: not a broken connection.
    #[test]
    fn a_silent_engine_gave_no_answer() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let (done, wait) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_frame(&mut stream, REPLY_MAX).unwrap();
            // Held open, silent, until the test is over.
            let _ = wait.recv();
        });
        assert_eq!(ask(addr, &Request::List), Err(Failure::NoAnswer));
        drop(done);
    }

    /// A process on the port that talks and never answers is given up on
    /// in time, not after thousands of packets.
    #[test]
    fn a_chatty_port_is_given_up_on_in_time() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_frame(&mut stream, REPLY_MAX).unwrap();
            let packet = rosc::encoder::encode(&OscPacket::Message(OscMessage {
                addr: osc_contract::STATE_CAPABILITIES.into(),
                args: vec![OscType::String("{}".into())],
            }))
            .unwrap();
            let framed = frame(&packet).unwrap();
            // A packet every tenth of a second: never a pause a read times
            // out on, and far fewer than the packet limit before the deadline.
            while stream.write_all(&framed).is_ok() {
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let asked = Instant::now();
        assert_eq!(ask(addr, &Request::List), Err(Failure::NoAnswer));
        assert!(asked.elapsed() < PATIENCE * 2, "{:?}", asked.elapsed());
    }

    #[test]
    fn the_debug_form_withholds_the_code() {
        let answer = parse(r#"{"ok":true,"code":"ABCD-EFGH-JKLM","port":9443}"#).unwrap();
        let shown = format!("{answer:?}");
        assert!(!shown.contains("ABCD"), "{shown}");
        assert!(shown.contains("withheld"), "{shown}");
    }

    #[test]
    fn a_link_reads_back_as_the_connection_panel_reads_it() {
        let link = link(
            "192.168.1.20",
            9443,
            &format!("sha384:{}", "ab".repeat(48)),
            "ABCD-EFGH-JKLM",
        );
        let parsed = crate::osc::secure::PairingLink::parse(&link).unwrap();
        assert_eq!(parsed.host, "192.168.1.20");
        assert_eq!(parsed.port, 9443);
        assert_eq!(parsed.code, "ABCD-EFGH-JKLM");
        let v6 = super::link("fe80::1", 9443, "sha384:ab", "X");
        assert!(v6.starts_with("omniphony://[fe80::1]:9443/"), "{v6}");
    }
}
