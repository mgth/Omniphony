use std::net::UdpSocket;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use renderer::live_params::RendererControl;
use renderer::test_support::fixture_control;
use rosc::{OscArray, OscBundle, OscTime};

use super::*;
use crate::osc::peer::Peer;
use crate::osc::test_support::{SERIAL, listening_sender};

/// Called by the dispatcher before each control: a test acts there, between
/// two controls of one bundle.
pub(in crate::osc) fn about_to_dispatch(from: &Peer) {
    if let Some(act) = &*BETWEEN_CONTROLS.lock().unwrap_or_else(|e| e.into_inner()) {
        act(from);
    }
}

type Act = Box<dyn Fn(&Peer) + Send>;
static BETWEEN_CONTROLS: Mutex<Option<Act>> = Mutex::new(None);

/// Run `act` before each control dispatched, until this is dropped. Taken
/// with [`SERIAL`] held.
pub(in crate::osc) struct BetweenControls;

impl BetweenControls {
    pub(in crate::osc) fn run(act: impl Fn(&Peer) + Send + 'static) -> Self {
        *BETWEEN_CONTROLS.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(act));
        Self
    }
}

impl Drop for BetweenControls {
    fn drop(&mut self) {
        *BETWEEN_CONTROLS.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

const AT_ONCE: OscTime = OscTime {
    seconds: 0,
    fractional: 1,
};

fn message(addr: &str, args: Vec<OscType>) -> OscPacket {
    OscPacket::Message(OscMessage {
        addr: addr.into(),
        args,
    })
}

fn guard(epoch: i32, generation: i32) -> OscPacket {
    message(
        osc_contract::CONTROL_GUARD,
        vec![OscType::Int(epoch), OscType::Int(generation)],
    )
}

fn rear(value: f32) -> OscPacket {
    message(
        osc_contract::CONTROL_ROOM_RATIO_REAR,
        vec![OscType::Float(value)],
    )
}

fn bare(addr: &str) -> OscPacket {
    message(addr, vec![])
}

fn at(timetag: OscTime, content: Vec<OscPacket>) -> OscPacket {
    OscPacket::Bundle(OscBundle { timetag, content })
}

pub(in crate::osc) fn bundle(content: Vec<OscPacket>) -> Vec<u8> {
    encoded(&at(AT_ONCE, content))
}

fn encoded(packet: &OscPacket) -> Vec<u8> {
    rosc::encoder::encode(packet).unwrap()
}

/// A bundle of these elements, each framed as its bytes are.
fn framed(elements: &[Vec<u8>]) -> Vec<u8> {
    let mut out = [BUNDLE_TAG, IMMEDIATELY].concat();
    for element in elements {
        out.extend_from_slice(&(element.len() as u32).to_be_bytes());
        out.extend_from_slice(element);
    }
    out
}

/// `packet`, a message, with its type-tag string replaced by `tags`.
fn with_tags(packet: &OscPacket, tags: &[u8]) -> Vec<u8> {
    let OscPacket::Message(msg) = packet else {
        panic!("a message");
    };
    let padded = |bytes: &[u8]| {
        let mut out = bytes.to_vec();
        out.resize((bytes.len() + 4) & !3, 0);
        out
    };
    let whole = encoded(packet);
    let head = padded(msg.addr.as_bytes());
    let args = head.len() + padded(&vec![b','; msg.args.len() + 1]).len();
    [head, padded(tags), whole[args..].to_vec()].concat()
}

const CURRENT: Current = Current {
    instance_epoch: 7,
    profile_generation: 3,
    discarding: false,
};

/// What the listener makes of `datagram`: `None` when it is not the
/// dispatcher's, else the addresses it dispatches, or the code it answers.
fn outcome(datagram: &[u8], current: Current) -> Option<Result<Vec<String>, &'static str>> {
    let (_, packet) = rosc::decoder::decode_udp(datagram).expect("rosc takes it");
    if !carries_controls(&packet, datagram) {
        return None;
    }
    Some(match controls(packet, datagram, current) {
        Ok(messages) => Ok(messages.into_iter().map(|m| m.addr).collect()),
        Err(ControlOutcome::Invalid(_)) => Err("invalid"),
        Err(ControlOutcome::Stale(_)) => Err("stale"),
        Err(other) => panic!("a guard is refused as invalid or stale: {other:?}"),
    })
}

/// Current: the controls after the guard, in order. Another epoch, another
/// generation, or a pending reload: none, as stale. A generation past
/// `i32::MAX` compares as the int of the same bits.
#[test]
fn a_guard_lets_its_controls_through_only_while_current() {
    let switch = message(
        osc_contract::CONTROL_PROFILE_SWITCH,
        vec![OscType::String("b".into())],
    );
    let datagram = bundle(vec![guard(7, 3), rear(2.0), switch]);
    assert_eq!(
        outcome(&datagram, CURRENT),
        Some(Ok(vec![
            osc_contract::CONTROL_ROOM_RATIO_REAR.to_string(),
            osc_contract::CONTROL_PROFILE_SWITCH.to_string(),
        ]))
    );
    for stale in [
        Current {
            instance_epoch: 8,
            ..CURRENT
        },
        Current {
            profile_generation: 4,
            ..CURRENT
        },
        Current {
            discarding: true,
            ..CURRENT
        },
    ] {
        assert_eq!(outcome(&datagram, stale), Some(Err("stale")), "{stale:?}");
    }
    let wrapped = Current {
        profile_generation: u32::MAX,
        ..CURRENT
    };
    assert_eq!(
        outcome(&bundle(vec![guard(7, -1)]), wrapped),
        Some(Ok(vec![]))
    );
}

/// A bundle that names a guard and is not a well-formed guarded one is
/// refused whole, and as invalid though its guard is stale too.
#[test]
fn a_malformed_guarded_bundle_is_refused_whole() {
    let later = OscTime {
        seconds: u32::MAX,
        fractional: 0,
    };
    let guarded = |rest: Vec<OscPacket>| {
        let mut content = vec![guard(7, 3)];
        content.extend(rest);
        bundle(content)
    };
    let with_guard_args =
        |args: Vec<OscType>| bundle(vec![message(osc_contract::CONTROL_GUARD, args), rear(2.0)]);
    let cases = [
        ("one argument", with_guard_args(vec![OscType::Int(7)])),
        (
            "a float",
            with_guard_args(vec![OscType::Int(7), OscType::Float(3.0)]),
        ),
        (
            "three arguments",
            with_guard_args(vec![OscType::Int(7), OscType::Int(3), OscType::Int(0)]),
        ),
        (
            "a dated bundle",
            encoded(&at(later, vec![guard(7, 3), rear(2.0)])),
        ),
        (
            "a nested bundle",
            guarded(vec![at(AT_ONCE, vec![rear(2.0)])]),
        ),
        (
            "a session message",
            guarded(vec![bare(osc_contract::REGISTER)]),
        ),
        ("a second guard", guarded(vec![guard(7, 3)])),
        (
            "a guard after an edit",
            bundle(vec![rear(2.0), guard(7, 3)]),
        ),
        (
            "a guard in a nested bundle",
            bundle(vec![rear(2.0), at(AT_ONCE, vec![guard(7, 3)])]),
        ),
        (
            "a refresh",
            guarded(vec![bare(osc_contract::CONTROL_STATE_REFRESH)]),
        ),
        (
            "a measurement",
            guarded(vec![bare(osc_contract::CONTROL_MEASUREMENT)]),
        ),
        ("a guard alone", encoded(&guard(7, 3))),
        (
            "a control too many",
            guarded(vec![rear(2.0); osc_contract::GUARDED_CONTROLS_MAX + 1]),
        ),
    ];
    for (what, datagram) in &cases {
        for current in [
            CURRENT,
            Current {
                instance_epoch: 8,
                ..CURRENT
            },
        ] {
            assert_eq!(outcome(datagram, current), Some(Err("invalid")), "{what}");
        }
    }
    let full = guarded(vec![rear(2.0); osc_contract::GUARDED_CONTROLS_MAX]);
    assert!(matches!(outcome(&full, CURRENT), Some(Ok(_))));
}

/// `rosc` decodes a bundle cut short as its first elements, overlooks what
/// an element leaves of its own frame, and reads malformed type tags as
/// arguments: none of these passes for a guarded bundle.
#[test]
fn a_guarded_bundle_is_framed_whole() {
    let whole = bundle(vec![guard(7, 3), rear(2.0), rear(3.0)]);
    let mut cuts = 0;
    for cut in 1..=encoded(&rear(3.0)).len() + 3 {
        let datagram = &whole[..whole.len() - cut];
        // Where `rosc` refuses it, the listener answers `undecodable`.
        if rosc::decoder::decode_udp(datagram).is_ok() {
            cuts += 1;
            assert_eq!(outcome(datagram, CURRENT), Some(Err("invalid")), "-{cut}");
        }
    }
    assert!(cuts > 0, "rosc takes a bundle cut short");
    let stray = [whole, vec![0; 4]].concat();
    assert_eq!(outcome(&stray, CURRENT), Some(Err("invalid")), "stray");

    let slack = framed(&[
        encoded(&guard(7, 3)),
        [encoded(&rear(2.0)), vec![0; 4]].concat(),
    ]);
    assert_eq!(outcome(&slack, CURRENT), Some(Err("invalid")), "slack");

    for tags in [&b",[ii"[..], b",i[i", b"xii"] {
        let datagram = framed(&[with_tags(&guard(7, 3), tags), encoded(&rear(2.0))]);
        assert_eq!(
            outcome(&datagram, CURRENT),
            Some(Err("invalid")),
            "{}",
            String::from_utf8_lossy(tags)
        );
    }
    // The same builders, given what a sender writes.
    let sound = framed(&[
        with_tags(&guard(7, 3), b",ii"),
        encoded(&message(
            osc_contract::CONTROL_ROOM_RATIO_REAR,
            vec![OscType::Array(OscArray {
                content: vec![OscType::Float(2.0)],
            })],
        )),
    ]);
    assert!(matches!(outcome(&sound, CURRENT), Some(Ok(_))));
}

/// Every control that ends what the guard validated may only come last: the
/// profile operations and every process command but the log level, one added
/// to either included.
#[test]
fn what_ends_the_guard_comes_last() {
    let ending: Vec<&str> = osc_contract::ALL_CONTROL
        .iter()
        .copied()
        .filter(|addr| addr.starts_with("/omniphony/control/profile/"))
        .chain(runtime_control::command::PROCESS_COMMANDS.iter().copied())
        .filter(|&addr| addr != osc_contract::CONTROL_LOG_LEVEL)
        .collect();
    assert!(ending.len() >= 10, "{ending:?}");
    for addr in ending {
        let last = bundle(vec![guard(7, 3), rear(2.0), bare(addr)]);
        assert!(matches!(outcome(&last, CURRENT), Some(Ok(_))), "{addr}");
        let followed = bundle(vec![guard(7, 3), bare(addr), rear(2.0)]);
        assert_eq!(outcome(&followed, CURRENT), Some(Err("invalid")), "{addr}");
    }
}

/// What a client sends without a guard goes where it went: a control to the
/// dispatcher, malformed type tags and all, and any bundle to head tracking,
/// one that is cut short or holds controls included.
#[test]
fn without_a_guard_nothing_changes() {
    let sloppy = with_tags(&rear(2.0), b"xf");
    for lone in [encoded(&rear(2.0)), sloppy] {
        assert_eq!(
            outcome(&lone, CURRENT),
            Some(Ok(vec![osc_contract::CONTROL_ROOM_RATIO_REAR.to_string()]))
        );
    }
    let pose = message("/android/rotationvector", vec![OscType::Float(0.5); 3]);
    let feed = bundle(vec![pose.clone(), pose]);
    for datagram in [
        &feed[..],
        &feed[..feed.len() - 4],
        &bundle(vec![rear(2.0)]),
        &bundle(vec![]),
    ] {
        assert_eq!(outcome(datagram, CURRENT), None);
    }
}

/// A refusal quotes a bounded part of the offending address, so that it can
/// be sent whatever the request's size.
#[test]
fn a_refusal_stays_small_whatever_the_address() {
    let long = format!("/x{}", "é".repeat(40_000));
    let datagram = bundle(vec![guard(7, 3), bare(&long)]);
    let (_, packet) = rosc::decoder::decode_udp(&datagram).unwrap();
    let Err(ControlOutcome::Invalid(reason)) = controls(packet, &datagram, CURRENT) else {
        panic!("refused as invalid");
    };
    assert!(reason.len() < 300, "{}", reason.len());
}

/// A client of a listening engine, over UDP.
struct Client {
    socket: UdpSocket,
    port: u16,
}

impl Client {
    fn send(&self, datagram: &[u8]) {
        self.socket
            .send_to(datagram, ("127.0.0.1", self.port))
            .unwrap();
    }

