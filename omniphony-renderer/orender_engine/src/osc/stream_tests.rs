//! The stream transport end to end (#680): a real listener, a real loopback
//! TCP connection, OSC 1.0 stream framing.

use std::io::Write;
use std::net::TcpStream;
use std::time::{Duration, Instant};

use renderer::test_support::fixture_control;
use rosc::{OscMessage, OscPacket, OscType};
use runtime_control::osc_contract;

use super::test_support::{SERIAL, free_port, listening_sender, listening_sender_on};
use runtime_control::osc_contract::stream::{MAX_PACKET, read_frame};

struct Client {
    stream: TcpStream,
}

impl Client {
    fn connect(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).expect("the stream transport listens");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        Self { stream }
    }

    fn send(&mut self, addr: &str, args: Vec<OscType>) {
        let bytes = rosc::encoder::encode(&OscPacket::Message(OscMessage {
            addr: addr.to_string(),
            args,
        }))
        .unwrap();
        let frame = runtime_control::osc_contract::stream::frame(&bytes).unwrap();
        self.stream.write_all(&frame).unwrap();
    }

    /// Every message received, in order, until `last` arrives (included), or
    /// `None` if the connection ends or stays silent for the read timeout (a
    /// long one: a timeout inside a frame would lose the stream's framing).
    fn until(&mut self, last: &str) -> Option<Vec<OscMessage>> {
        let mut messages = Vec::new();
        loop {
            let packet = match read_frame(&mut self.stream, MAX_PACKET) {
                Ok(Some(packet)) => packet,
                Ok(None) => return None,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return None;
                }
                Err(_) => return None,
            };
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
}

fn flatten(packet: OscPacket, out: &mut impl FnMut(OscMessage)) {
    match packet {
        OscPacket::Message(msg) => out(msg),
        OscPacket::Bundle(bundle) => {
            for packet in bundle.content {
                flatten(packet, out);
            }
        }
    }
}

fn position(messages: &[OscMessage], addr: &str) -> Option<usize> {
    messages.iter().position(|m| m.addr == addr)
}

/// A port number whose TCP side is held by `holder` while its UDP side was
/// free a moment ago: what `free_port` hands out when a loopback connection
/// elsewhere uses that number as its ephemeral end.
fn port_taken_on_tcp_only() -> (std::net::TcpListener, u16) {
    for _ in 0..64 {
        let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = holder.local_addr().unwrap().port();
        if std::net::UdpSocket::bind(("0.0.0.0", port)).is_ok() {
            return (holder, port);
        }
    }
    panic!("no TCP port whose UDP twin is free");
}

/// With its TCP port held elsewhere the listener still binds the datagram
/// port and runs, but says that it has no stream transport.
#[test]
fn a_listener_whose_stream_port_is_taken_reports_datagrams_only() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    let mut sender = super::test_support::test_sender();
    sender.attach_renderer_control(std::sync::Arc::clone(&control));
    // The UDP side can be taken between the probe and the bind: try again.
    for _ in 0..8 {
        let (holder, port) = port_taken_on_tcp_only();
        sender.start_listener(port, false).unwrap();
        if !sender.is_listening() {
            continue;
        }
        assert!(
            !sender.is_stream_listening(),
            "the stream port {port} is held by another socket"
        );
        drop(holder);
        // A restart on a port free on both transports brings the stream
        // back. `free_port` only knows the UDP side is free: a candidate
        // whose TCP twin is held elsewhere (by any test) is another try,
        // not a failure, but one of them must recover.
        let recovered = std::iter::repeat_with(free_port).take(8).any(|free| {
            sender.start_listener(free, false).unwrap();
            sender.is_listening() && sender.is_stream_listening()
        });
        assert!(
            recovered,
            "a restart on a free port brings the stream transport back"
        );
        drop(sender);
        return;
    }
    panic!("the datagram port was never free");
}

/// The test helper never hands out a datagram-only listener: a stream client
/// can always connect to the port it returns (the 2026-12-04 CI flake).
#[test]
fn the_test_helper_skips_a_port_whose_stream_side_is_taken() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    let (_holder, taken) = port_taken_on_tcp_only();
    let (sender, port) = listening_sender_on(
        &control,
        std::iter::once(taken).chain(std::iter::repeat_with(free_port).take(8)),
    );
    assert_ne!(port, taken, "the datagram-only port is skipped");
    assert!(sender.is_stream_listening());
    let mut client = Client::connect(port);
    client.send(osc_contract::SYNC, vec![]);
    assert!(client.until(osc_contract::SYNC_ACK).is_some());
    drop(sender);
}

