//! The stream transport from Studio's side (#680, step 2), against a fake
//! engine: a UDP socket and, when the test wants one, a TCP listener on the
//! same port number.

use super::issued::Issued;
use super::issued_tests::PATIENCE;
use super::listener_tests::{until_shown, watching};
use super::*;
use crate::osc_contract::stream::{MAX_PACKET, frame, read_frame};
use std::net::{TcpListener, TcpStream};

struct FakeEngine {
    udp: UdpSocket,
    tcp: Option<TcpListener>,
    /// Without `stream`: the TCP side of the port, held and not
    /// listening, so a stream attempt is refused.
    _reserved: Option<socket2::Socket>,
}

impl FakeEngine {
    /// A UDP socket and, with `stream`, a TCP listener on its port number.
    fn new(stream: bool) -> Self {
        let (udp, held) = super::test_ports::datagram_renderer();
        udp.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let (tcp, reserved) = if stream {
            held.listen(128).unwrap();
            (Some(held.into()), None)
        } else {
            (None, Some(held))
        };
        Self {
            udp,
            tcp,
            _reserved: reserved,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.udp.local_addr().unwrap()
    }

    fn accept(&self, within: Duration) -> Option<TcpStream> {
        let tcp = self.tcp.as_ref()?;
        tcp.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if let Ok((stream, _)) = tcp.accept() {
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                return Some(stream);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    /// The address of the next datagram that arrives within `within`.
    fn datagram(&self, within: Duration) -> Option<String> {
        let deadline = Instant::now() + within;
        let mut buf = [0u8; 4096];
        while Instant::now() < deadline {
            if let Ok((n, _)) = self.udp.recv_from(&mut buf) {
                if let Ok((_, OscPacket::Message(m))) = decoder::decode_udp(&buf[..n]) {
                    return Some(m.addr);
                }
            }
        }
        None
    }
}

fn read_message(stream: &mut TcpStream) -> Option<OscMessage> {
    let packet = read_frame(stream, MAX_PACKET).ok()??;
    match decoder::decode_udp(&packet).ok()?.1 {
        OscPacket::Message(m) => Some(m),
        OscPacket::Bundle(_) => None,
    }
}

fn send_message(stream: &mut TcpStream, addr: &str, args: Vec<OscType>) {
    let bytes = encoder::encode(&OscPacket::Message(OscMessage {
        addr: addr.into(),
        args,
    }))
    .unwrap();
    stream.write_all(&frame(&bytes).unwrap()).unwrap();
}

fn start(engine: &FakeEngine) -> (Arc<OscStats>, ControlTx, Worker) {
    let (stats, tx, worker, _) = start_with_model(engine);
    (stats, tx, worker)
}

fn start_with_model(engine: &FakeEngine) -> (Arc<OscStats>, ControlTx, Worker, SharedLive) {
    let live = model();
    let (stats, tx, worker) = start_showing(engine, &live, Arc::new(|| {}));
    (stats, tx, worker, live)
}

fn model() -> SharedLive {
    Arc::new(Mutex::new(Live::new(
        crate::model::app_state::AppState::new(Vec::new()),
    )))
}

fn start_showing(
    engine: &FakeEngine,
    live: &SharedLive,
    waker: Waker,
) -> (Arc<OscStats>, ControlTx, Worker) {
    let stats = OscStats::new();
    let (_, tx, worker) = spawn_listener(
        live.clone(),
        waker,
        stats.clone(),
        ListenerConfig {
            listen_port: 0,
            register: Some(engine.addr()),
            metering: false,
            playout_sync: false,
        },
    )
    .unwrap();
    (stats, tx, worker)
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

use std::io::{Read, Write};

/// An engine on this machine that serves the stream gets the
/// registration, the heartbeat and the controls over TCP, and nothing
/// over UDP; its heartbeat ack marks the client connected at once.
#[test]
fn a_local_engine_with_a_stream_is_reached_over_tcp() {
    let engine = FakeEngine::new(true);
    let (stats, tx, mut worker) = start(&engine);
    let mut stream = engine
        .accept(Duration::from_secs(5))
        .expect("Studio connects over TCP");
    let first: Vec<_> = (0..3)
        .map(|_| read_message(&mut stream).expect("a framed message").addr)
        .collect();
    assert_eq!(
        first,
        [
            crate::osc_contract::REGISTER,
            crate::osc_contract::CONTROL_METERING,
            crate::osc_contract::HEARTBEAT,
        ]
    );
    send_message(
        &mut stream,
        crate::osc_contract::HEARTBEAT_ACK,
        vec![OscType::Int(7), OscType::Int(0)],
    );
    wait_for("the ack over TCP registers the client", || {
        stats.registered.load(Ordering::Relaxed)
    });

    tx.send(Control::Send {
        address: "/test/over-the-stream".into(),
        args: vec![],
    })
    .unwrap();
    let mut seen = false;
    for _ in 0..16 {
        match read_message(&mut stream) {
            Some(m) if m.addr == "/test/over-the-stream" => {
                seen = true;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(seen, "controls go over the stream");
    assert_eq!(
        engine.datagram(Duration::from_millis(300)),
        None,
        "nothing by UDP"
    );
    worker.shutdown();
}

/// A link the engine reads slowly, with the control channel kept full
/// (an upload): the listener still takes its turns at what it receives,
/// rather than sending until the channel is empty (it never is), which
/// left the engine's acknowledgements unread until its heartbeat timed
/// out (review remark 60).
#[test]
fn a_slow_link_with_a_full_channel_still_hears_the_engine() {
    let engine = FakeEngine::new(true);
    let (stats, tx, mut worker) = start(&engine);
    let mut stream = engine.accept(Duration::from_secs(5)).unwrap();
    for _ in 0..3 {
        read_message(&mut stream).expect("the session opens");
    }
    send_message(
        &mut stream,
        crate::osc_contract::HEARTBEAT_ACK,
        vec![OscType::Int(7), OscType::Int(0)],
    );
    wait_for("registered", || stats.registered.load(Ordering::Relaxed));

    // More than the socket buffers hold, all queued at once.
    const MESSAGES: usize = 400;
    const CHATTER: usize = 50;
    let blob = vec![0u8; 128 * 1024];
    for _ in 0..MESSAGES {
        tx.send(Control::Send {
            address: "/test/bulk".into(),
            args: vec![OscType::Blob(blob.clone())],
        })
        .unwrap();
    }
    // The engine reads slowly, and says something early on.
    let mut writer = stream.try_clone().unwrap();
    let heard_before = stats.packets.load(Ordering::Relaxed);
    let mut read = 0;
    let mut heard_at = None;
    while read < MESSAGES {
        let Some(message) = read_message(&mut stream) else {
            break;
        };
        if message.addr != "/test/bulk" {
            continue;
        }
        read += 1;
        // A burst of state, then the acknowledgement behind it: all of
        // it is taken while the transfer goes on, not one per turn.
        if read == 8 {
            for _ in 0..CHATTER {
                send_message(&mut writer, "/test/chatter", vec![]);
            }
            send_message(
                &mut writer,
                crate::osc_contract::HEARTBEAT_ACK,
                vec![OscType::Int(8), OscType::Int(0)],
            );
        }
        if heard_at.is_none()
            && stats.packets.load(Ordering::Relaxed) > heard_before + CHATTER as u64
        {
            heard_at = Some(read);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(read, MESSAGES, "everything is sent");
    let heard_at = heard_at.expect("the engine is heard during the transfer");
    assert!(
        heard_at < MESSAGES / 2,
        "heard after {heard_at} of {MESSAGES} messages"
    );
    worker.shutdown();
}

/// Closing while a slowed link still has messages queued: they all go
/// before the link is closed, the last one (a stop of the test signal)
/// included, as before the turns were bounded (review remark 62).
#[test]
fn closing_sends_what_is_still_queued() {
    let engine = FakeEngine::new(true);
    let (stats, tx, mut worker) = start(&engine);
    let mut stream = engine.accept(Duration::from_secs(5)).unwrap();
    for _ in 0..3 {
        read_message(&mut stream).expect("the session opens");
    }
    send_message(
        &mut stream,
        crate::osc_contract::HEARTBEAT_ACK,
        vec![OscType::Int(7), OscType::Int(0)],
    );
    wait_for("registered", || stats.registered.load(Ordering::Relaxed));

    const MESSAGES: usize = 200;
    let blob = vec![0u8; 128 * 1024];
    for _ in 0..MESSAGES {
        tx.send(Control::Send {
            address: "/test/bulk".into(),
            args: vec![OscType::Blob(blob.clone())],
        })
        .unwrap();
    }
    tx.send(Control::Send {
        address: "/test/last".into(),
        args: vec![],
    })
    .unwrap();
    // The engine reads nothing for a while: the listener's turns end
    // with messages left, then it is told to close.
    std::thread::sleep(Duration::from_millis(300));
    let closing = std::thread::spawn(move || worker.shutdown());
    let mut bulk = 0;
    let mut last = false;
    while let Some(message) = read_message(&mut stream) {
        match message.addr.as_str() {
            "/test/bulk" => bulk += 1,
            "/test/last" => {
                last = true;
                break;
            }
            _ => {}
        }
    }
    closing.join().unwrap();
    assert_eq!(bulk, MESSAGES, "what came before");
    assert!(last, "the last message goes before the link is closed");
}

/// No stream at the engine's port: datagrams, as before revision 2.
#[test]
fn an_engine_without_a_stream_is_reached_by_datagrams() {
    let engine = FakeEngine::new(false);
    let (_stats, _tx, mut worker) = start(&engine);
    assert_eq!(
        engine.datagram(Duration::from_secs(2)).as_deref(),
        Some(crate::osc_contract::REGISTER)
    );
    worker.shutdown();
}

/// The engine closes the stream (a restart, a handoff): the client is no
/// longer connected, and it connects again.
#[test]
fn a_closed_stream_is_opened_again() {
    let engine = FakeEngine::new(true);
    let (stats, _tx, mut worker) = start(&engine);
    let mut stream = engine.accept(Duration::from_secs(5)).unwrap();
    let _ = read_message(&mut stream);
    send_message(
        &mut stream,
        crate::osc_contract::HEARTBEAT_ACK,
        vec![OscType::Int(7), OscType::Int(0)],
    );
    wait_for("registered", || stats.registered.load(Ordering::Relaxed));
    drop(stream);
    wait_for("the close is noticed", || {
        !stats.registered.load(Ordering::Relaxed)
    });
    let mut again = engine
        .accept(Duration::from_secs(5))
        .expect("Studio connects again");
    assert_eq!(
        read_message(&mut again).map(|m| m.addr).as_deref(),
        Some(crate::osc_contract::REGISTER)
    );
    worker.shutdown();
}

/// Pointed at another engine, Studio leaves the stream it is on and opens that
/// one's at once, whatever became of the stream before.
#[test]
fn a_reconnection_goes_to_the_next_engines_stream() {
    let (one, other) = (FakeEngine::new(true), FakeEngine::new(true));
    let (stats, tx, mut worker) = start(&one);
    // Closed before it said a thing: datagrams only there, for a while.
    drop(one.accept(PATIENCE).unwrap());
    let register = Some(crate::osc_contract::REGISTER);
    assert_eq!(one.datagram(PATIENCE).as_deref(), register);
    let mut left: Option<TcpStream> = None;
    for (request, engine) in (1..).zip([&other, &one, &other]) {
        let target = engine.addr();
        tx.send(Control::Reconnect { target, request }).unwrap();
        let mut stream = engine.accept(PATIENCE).expect("its stream");
        let first = read_message(&mut stream).map(|m| m.addr);
        assert_eq!(first.as_deref(), register);
        assert_eq!(*stats.target.lock().unwrap(), Some(target));
        if let Some(mut left) = left.replace(stream) {
            let deadline = Instant::now() + PATIENCE;
            while let Ok(Some(_)) = read_frame(&mut left, MAX_PACKET) {
                assert!(Instant::now() < deadline, "still used");
            }
            assert_eq!(left.read(&mut [0]).unwrap(), 0, "closed");
        }
    }
    worker.shutdown();
}

/// Told to forget its pairing with the engine, or left by it, Studio shows at
/// once that it no longer knows what answers next; told to forget, it opens
/// another stream at once, whatever became of the one before.
#[test]
fn an_engine_forgotten_or_gone_is_not_known_any_more() {
    let engine = FakeEngine::new(true);
    let live = model();
    let (waker, frames) = watching(&live, |live| live.said.issued());
    let (_stats, tx, mut worker) = start_showing(&engine, &live, waker);
    // Closed before it said a thing: datagrams only there, for a while.
    drop(engine.accept(PATIENCE).unwrap());
    let register = Some(crate::osc_contract::REGISTER);
    assert_eq!(engine.datagram(PATIENCE).as_deref(), register);
    let forget = || {
        let release = Vec::new();
        tx.send(Control::Forgotten { release }).unwrap();
        engine.accept(PATIENCE).expect("another stream, at once")
    };
    let known = |stream: &mut TcpStream| {
        let complete = crate::osc_contract::STATE_SNAPSHOT_COMPLETE;
        send_message(stream, complete, vec![OscType::Int(1)]);
        until_shown(&frames, Issued::Plain);
    };
    let mut first = forget();
    known(&mut first);
    let mut second = forget();
    until_shown(&frames, Issued::Unknown);
    known(&mut second);
    drop(second);
    until_shown(&frames, Issued::Unknown);
    worker.shutdown();
}

/// Something that is not an engine owns the port number over TCP: it
/// accepts and never speaks OSC. Studio gives up on it and registers by
/// datagrams.
#[test]
fn a_silent_stream_is_left_for_datagrams() {
    let engine = FakeEngine::new(true);
    let (_stats, _tx, mut worker) = start(&engine);
    let _held = engine.accept(Duration::from_secs(5)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut registered_by_udp = false;
    while !registered_by_udp && Instant::now() < deadline {
        registered_by_udp = engine.datagram(Duration::from_millis(200)).as_deref()
            == Some(crate::osc_contract::REGISTER);
    }
    assert!(registered_by_udp, "datagrams once the stream proved silent");
    worker.shutdown();
}

/// A session that was fully up over TCP (snapshot complete) loses its
/// stream and carries on over datagrams, answered there: nothing about
/// that session asks to register again, yet the stream is tried again
/// and taken back.
#[test]
fn an_initialized_session_goes_back_to_the_stream() {
    let engine = FakeEngine::new(true);
    let (stats, _tx, mut worker, live) = start_with_model(&engine);
    let mut stream = engine.accept(Duration::from_secs(5)).unwrap();
    let _ = read_message(&mut stream);
    send_message(
        &mut stream,
        crate::osc_contract::HEARTBEAT_ACK,
        vec![OscType::Int(7), OscType::Int(0)],
    );
    send_message(
        &mut stream,
        crate::osc_contract::STATE_SNAPSHOT_COMPLETE,
        vec![],
    );
    wait_for("registered with the snapshot", || {
        stats.registered.load(Ordering::Relaxed) && live.lock().unwrap().app.osc_snapshot_ready
    });
    drop(stream);

    // The engine answers by datagrams from now on: every heartbeat or
    // registration gets an ack and the snapshot's end, so the datagram
    // session is healthy.
    let udp = engine.udp.try_clone().unwrap();
    let answering = Arc::new(AtomicBool::new(true));
    let answer = {
        let answering = answering.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let reply = |addr: &str, args: Vec<OscType>| {
                encoder::encode(&OscPacket::Message(OscMessage {
                    addr: addr.into(),
                    args,
                }))
                .unwrap()
            };
            while answering.load(Ordering::Relaxed) {
                if let Ok((_, from)) = udp.recv_from(&mut buf) {
                    let ack = reply(
                        crate::osc_contract::HEARTBEAT_ACK,
                        vec![OscType::Int(7), OscType::Int(0)],
                    );
                    let done = reply(crate::osc_contract::STATE_SNAPSHOT_COMPLETE, vec![]);
                    let _ = udp.send_to(&ack, from);
                    let _ = udp.send_to(&done, from);
                }
            }
        })
    };
    let again = engine.accept(Duration::from_secs(8));
    answering.store(false, Ordering::Relaxed);
    answer.join().unwrap();
    assert!(again.is_some(), "the stream is taken back");
    worker.shutdown();
}
