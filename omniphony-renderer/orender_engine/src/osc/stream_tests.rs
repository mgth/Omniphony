//! The stream transport end to end (#680): a real listener, a real loopback
//! TCP connection, OSC 1.0 stream framing.

use std::io::Write;
use std::net::TcpStream;
use std::time::{Duration, Instant};

use renderer::test_support::fixture_control;
use rosc::{OscMessage, OscPacket, OscType};
use runtime_control::osc_contract;

use super::test_support::{
    SERIAL, free_port_on_both, listen_on_both, listening_sender, listening_sender_on,
};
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
            !sender.stream_bound_at_start(),
            "the stream port {port} is held by another socket"
        );
        drop(holder);
        // A restart brings the stream transport back, on the same port once
        // its holder is gone. That port, like the fallbacks, can be taken by
        // another test meanwhile: retry until one is free on both, and fail
        // if none is.
        let restarted = listen_on_both(
            &mut sender,
            std::iter::once(port).chain(std::iter::repeat_with(free_port_on_both).take(32)),
        );
        assert!(
            restarted.is_some(),
            "a restart on a port free on both transports binds them both"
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
        std::iter::once(taken).chain(std::iter::repeat_with(free_port_on_both).take(32)),
    );
    assert_ne!(port, taken, "the datagram-only port is skipped");
    assert!(sender.stream_bound_at_start());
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
/// down, not only once it has been joined. What the listener released, and
/// in which order, is read from its own record (`inbound::releases`), not
/// inferred from binds another test's socket could disturb.
#[test]
fn a_successor_that_gets_the_datagram_port_gets_the_stream_port_too() {
    use super::inbound::releases::{self, Release};
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for attempt in 0..10 {
        let control = fixture_control();
        let (sender, port) = listening_sender(&control);
        // What a listener of another test left under this port number.
        releases::take(port);
        sender
            .listener_stop
            .store(true, std::sync::atomic::Ordering::Relaxed);
        // A datagram wakes the receiver at once, while the acceptor may still
        // be in its poll sleep: the order of the releases must not depend on
        // which thread ends first.
        std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .send_to(b"", ("127.0.0.1", port))
            .unwrap();
        if let Some(handle) = sender.listener_thread.lock().unwrap().take() {
            handle.join().unwrap();
        }
        drop(sender);
        assert_eq!(
            releases::take(port),
            [Release::Stream, Release::Datagram],
            "attempt {attempt}: the stream port must be released first, and the datagram \
             port by the listener itself"
        );
        // No probe of the port itself: another test's socket may be bound to
        // that number by now, and would answer for the listener.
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

// ── The HRTF upload, through the listener ───────────────────────────────────
//
// What only the listener does: take the sender from the packet, answer every
// refusal to it, leave a bundle's content undispatched, and drop a
// connection's transfer when its reader says it closed. No transfer is ever
// completed here (that would write under the user's configuration): what
// became of one is read from the refusal its owner's wrong `end` gets, which
// says how much of it was received.

/// A datagram client: one socket, as the engine sees one. Not connected:
/// the engine answers from its sending socket, another port.
struct Datagrams {
    socket: std::net::UdpSocket,
    port: u16,
}

impl Datagrams {
    fn new(port: u16) -> Self {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        Self { socket, port }
    }

    fn send_packet(&self, packet: &OscPacket) {
        self.socket
            .send_to(
                &rosc::encoder::encode(packet).unwrap(),
                ("127.0.0.1", self.port),
            )
            .unwrap();
    }

    fn send(&self, addr: &str, args: Vec<OscType>) {
        self.send_packet(&OscPacket::Message(OscMessage {
            addr: addr.to_string(),
            args,
        }));
    }

    fn until(&self, last: &str) -> Option<Vec<OscMessage>> {
        let mut messages = Vec::new();
        let mut buf = vec![0u8; 65536];
        loop {
            let len = self.socket.recv(&mut buf).ok()?;
            let (_, packet) = rosc::decoder::decode_udp(&buf[..len]).expect("an OSC packet");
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

fn upload_begin(name: &str, total: i32) -> (&'static str, Vec<OscType>) {
    (
        osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_BEGIN,
        vec![OscType::String(name.into()), OscType::Int(total)],
    )
}

fn upload_chunk(seq: i32, data: &[u8]) -> (&'static str, Vec<OscType>) {
    (
        osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_CHUNK,
        vec![OscType::Int(seq), OscType::Blob(data.to_vec())],
    )
}

fn upload_end(chunks: i32) -> (&'static str, Vec<OscType>) {
    (
        osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_END,
        vec![OscType::Int(chunks)],
    )
}

/// The refusals in `messages`, as (address refused, code, message).
fn refusals(messages: &[OscMessage]) -> Vec<(String, String, String)> {
    let text = |arg: Option<&OscType>| match arg {
        Some(OscType::String(text)) => text.clone(),
        other => panic!("a string, not {other:?}"),
    };
    messages
        .iter()
        .filter(|m| m.addr == osc_contract::STATE_CONTROL_ERROR)
        .map(|m| {
            (
                text(m.args.first()),
                text(m.args.get(1)),
                text(m.args.get(2)),
            )
        })
        .collect()
}

/// What a stream client is refused of `controls`, sent in order.
fn stream_refusals(
    client: &mut Client,
    controls: Vec<(&'static str, Vec<OscType>)>,
) -> Vec<(String, String, String)> {
    for (addr, args) in controls {
        client.send(addr, args);
    }
    client.send(osc_contract::SYNC, vec![]);
    refusals(
        &client
            .until(osc_contract::SYNC_ACK)
            .expect("the sync is acked"),
    )
}

/// What a datagram client is refused of `packets`, sent in order.
fn datagram_refusals(client: &Datagrams, packets: Vec<OscPacket>) -> Vec<(String, String, String)> {
    for packet in &packets {
        client.send_packet(packet);
    }
    client.send(osc_contract::SYNC, vec![]);
    refusals(
        &client
            .until(osc_contract::SYNC_ACK)
            .expect("the sync is acked"),
    )
}

fn message((addr, args): (&'static str, Vec<OscType>)) -> OscPacket {
    OscPacket::Message(OscMessage {
        addr: addr.to_string(),
        args,
    })
}

fn codes(refusals: &[(String, String, String)]) -> Vec<(&str, &str)> {
    refusals
        .iter()
        .map(|(addr, code, _)| (addr.as_str(), code.as_str()))
        .collect()
}

const CHUNK: &str = osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_CHUNK;
const END: &str = osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_END;
const NOT_ALLOWED: &str = osc_contract::CONTROL_ERROR_NOT_ALLOWED;
const INVALID: &str = osc_contract::CONTROL_ERROR_INVALID_ARGUMENTS;

/// The owner's `end` with a count that is not its transfer's: refused, with
/// what the transfer held (it is dropped by it).
fn received_by_the_transfer_of(owner: &mut Client) -> String {
    let refused = stream_refusals(owner, vec![upload_end(99)]);
    assert_eq!(codes(&refused), [(END, INVALID)]);
    refused[0].2.clone()
}

/// A transfer begun on one connection is that connection's: another
/// connection's and a datagram client's chunks and `end`s — the one that
/// gives up included — are each refused to their sender as not allowed, a
/// bundle carrying the same is not dispatched at all, and the transfer holds
/// exactly what its owner sent.
#[test]
fn an_upload_is_its_senders_whoever_else_sends_its_messages() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    let before = control.live.read().binaural.hrir_source.clone();
    let (sender, port) = listening_sender(&control);
    let mut owner = Client::connect(port);
    let mut other = Client::connect(port);
    let datagrams = Datagrams::new(port);

    assert_eq!(
        stream_refusals(
            &mut owner,
            vec![upload_begin("set.sofa", 8), upload_chunk(0, b"0123")]
        ),
        []
    );
    assert_eq!(
        codes(&stream_refusals(
            &mut other,
            vec![upload_chunk(1, b"XXXX"), upload_end(-1), upload_end(2)]
        )),
        [(CHUNK, NOT_ALLOWED), (END, NOT_ALLOWED), (END, NOT_ALLOWED)]
    );
    assert_eq!(
        codes(&datagram_refusals(
            &datagrams,
            vec![
                message(upload_chunk(1, b"XXXX")),
                message(upload_end(-1)),
                // The same in a bundle: its content is not dispatched as
                // controls, so it is neither applied nor refused.
                OscPacket::Bundle(rosc::OscBundle {
                    timetag: rosc::OscTime {
                        seconds: 0,
                        fractional: 1,
                    },
                    content: vec![message(upload_chunk(1, b"XXXX")), message(upload_end(-1))],
                }),
            ]
        )),
        [(CHUNK, NOT_ALLOWED), (END, NOT_ALLOWED)]
    );
    // The owner's own bundle is no way round either: its chunk is not taken.
    owner
        .stream
        .write_all(
            &runtime_control::osc_contract::stream::frame(
                &rosc::encoder::encode(&OscPacket::Bundle(rosc::OscBundle {
                    timetag: rosc::OscTime {
                        seconds: 0,
                        fractional: 1,
                    },
                    content: vec![message(upload_chunk(1, b"4567")), message(upload_end(2))],
                }))
                .unwrap(),
            )
            .unwrap(),
        )
        .unwrap();

    let held = received_by_the_transfer_of(&mut owner);
    assert!(held.contains("4/8 bytes, 1/99 chunks"), "{held}");
    assert_eq!(control.live.read().binaural.hrir_source, before);
    drop(sender);
}

/// A connection that closes mid-upload takes its transfer with it, at once
/// and whatever else the listener is busy with: its reader tells the
/// listener through the queue. Another connection closing takes nothing.
#[test]
fn a_closed_connection_drops_its_upload_and_only_its_own() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    let (sender, port) = listening_sender(&control);
    let mut owner = Client::connect(port);
    let mut watcher = Client::connect(port);

    assert_eq!(
        stream_refusals(
            &mut owner,
            vec![upload_begin("set.sofa", 8), upload_chunk(0, b"0123")]
        ),
        []
    );
    assert_eq!(
        codes(&stream_refusals(
            &mut watcher,
            vec![upload_chunk(1, b"4567")]
        )),
        [(CHUNK, NOT_ALLOWED)],
        "the transfer is open, and the owner's"
    );
    drop(owner);
    // The watcher keeps the listener busy every few milliseconds — it never
    // sees its queue empty for long — until its chunk is refused for want
    // of a transfer rather than for being another's.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let refused = stream_refusals(&mut watcher, vec![upload_chunk(1, b"4567")]);
        if codes(&refused) == [(CHUNK, INVALID)] {
            break;
        }
        assert_eq!(codes(&refused), [(CHUNK, NOT_ALLOWED)]);
        assert!(
            Instant::now() < deadline,
            "the closed connection's transfer is still open"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    // The watcher's own transfer outlives a bystander's connection.
    assert_eq!(
        stream_refusals(
            &mut watcher,
            vec![upload_begin("set.sofa", 8), upload_chunk(0, b"0123")]
        ),
        []
    );
    let mut bystander = Client::connect(port);
    assert_eq!(stream_refusals(&mut bystander, vec![]), []);
    drop(bystander);
    // Its close most likely reaches the listener within this time; that it
    // takes nothing whenever it does is `hrtf_upload`'s test.
    std::thread::sleep(Duration::from_millis(300));
    let held = received_by_the_transfer_of(&mut watcher);
    assert!(held.contains("4/8 bytes"), "{held}");
    drop(sender);
}

/// The listener counts its waits against an upload, before it dispatches
/// what ended them: an upload nothing was accepted of for the idle time is
/// gone when its owner's next chunk comes, other clients' traffic or not.
#[test]
fn the_listener_drops_an_upload_it_waited_the_idle_time_for() {
    use super::hrtf_upload::TEST_IDLE_TIMEOUT_MS;
    use std::sync::atomic::Ordering;
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_IDLE_TIMEOUT_MS.store(0, Ordering::Relaxed);
        }
    }
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = Restore;
    TEST_IDLE_TIMEOUT_MS.store(400, Ordering::Relaxed);
    let control = fixture_control();
    let (sender, port) = listening_sender(&control);
    let mut owner = Client::connect(port);
    let mut other = Client::connect(port);

    assert_eq!(
        stream_refusals(
            &mut owner,
            vec![upload_begin("set.sofa", 8), upload_chunk(0, b"0123")]
        ),
        []
    );
    // Another client's traffic all along, refused each time: no activity
    // of the upload's. The wait that reaches the idle time is counted
    // before the chunk that ends it is dispatched.
    let started = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(20));
        let refused = stream_refusals(&mut other, vec![upload_chunk(1, b"XXXX")]);
        if codes(&refused) == [(CHUNK, INVALID)] {
            break;
        }
        assert_eq!(codes(&refused), [(CHUNK, NOT_ALLOWED)]);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the idle upload is still open"
        );
    }
    assert!(
        started.elapsed() >= Duration::from_millis(300),
        "not before its idle time: {:?}",
        started.elapsed()
    );
    assert_eq!(
        codes(&stream_refusals(
            &mut owner,
            vec![upload_chunk(1, b"4567"), upload_end(2)]
        )),
        [(CHUNK, INVALID), (END, INVALID)],
        "its owner finds no upload, and nothing is selected"
    );
    drop(sender);
}

// ── The upload into a store, through the listener ───────────────────────────
//
// The same rules as the HRTF upload's, over the real listener: the transfer
// is its sender's, and goes with its connection or after the idle time,
// leaving nothing in the store. The stores are a directory of the test's.

const STORE_CHUNK: &str = osc_contract::CONTROL_FILE_UPLOAD_CHUNK;
const STORE_END: &str = osc_contract::CONTROL_FILE_UPLOAD_END;
const WAV: &[u8] = b"RIFF\x04\0\0\0WAVEfmt data";

/// The stores of the listeners started while it lives, removed with it.
struct TestStores(std::path::PathBuf);

impl TestStores {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("stream-store-upload-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        *super::dispatch::TEST_STORES_DIR.lock().unwrap() = Some(dir.clone());
        Self(dir)
    }

    fn filters(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.0.join("filters"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

impl Drop for TestStores {
    fn drop(&mut self) {
        *super::dispatch::TEST_STORES_DIR.lock().unwrap() = None;
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn store_begin(name: &str, total: usize) -> (&'static str, Vec<OscType>) {
    store_begin_in("filters", name, total)
}

fn store_begin_in(store: &str, name: &str, total: usize) -> (&'static str, Vec<OscType>) {
    (
        osc_contract::CONTROL_FILE_UPLOAD_BEGIN,
        vec![
            OscType::String(store.into()),
            OscType::String(name.into()),
            OscType::Int(total as i32),
        ],
    )
}

fn store_chunk(index: i32, data: &[u8]) -> (&'static str, Vec<OscType>) {
    (
        STORE_CHUNK,
        vec![OscType::Int(index), OscType::Blob(data.to_vec())],
    )
}

fn store_end(chunks: i32) -> (&'static str, Vec<OscType>) {
    (STORE_END, vec![OscType::Int(chunks)])
}

/// Another connection's and a datagram client's chunks and `end`s are each
/// refused as not allowed, and the owner's file is stored as it sent it; a
/// connection that closes mid-upload takes its transfer and its staging file
/// with it.
#[test]
fn a_store_upload_is_its_senders_and_goes_with_its_connection() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let stores = TestStores::new("owner");
    let control = fixture_control();
    let (sender, port) = listening_sender(&control);
    let mut owner = Client::connect(port);
    let mut other = Client::connect(port);
    let datagrams = Datagrams::new(port);

    assert_eq!(
        stream_refusals(
            &mut owner,
            vec![
                store_begin("left.wav", WAV.len()),
                store_chunk(0, &WAV[..5])
            ]
        ),
        []
    );
    assert_eq!(
        codes(&stream_refusals(
            &mut other,
            vec![store_chunk(1, b"XXXXXXX"), store_end(-1), store_end(2)]
        )),
        [
            (STORE_CHUNK, NOT_ALLOWED),
            (STORE_END, NOT_ALLOWED),
            (STORE_END, NOT_ALLOWED)
        ]
    );
    assert_eq!(
        codes(&datagram_refusals(
            &datagrams,
            vec![message(store_chunk(1, b"XXXXXXX")), message(store_end(2))]
        )),
        [(STORE_CHUNK, NOT_ALLOWED), (STORE_END, NOT_ALLOWED)]
    );
    assert_eq!(
        stream_refusals(&mut owner, vec![store_chunk(1, &WAV[5..]), store_end(2)]),
        []
    );
    assert_eq!(stores.filters(), ["left.wav"]);
    assert_eq!(
        std::fs::read(stores.0.join("filters/left.wav")).unwrap(),
        WAV
    );

    // Mid-upload, the owner's connection closes: the watcher's chunk is soon
    // refused for want of a transfer, and nothing is left staged.
    assert_eq!(
        stream_refusals(
            &mut owner,
            vec![
                store_begin("right.wav", WAV.len()),
                store_chunk(0, &WAV[..5])
            ]
        ),
        []
    );
    assert_eq!(stores.filters().len(), 2, "staged: {:?}", stores.filters());
    drop(owner);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let refused = stream_refusals(&mut other, vec![store_chunk(1, &WAV[5..])]);
        if codes(&refused) == [(STORE_CHUNK, INVALID)] {
            break;
        }
        assert_eq!(codes(&refused), [(STORE_CHUNK, NOT_ALLOWED)]);
        assert!(
            Instant::now() < deadline,
            "the closed connection's transfer is still open"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(stores.filters(), ["left.wav"]);
    drop(sender);
}

/// The listener counts its waits against a store upload too: one nothing
/// was accepted of for the idle time is gone, its staging file with it.
#[test]
fn the_listener_drops_a_store_upload_it_waited_the_idle_time_for() {
    use super::hrtf_upload::TEST_IDLE_TIMEOUT_MS;
    use std::sync::atomic::Ordering;
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_IDLE_TIMEOUT_MS.store(0, Ordering::Relaxed);
        }
    }
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = Restore;
    let stores = TestStores::new("idle");
    TEST_IDLE_TIMEOUT_MS.store(400, Ordering::Relaxed);
    let control = fixture_control();
    let (sender, port) = listening_sender(&control);
    let mut owner = Client::connect(port);

    assert_eq!(
        stream_refusals(
            &mut owner,
            vec![
                store_begin("left.wav", WAV.len()),
                store_chunk(0, &WAV[..5])
            ]
        ),
        []
    );
    assert_eq!(stores.filters().len(), 1);
    let started = Instant::now();
    while !stores.filters().is_empty() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the idle upload is still staged"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        started.elapsed() >= Duration::from_millis(300),
        "not before its idle time: {:?}",
        started.elapsed()
    );
    assert_eq!(
        codes(&stream_refusals(
            &mut owner,
            vec![store_chunk(1, &WAV[5..]), store_end(2)]
        )),
        [(STORE_CHUNK, INVALID), (STORE_END, INVALID)],
        "its owner finds no upload"
    );
    drop(sender);
}

/// A correction filter in use, replaced in its store under the same name,
/// is read again: the filters come back under a new generation.
#[test]
fn a_filter_replaced_in_its_store_is_reloaded() {
    use renderer::output_correction::{FilterSource, OutputFilters};
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let stores = TestStores::new("reload");
    let control = fixture_control();
    control.live.write().output_filters =
        OutputFilters::new(vec![Some(FilterSource::File("left.wav".into()))]);
    let before = control.live.read().output_filters.generation;
    let (sender, port) = listening_sender(&control);
    let mut owner = Client::connect(port);
    assert_eq!(
        stream_refusals(
            &mut owner,
            vec![
                store_begin("left.wav", WAV.len()),
                store_chunk(0, WAV),
                store_end(1)
            ]
        ),
        []
    );
    assert_eq!(stores.filters(), ["left.wav"]);
    assert_ne!(control.live.read().output_filters.generation, before);

    // Another file's upload leaves them alone.
    let after = control.live.read().output_filters.generation;
    assert_eq!(
        stream_refusals(
            &mut owner,
            vec![
                store_begin("other.wav", WAV.len()),
                store_chunk(0, WAV),
                store_end(1)
            ]
        ),
        []
    );
    assert_eq!(control.live.read().output_filters.generation, after);
    drop(sender);
}

/// A filter in use under a link of the store, whose target is replaced, is
/// read again: the link reads the new content.
#[cfg(unix)]
#[test]
fn a_filter_whose_link_target_is_replaced_is_reloaded() {
    use renderer::output_correction::{FilterSource, OutputFilters};
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let stores = TestStores::new("reload-link");
    let folder = stores.0.join("filters");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("v1.wav"), WAV).unwrap();
    std::os::unix::fs::symlink("v1.wav", folder.join("current.wav")).unwrap();
    let control = fixture_control();
    control.live.write().output_filters =
        OutputFilters::new(vec![Some(FilterSource::File("current.wav".into()))]);
    let before = control.live.read().output_filters.generation;
    let (sender, port) = listening_sender(&control);
    let mut owner = Client::connect(port);
    assert_eq!(
        stream_refusals(
            &mut owner,
            vec![
                store_begin("v1.wav", WAV.len()),
                store_chunk(0, WAV),
                store_end(1)
            ]
        ),
        []
    );
    assert_ne!(control.live.read().output_filters.generation, before);
    drop(sender);
}

const SOFA: &[u8] = b"\x89HDF\r\n\x1a\n....";

/// A SOFA or BRIR set in use, replaced in the HRTF store under its name
/// (or the file a link of the store leads to), moves the file generation of
/// the stage that reads it, and only that one; another file's upload moves
/// neither.
#[test]
fn a_binaural_set_replaced_in_its_store_is_reloaded() {
    use renderer::binaural::HrirSource;
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let stores = TestStores::new("reload-sofa");
    let control = fixture_control();
    let (sender, port) = listening_sender(&control);
    let mut owner = Client::connect(port);
    let mut upload = |name: &str| {
        assert_eq!(
            stream_refusals(
                &mut owner,
                vec![
                    store_begin_in("hrtf", name, SOFA.len()),
                    store_chunk(0, SOFA),
                    store_end(1)
                ]
            ),
            []
        );
    };
    let generations = || {
        use std::sync::atomic::Ordering::Acquire;
        (
            control.hrir_file_generation.load(Acquire),
            control.brir_file_generation.load(Acquire),
        )
    };
    let set = |source: HrirSource, last_brir: &str| {
        let mut live = control.live.write();
        live.binaural.hrir_source = source;
        live.binaural.last_brir_path = last_brir.into();
    };

    set(HrirSource::Sofa("room.sofa".into()), "");
    let (hrir, brir) = generations();
    upload("room.sofa");
    assert_eq!(generations(), (hrir + 1, brir), "the SOFA source's");
    upload("other.sofa");
    assert_eq!(generations(), (hrir + 1, brir), "another file");

    set(HrirSource::Brir("room.sofa".into()), "room.sofa");
    let (hrir, brir) = generations();
    upload("room.sofa");
    assert_eq!(generations(), (hrir, brir + 1), "the BRIR source's");
    upload("other.sofa");
    assert_eq!(generations(), (hrir, brir + 1), "another file");

    // A set the BRIR stage last loaded, switched away from: reopened anew
    // when it comes back.
    set(HrirSource::SafKemar, "room.sofa");
    let (hrir, brir) = generations();
    upload("room.sofa");
    assert_eq!(generations(), (hrir, brir + 1));
    assert!(stores.0.join("hrtf").join("room.sofa").is_file());

    // Stages that are not running keep what they last loaded, and would not
    // load it again on coming back: what they report is checked too.
    set(HrirSource::SafKemar, "other.sofa");
    control.set_binaural_brir_status(renderer::binaural::BrirStatus {
        path: "room.sofa".into(),
        ..Default::default()
    });
    let (hrir, brir) = generations();
    upload("room.sofa");
    assert_eq!(
        generations(),
        (hrir, brir + 1),
        "the BRIR stage's last load"
    );
    control.set_binaural_brir_status(Default::default());
    control
        .binaural_hrir_status
        .store(std::sync::Arc::new(renderer::binaural::HrirStatus {
            requested: HrirSource::Sofa("room.sofa".into()),
            ..Default::default()
        }));
    let (hrir, brir) = generations();
    upload("room.sofa");
    assert_eq!(
        generations(),
        (hrir + 1, brir),
        "the HRIR stage's last grid"
    );

    #[cfg(unix)]
    {
        let folder = stores.0.join("hrtf");
        std::os::unix::fs::symlink("other.sofa", folder.join("current.sofa")).unwrap();
        set(HrirSource::Brir("current.sofa".into()), "current.sofa");
        let (hrir, brir) = generations();
        upload("other.sofa");
        assert_eq!(generations(), (hrir, brir + 1), "through the link");
    }
    drop(sender);
}

/// The SOFA upload Studio's browser sends (`binaural/hrtf_upload`), of the
/// file already live under that name: selected again, and read anew.
#[test]
fn a_sofa_uploaded_again_over_the_live_one_is_reloaded() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _stores = TestStores::new("reload-legacy-sofa");
    let control = fixture_control();
    let (sender, port) = listening_sender(&control);
    let mut owner = Client::connect(port);
    let mut upload = || {
        assert_eq!(
            stream_refusals(
                &mut owner,
                vec![
                    upload_begin("room.sofa", SOFA.len() as i32),
                    upload_chunk(0, SOFA),
                    upload_end(1)
                ]
            ),
            []
        );
    };
    upload();
    let source = control.live.read().binaural.hrir_source.clone();
    assert!(
        matches!(&source, renderer::binaural::HrirSource::Sofa(p) if p.ends_with("room.sofa")),
        "{source:?}"
    );
    let generation = || {
        control
            .hrir_file_generation
            .load(std::sync::atomic::Ordering::Acquire)
    };
    let before = generation();
    upload();
    assert_eq!(control.live.read().binaural.hrir_source, source);
    assert_eq!(generation(), before + 1);
    drop(sender);
}