/// A stream client registers like a datagram client and gets the snapshot,
/// in one part.
#[test]
fn a_stream_client_registers_and_gets_the_whole_snapshot_in_one_part() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    let (sender, port) = listening_sender(&control);
    let mut client = Client::connect(port);

    client.send(osc_contract::REGISTER, vec![OscType::Int(1)]);
    let messages = client
        .until(osc_contract::STATE_SNAPSHOT_COMPLETE)
        .expect("the snapshot reaches a stream client");
    let parts: Vec<_> = messages
        .iter()
        .filter(|m| m.addr == osc_contract::STATE_GENERATION)
        .map(|m| m.args.clone())
        .collect();
    assert_eq!(parts.len(), 1, "one snapshot part on a stream: {parts:?}");
    assert!(
        matches!(
            parts[0][..],
            [_, OscType::Int(1), OscType::Int(0), OscType::Int(1)]
        ),
        "full, part 0 of 1: {:?}",
        parts[0]
    );
    assert!(position(&messages, osc_contract::STATE_CAPABILITIES).is_some());
    drop(sender);
}

/// `/omniphony/sync` is a barrier: the refusals of the controls sent before
/// it, and the state a control changed, arrive before its ack, in order.
#[test]
fn the_sync_ack_follows_the_answers_to_every_earlier_control() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    let (sender, port) = listening_sender(&control);
    let mut client = Client::connect(port);
    client.send(osc_contract::REGISTER, vec![]);
    client.until(osc_contract::STATE_SNAPSHOT_COMPLETE).unwrap();

    client.send(osc_contract::CONTROL_UNKNOWN, vec![]);
    client.send(
        osc_contract::CONTROL_OVERLAY_ENABLED,
        vec![OscType::String("yes".into())],
    );
    client.send(osc_contract::CONTROL_GAIN, vec![OscType::Float(0.5)]);
    client.send(osc_contract::SYNC, vec![OscType::Int(7)]);
    let messages = client
        .until(osc_contract::SYNC_ACK)
        .expect("the sync is acked");

    let errors: Vec<_> = messages
        .iter()
        .filter(|m| m.addr == osc_contract::STATE_CONTROL_ERROR)
        .map(|m| m.args.get(1).cloned())
        .collect();
    assert_eq!(
        errors,
        [
            Some(OscType::String(
                osc_contract::CONTROL_ERROR_UNKNOWN_ADDRESS.into()
            )),
            Some(OscType::String(
                osc_contract::CONTROL_ERROR_INVALID_ARGUMENTS.into()
            )),
        ],
        "both refusals, in order, before the ack"
    );
    // The gain is this engine's own (the overlay, process-wide, may already
    // hold whatever a parallel test set): applying it marks the config
    // unsaved and republishes the live state, both before the ack.
    assert!(
        position(&messages, osc_contract::STATE_CONFIG_SAVED).is_some_and(|saved| {
            messages[saved].args == [OscType::Int(0)]
                && messages[saved..]
                    .iter()
                    .any(|m| m.addr == osc_contract::STATE_SNAPSHOT_COMPLETE)
        }),
        "the applied control's state is published before the ack"
    );
    assert_eq!(
        messages.last().map(|m| m.args.clone()),
        Some(vec![OscType::Int(7)]),
        "the ack echoes the sync's arguments"
    );
    drop(sender);
}