    /// What was received up to the ack of a sync sent now: everything sent
    /// before it has been dispatched.
    fn dispatched(&self) -> Vec<OscMessage> {
        self.send(&encoded(&bare(osc_contract::SYNC)));
        let mut seen = Vec::new();
        let mut buf = vec![0u8; 70_000];
        loop {
            let len = self.socket.recv(&mut buf).expect("the sync is acked");
            let (_, packet) = rosc::decoder::decode_udp(&buf[..len]).unwrap();
            let messages = match packet {
                OscPacket::Message(msg) => vec![OscPacket::Message(msg)],
                OscPacket::Bundle(bundle) => bundle.content,
            };
            for packet in messages {
                match packet {
                    OscPacket::Message(m) if m.addr == osc_contract::SYNC_ACK => return seen,
                    OscPacket::Message(m) => seen.push(m),
                    OscPacket::Bundle(_) => panic!("the engine nests no bundle"),
                }
            }
        }
    }

    /// The refusals received up to now, as `(address, code)`.
    fn refusals(&self) -> Vec<(String, String)> {
        let text = |arg: &OscType| match arg {
            OscType::String(text) => text.clone(),
            other => panic!("a string: {other:?}"),
        };
        self.dispatched()
            .iter()
            .filter(|m| m.addr == osc_contract::STATE_CONTROL_ERROR)
            .map(|m| (text(&m.args[0]), text(&m.args[1])))
            .collect()
    }