/// A capture refused for want of a tracker sample is an error to its sender,
/// ahead of the sync ack.
#[test]
fn a_refused_head_capture_is_answered_before_the_sync_ack() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    control.live.write().binaural.tracking.source = renderer::binaural::HeadTrackingSource::Sony;
    let (sender, port) = listening_sender(&control);
    let mut client = Client::connect(port);
    client.send(osc_contract::REGISTER, vec![]);
    client.until(osc_contract::STATE_SNAPSHOT_COMPLETE).unwrap();

    client.send(osc_contract::CONTROL_HEAD_RECENTER, vec![]);
    let front = vec![OscType::String("front".into())];
    client.send(osc_contract::CONTROL_HEAD_CALIBRATE, front);
    client.send(osc_contract::SYNC, vec![]);
    let messages = client
        .until(osc_contract::SYNC_ACK)
        .expect("the sync is acked");
    let refused: Vec<_> = messages
        .iter()
        .filter(|m| m.addr == osc_contract::STATE_CONTROL_ERROR)
        .map(|m| m.args[..2].to_vec())
        .collect();
    let invalid = |addr: &str| {
        let code = osc_contract::CONTROL_ERROR_INVALID_ARGUMENTS;
        vec![OscType::String(addr.into()), OscType::String(code.into())]
    };
    assert_eq!(
        refused,
        [
            invalid(osc_contract::CONTROL_HEAD_RECENTER),
            invalid(osc_contract::CONTROL_HEAD_CALIBRATE),
        ]
    );
    drop(sender);
}

fn is_recomputing(msg: &OscMessage, value: i32) -> bool {
    msg.addr == osc_contract::STATE_SPEAKERS_RECOMPUTING && msg.args == [OscType::Int(value)]
}

/// Read until the build that `seen` started has ended (`recomputing = 0`),
/// counting what `seen` already holds: the end may come before the ack.
fn wait_for_recompute_end(client: &mut Client, seen: &[OscMessage]) -> bool {
    let started = seen.iter().rposition(|m| is_recomputing(m, 1));
    if started.is_some_and(|at| seen[at..].iter().any(|m| is_recomputing(m, 0))) {
        return true;
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        match client.until(osc_contract::STATE_SPEAKERS_RECOMPUTING) {
            Some(messages) if messages.iter().any(|m| is_recomputing(m, 0)) => return true,
            Some(_) => {}
            None => return false,
        }
    }
    false
}

fn change_room(client: &mut Client) {
    client.send(
        osc_contract::CONTROL_ROOM_RATIO,
        vec![
            OscType::Float(1.5),
            OscType::Float(2.0),
            OscType::Float(1.0),
        ],
    );
}

/// A control that starts a recompute is acked once it is dispatched, not
/// once the build is done: with the worker held, the ack arrives after the
/// build's start and before its end.
#[test]
fn the_sync_ack_does_not_wait_for_a_recompute() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    let (sender, port) = listening_sender(&control);
    let mut client = Client::connect(port);
    client.send(osc_contract::REGISTER, vec![]);
    client.until(osc_contract::STATE_SNAPSHOT_COMPLETE).unwrap();

    let held = super::recompute::hold::hold(&control);
    change_room(&mut client);
    client.send(osc_contract::SYNC, vec![OscType::Int(1)]);
    let before = client
        .until(osc_contract::SYNC_ACK)
        .expect("the sync is acked");
    assert!(
        before.iter().any(|m| is_recomputing(m, 1)),
        "the build's start is sent before the ack"
    );
    assert!(
        !before.iter().any(|m| is_recomputing(m, 0)),
        "the build is still held: its end cannot be before the ack"
    );
    drop(held);
    assert!(
        wait_for_recompute_end(&mut client, &[]),
        "the build's end follows"
    );
    drop(sender);
}

/// The other order is just as valid: a build that ends before the sync is
/// dispatched has its end before the ack, and the ack says nothing more about
/// it. Seeing the end before sending the sync makes that schedule certain.
#[test]
fn a_recompute_that_ends_first_is_reported_before_the_ack() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    let (sender, port) = listening_sender(&control);
    let mut client = Client::connect(port);
    client.send(osc_contract::REGISTER, vec![]);
    client.until(osc_contract::STATE_SNAPSHOT_COMPLETE).unwrap();

    change_room(&mut client);
    assert!(wait_for_recompute_end(&mut client, &[]), "the build ends");
    client.send(osc_contract::SYNC, vec![OscType::Int(2)]);
    let after = client
        .until(osc_contract::SYNC_ACK)
        .expect("the sync is acked");
    assert!(
        !after.iter().any(|m| is_recomputing(m, 1)),
        "no build is left to start after the ack: {:?}",
        after.iter().map(|m| &m.addr).collect::<Vec<_>>()
    );
    drop(sender);
}

/// Closing the connection unregisters the client, and the listener keeps
/// serving the next one.
#[test]
fn a_closed_connection_is_forgotten_and_the_next_one_served() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    let (sender, port) = listening_sender(&control);
    {
        let mut client = Client::connect(port);
        client.send(osc_contract::REGISTER, vec![]);
        client.until(osc_contract::STATE_SNAPSHOT_COMPLETE).unwrap();
    }
    let mut client = Client::connect(port);
    client.send(osc_contract::SYNC, vec![]);
    assert!(client.until(osc_contract::SYNC_ACK).is_some());
    drop(sender);
}

/// Dropping the sender (a standby, a shutdown) ends the connections, so the
/// clients reconnect to whoever takes the port.
#[test]
fn stopping_the_listener_ends_the_connections() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    let (sender, port) = listening_sender(&control);
    let mut client = Client::connect(port);
    client.send(osc_contract::SYNC, vec![]);
    assert!(client.until(osc_contract::SYNC_ACK).is_some());
    sender
        .listener_stop
        .store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(handle) = sender.listener_thread.lock().unwrap().take() {
        handle.join().unwrap();
    }
    assert!(
        client.until("/never").is_none(),
        "the connection is closed once the listener stops"
    );
    assert!(
        TcpStream::connect(("127.0.0.1", port)).is_err(),
        "and the port is released"
    );
    drop(sender);
}

/// A successor (a track handoff, a standby resuming) polls the datagram port
/// and binds the stream port once, right after it got it: the stream port
/// must already be free by then, while the old listener is still shutting
/// down, not only once it has been joined.
#[test]
fn a_successor_that_gets_the_datagram_port_gets_the_stream_port_too() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for attempt in 0..10 {
        let control = fixture_control();
        let (sender, port) = listening_sender(&control);
        sender
            .listener_stop
            .store(true, std::sync::atomic::Ordering::Relaxed);
        // A datagram wakes the receiver at once, while the acceptor may still
        // be in its poll sleep: the order the releases must not depend on.
        std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .send_to(b"", ("127.0.0.1", port))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let udp = loop {
            match std::net::UdpSocket::bind(("0.0.0.0", port)) {
                Ok(socket) => break socket,
                Err(e) if Instant::now() > deadline => panic!("never released: {e}"),
                Err(_) => std::thread::sleep(Duration::from_millis(1)),
            }
        };
        let tcp = std::net::TcpListener::bind(("127.0.0.1", port));
        assert!(
            tcp.is_ok(),
            "attempt {attempt}: the datagram port was free while the stream port was not"
        );
        drop((udp, tcp));
        if let Some(handle) = sender.listener_thread.lock().unwrap().take() {
            handle.join().unwrap();
        }
        drop(sender);
    }
}

/// A stream client gets the gain table in large chunks (#680, step 3): the
/// meta announces them, they arrive in order without a NACK, and they make
/// up the whole table.
#[test]
fn a_stream_client_gets_the_gain_table_in_large_chunks() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    let (sender, port) = listening_sender(&control);
    let mut client = Client::connect(port);
    client.send(osc_contract::REGISTER, vec![]);
    client.until(osc_contract::STATE_SNAPSHOT_COMPLETE).unwrap();

    client.send(
        osc_contract::CONTROL_DEBUG_SPEAKER_GAINTABLE_SUBSCRIBE,
        vec![OscType::Int(-1), OscType::Int(0)],
    );
    let messages = client
        .until(osc_contract::STATE_DEBUG_SPEAKER_GAINTABLE_META)
        .expect("the table's meta");
    let meta = messages.last().unwrap();
    let OscType::String(json) = &meta.args[0] else {
        panic!("meta: {:?}", meta.args)
    };
    let meta: serde_json::Value = serde_json::from_str(json).unwrap();
    let total = meta["total_len"].as_u64().unwrap() as usize;
    let count = meta["chunk_count"].as_u64().unwrap() as usize;
    assert_eq!(
        meta["chunk_bytes"].as_u64().unwrap() as usize,
        runtime_control::osc::GAINTABLE_STREAM_CHUNK_BYTES
    );
    assert_eq!(
        count,
        total
            .div_ceil(runtime_control::osc::GAINTABLE_STREAM_CHUNK_BYTES)
            .max(1)
    );

    let mut table = Vec::new();
    for index in 0..count {
        let chunk = client
            .until(osc_contract::STATE_DEBUG_SPEAKER_GAINTABLE_CHUNK)
            .expect("every chunk arrives");
        let OscType::Blob(blob) = &chunk.last().unwrap().args[0] else {
            panic!("chunk args")
        };
        assert_eq!(
            u32::from_le_bytes(blob[4..8].try_into().unwrap()),
            index as u32
        );
        table.extend_from_slice(&blob[8..]);
    }
    assert_eq!(table.len(), total, "the chunks make up the table");
    drop(sender);
}