    /// The pair the engine publishes, read as a client does.
    fn shown(&self) -> (i32, i32) {
        self.send(&encoded(&bare(osc_contract::CONTROL_STATE_REFRESH)));
        // The snapshot goes out before the ack.
        let seen = self.dispatched();
        let profiles = seen
            .iter()
            .rfind(|m| m.addr == osc_contract::STATE_PROFILES)
            .expect("the snapshot carries the profiles");
        let [OscType::String(json)] = &profiles.args[..] else {
            panic!("{profiles:?}");
        };
        let json: serde_json::Value = serde_json::from_str(json).unwrap();
        (
            i32::try_from(json["instance_epoch"].as_i64().unwrap()).unwrap(),
            u32::try_from(json["generation"].as_u64().unwrap()).unwrap() as i32,
        )
    }
}

fn client(port: u16) -> Client {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    Client { socket, port }
}

fn refused(code: &str) -> Vec<(String, String)> {
    vec![(osc_contract::CONTROL_GUARD.into(), code.into())]
}

/// Through the real listener: the pair published with the profiles lets a
/// bundle through whole, and once either half has moved none of it is
/// applied and its sender is told, once.
#[test]
fn a_guarded_bundle_is_applied_whole_or_not_at_all() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    let (sender, port) = listening_sender(&control);
    let client = client(port);
    let applied = || control.live.read().room_ratio_rear;
    let stale = refused(osc_contract::CONTROL_ERROR_STALE_DESTINATION);
    let invalid = refused(osc_contract::CONTROL_ERROR_INVALID_ARGUMENTS);