impl Client {
    fn measurement(
        &mut self,
        id: u64,
        command: osc_contract::measurement::Command,
    ) -> osc_contract::measurement::Reply {
        use osc_contract::measurement as protocol;
        let request = protocol::Request {
            version: protocol::VERSION,
            request_id: id,
            command,
        };
        self.send(
            protocol::REQUEST_ADDRESS,
            vec![OscType::String(serde_json::to_string(&request).unwrap())],
        );
        let messages = self
            .until(protocol::REPLY_ADDRESS)
            .expect("measurement response");
        let message = messages.last().unwrap();
        let [OscType::String(json)] = message.args.as_slice() else {
            panic!("JSON response")
        };
        let response: protocol::Response = serde_json::from_str(json).unwrap();
        assert_eq!(response.request_id, id);
        response.reply
    }
}

#[test]
fn measurement_session_over_tcp_blocks_writes_and_releases_on_disconnect() {
    use osc_contract::measurement::{Command, Reply, SignalState, Sweep};
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    let (_sender, port) = listening_sender(&control);
    let mut client = Client::connect(port);
    let Reply::Snapshot { snapshot } = client.measurement(1, Command::Discover {}) else {
        panic!("snapshot")
    };
    let gain = control.live.read().master_gain;
    let Reply::Session { session_id, .. } = client.measurement(
        2,
        Command::Begin {
            expected_revision: snapshot.revision.clone(),
            bypass_output_filters: false,
        },
    ) else {
        panic!("session")
    };
    client.send(
        osc_contract::CONTROL_REALTIME_MASTER_GAIN,
        vec![OscType::Float(0.1)],
    );
    client
        .until(osc_contract::STATE_CONTROL_ERROR)
        .expect("exclusive ownership");
    assert_eq!(control.live.read().master_gain, gain);
    let Reply::Session {
        signal: Some(signal),
        ..
    } = client.measurement(
        3,
        Command::Start {
            bass_managed: false,
            sequence_outputs: Vec::new(),
            reference_output_id: None,
            session_id: session_id.clone(),
            signal_id: 1,
            output_id: snapshot.outputs[0].id.clone(),
            signal: Sweep {
                duration_ms: 100,
                peak_dbfs: -30.0,
                start_hz: 200.0,
                end_hz: 10000.0,
            },
        },
    )
    else {
        panic!("signal")
    };
    assert_eq!(signal.state, SignalState::Queued);
    let Reply::Session {
        signal: Some(signal),
        ..
    } = client.measurement(4, Command::Stop { session_id })
    else {
        panic!("stop")
    };
    assert_eq!(signal.state, SignalState::Cancelled);
    drop(client);
    let deadline = Instant::now() + Duration::from_secs(2);
    while control.measurement.active(Instant::now()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!control.measurement.active(Instant::now()));
    assert!(
        !control
            .config_dirty
            .load(std::sync::atomic::Ordering::Acquire)
    );
}

#[test]
fn registered_clients_are_told_which_output_plays_level_noise() {
    use osc_contract::measurement::{Command, LevelNoise, Reply};
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    let (_sender, port) = listening_sender(&control);
    let noise = |client: &mut Client| -> Vec<OscType> {
        let messages = client
            .until(osc_contract::STATE_MEASUREMENT_NOISE)
            .expect("the noise state");
        messages
            .iter()
            .rfind(|m| m.addr == osc_contract::STATE_MEASUREMENT_NOISE)
            .unwrap()
            .args
            .clone()
    };
    // A client registering learns that no noise plays.
    let mut studio = Client::connect(port);
    studio.send(osc_contract::REGISTER, vec![]);
    assert_eq!(noise(&mut studio), [OscType::Int(-1), OscType::Int(0)]);

    let mut companion = Client::connect(port);
    let Reply::Snapshot { snapshot } = companion.measurement(1, Command::Discover {}) else {
        panic!("snapshot")
    };
    let Reply::Session { session_id, .. } = companion.measurement(
        2,
        Command::Begin {
            expected_revision: snapshot.revision.clone(),
            bypass_output_filters: false,
        },
    ) else {
        panic!("session")
    };
    let output = &snapshot.outputs[1];
    let reply = companion.measurement(
        3,
        Command::StartNoise {
            session_id: session_id.clone(),
            signal_id: 1,
            output_id: output.id.clone(),
            signal: LevelNoise {
                duration_seconds: 60,
                peak_dbfs: -30.0,
                bypass_output_gain: true,
            },
        },
    );
    assert!(matches!(reply, Reply::NoiseSession { .. }), "{reply:?}");
    assert_eq!(
        noise(&mut studio),
        [OscType::Int(output.index as i32), OscType::Int(1)]
    );
    companion.measurement(4, Command::Stop { session_id });
    assert_eq!(noise(&mut studio), [OscType::Int(-1), OscType::Int(0)]);
}

/// Protocol 8 over the real listener: a measured filter of the default
/// 8192 taps goes up in one request, is set on an output, and a registered
/// Studio is told it plays a live (unsaved) filter; a session that holds the
/// filters off is shown too, and released with the connection.
#[test]
fn an_uploaded_filter_and_a_session_bypass_reach_the_studio() {
    use osc_contract::measurement::{
        Command, FilterOrigin, MAX_UPLOAD_CHUNK_TAPS, OutputFilterSetting, Reply, encode_taps,
    };
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    let (_sender, port) = listening_sender(&control);
    let speakers = |client: &mut Client| -> serde_json::Value {
        let messages = client
            .until(osc_contract::STATE_SPEAKERS)
            .expect("the speakers state");
        let message = messages
            .iter()
            .rfind(|m| m.addr == osc_contract::STATE_SPEAKERS)
            .unwrap();
        let [OscType::String(json)] = message.args.as_slice() else {
            panic!("JSON")
        };
        serde_json::from_str(json).unwrap()
    };
    let mut studio = Client::connect(port);
    studio.send(osc_contract::REGISTER, vec![]);
    let initial = speakers(&mut studio);
    assert_eq!(initial["correctionBypassed"], false);

    let mut companion = Client::connect(port);
    let taps: Vec<f32> = (0..MAX_UPLOAD_CHUNK_TAPS)
        .map(|i| (-(i as f32) / 700.0).exp() * if i % 2 == 0 { 0.7 } else { -0.3 })
        .collect();
    let Reply::FilterUpload { upload } = companion.measurement(
        1,
        Command::UploadFilter {
            upload_id: None,
            sample_rate: 48_000,
            total_taps: taps.len() as u32,
            offset: 0,
            taps: encode_taps(&taps),
        },
    ) else {
        panic!("upload")
    };
    assert_eq!(upload.received_taps as usize, taps.len());
    let Reply::Snapshot { snapshot } = companion.measurement(2, Command::Discover {}) else {
        panic!("snapshot")
    };
    let Reply::Snapshot { snapshot } = companion.measurement(
        3,
        Command::SetOutputFilters {
            expected_revision: snapshot.revision,
            outputs: vec![OutputFilterSetting {
                output_id: snapshot.outputs[0].id.clone(),
                filter: Some(upload.upload_id),
            }],
        },
    ) else {
        panic!("set")
    };
    let filter = snapshot.outputs[0].filter.clone().expect("filter");
    assert_eq!(
        (filter.origin, filter.hash),
        (FilterOrigin::Live, upload.hash)
    );
    let state = loop {
        let state = speakers(&mut studio);
        if !state["speakers"][0]["correction"].is_null() {
            break state;
        }
    };
    assert_eq!(state["speakers"][0]["correction"]["origin"], "live");
    assert_eq!(
        state["speakers"][0]["correction"]["sourceTaps"],
        MAX_UPLOAD_CHUNK_TAPS
    );

    let Reply::Session { snapshot, .. } = companion.measurement(
        4,
        Command::Begin {
            expected_revision: snapshot.revision,
            bypass_output_filters: true,
        },
    ) else {
        panic!("session")
    };
    assert!(snapshot.output_filters_bypassed);
    while speakers(&mut studio)["correctionBypassed"] != true {}
    drop(companion);
    while speakers(&mut studio)["correctionBypassed"] != false {}
    assert!(!control.measurement.filters_bypass_requested());
}