    let (epoch, generation) = client.shown();
    client.send(&encoded(&bare(osc_contract::HEARTBEAT)));
    let acknowledged = client
        .dispatched()
        .iter()
        .find(|m| m.addr == osc_contract::HEARTBEAT_UNKNOWN)
        .map(|m| m.args[0].clone());
    assert_eq!(acknowledged, Some(OscType::Int(epoch)), "one epoch");

    client.send(&bundle(vec![
        guard(epoch, generation),
        rear(2.5),
        rear(3.0),
    ]));
    assert_eq!(client.refusals(), []);
    assert_eq!(applied(), 3.0);

    control.set_profiles_info(control.profiles_info());
    client.send(&bundle(vec![
        guard(epoch, generation),
        rear(4.0),
        rear(5.0),
    ]));
    assert_eq!(client.refusals(), stale);
    let (epoch, generation) = client.shown();
    client.send(&bundle(vec![guard(epoch ^ 1, generation), rear(4.0)]));
    assert_eq!(client.refusals(), stale);
    client.send(&bundle(vec![rear(4.0), guard(epoch, generation)]));
    assert_eq!(client.refusals(), invalid);
    client.send(&encoded(&guard(epoch, generation)));
    assert_eq!(client.refusals(), invalid);
    assert_eq!(applied(), 3.0);

    // One control refused on its own: told as ever, the others applied.
    client.send(&bundle(vec![
        guard(epoch, generation),
        rear(6.0),
        bare(osc_contract::CONTROL_GAIN),
        rear(7.0),
    ]));
    assert_eq!(
        client.refusals(),
        [(
            osc_contract::CONTROL_GAIN.to_string(),
            osc_contract::CONTROL_ERROR_INVALID_ARGUMENTS.to_string()
        )]
    );
    assert_eq!(applied(), 7.0);
    drop(sender);
}

/// A bundle in the dispatcher's hands when its engine is asked to give the
/// port up is applied whole and handed over whole, by the listener itself:
/// there is no window where it is accepted and then lost.
#[test]
fn a_bundle_applied_as_the_engine_stands_by_is_in_its_handoff() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = renderer::test_support::TempDir::new("orender-guard-handoff");
    let path = dir.join("config.yaml");
    renderer::config::Config::default().save(&path).unwrap();
    let control: Arc<RendererControl> = fixture_control();
    control.set_config_path(path.clone());
    let (mut sender, port) = listening_sender(&control);
    let client = client(port);
    let (epoch, generation) = client.shown();

    let (reached, at_control) = std::sync::mpsc::channel();
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let hold = BetweenControls::run(move |_| {
        reached.send(()).ok();
        wait.recv_timeout(Duration::from_secs(10)).ok();
    });
    client.send(&bundle(vec![
        guard(epoch, generation),
        rear(2.5),
        rear(3.0),
    ]));
    at_control
        .recv_timeout(Duration::from_secs(10))
        .expect("the first control is reached");
    std::thread::scope(|scope| {
        scope.spawn(|| sender.enter_standby());
        // The standby is waiting on the listener, or about to.
        std::thread::sleep(Duration::from_millis(50));
        drop(go);
    });
    drop(hold);

    let sidecar = renderer::config::live_sidecar_path(&path);
    let handed_over = renderer::config::Config::load(&sidecar).expect("a handoff");
    assert_eq!(
        handed_over.render.and_then(|render| render.room_ratio_rear),
        Some(3.0)
    );
    drop(sender);
}

/// While a restart that discards the live state is pending, a bundle is
/// refused though its guard is the published pair; one before a restart that
/// hands the live state over is applied.
#[test]
fn a_bundle_a_restart_would_discard_is_refused() {
    struct Cleared;
    impl Drop for Cleared {
        fn drop(&mut self) {
            sys::ShutdownHandle::clear_restart_from_config();
        }
    }
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    let (sender, port) = listening_sender(&control);
    let client = client(port);
    let (epoch, generation) = client.shown();
    let edit = |value: f32| bundle(vec![guard(epoch, generation), rear(value)]);
    let applied = || control.live.read().room_ratio_rear;
    let before = applied();

    let cleared = Cleared;
    sys::shutdown::request_restart_from_config();
    assert_eq!(client.shown(), (epoch, generation), "still published");
    client.send(&edit(before + 1.0));
    assert_eq!(
        client.refusals(),
        refused(osc_contract::CONTROL_ERROR_STALE_DESTINATION)
    );
    assert_eq!(applied(), before);
    sys::shutdown::request_restart_keeping_live();
    client.send(&edit(before + 2.0));
    assert_eq!(client.refusals(), []);
    assert_eq!(applied(), before + 2.0);
    drop(cleared);
    drop(sender);
}
