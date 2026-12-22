//! The contract's bound on nesting, where the Studio's datagrams arrive.

use super::*;
use crate::osc_contract::nesting::{MAX_NESTING, nested_arrays, nested_bundles};

#[test]
fn the_decoder_refuses_what_nests_past_the_contracts_limit() {
    for nested in [nested_bundles, nested_arrays] {
        assert!(decode_datagram(&nested(MAX_NESTING)).is_ok());
        let refused = decode_datagram(&nested(MAX_NESTING + 1)).unwrap_err();
        assert!(refused.to_string().contains("nested too deep"), "{refused}");
    }
}

/// Datagrams nested thousands of levels deep, in bundles and in arrays,
/// are dropped and the listener goes on listening. Decoded, either one
/// overflows the listener thread's stack, which aborts the whole process.
/// A datagram one level past the limit is dropped the same way; one at
/// the limit is decoded and its message handled.
#[test]
fn a_deeply_nested_datagram_does_not_take_the_listener_down() {
    let (renderer, _tcp) = super::test_ports::datagram_renderer();
    let stats = OscStats::new();
    let (port, _control, mut worker) = spawn_listener(
        Arc::new(Mutex::new(Live::new(
            crate::model::app_state::AppState::new(Vec::new()),
        ))),
        Arc::new(|| {}),
        stats.clone(),
        ListenerConfig {
            listen_port: 0,
            register: Some(renderer.local_addr().unwrap()),
            metering: false,
            playout_sync: false,
        },
    )
    .unwrap();

    // Any socket at the renderer's address is listened to.
    let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    // The two large datagrams have the same send limit to get past as
    // the Studio's own.
    ensure_send_buffer(&sender);
    let awaited = |what: &str, counter: &AtomicU64, count: u64| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while counter.load(Ordering::Relaxed) != count {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    // One at a time, so that none waits in the socket's buffer behind
    // another and all of them reach the decoder.
    let mut sent = 0;
    let mut send = |datagram: &[u8]| {
        sender.send_to(datagram, ("127.0.0.1", port)).unwrap();
        sent += 1;
        awaited("the listener receives the datagram", &stats.packets, sent);
    };

    for nested in [nested_bundles(3_000), nested_arrays(30_000)] {
        assert_eq!(nested.len(), 60_008);
        send(&nested);
    }
    send(&nested_bundles(MAX_NESTING + 1));
    send(&nested_arrays(MAX_NESTING + 1));
    send(&nested_bundles(MAX_NESTING));
    send(&nested_arrays(MAX_NESTING));
    let ack = encoder::encode(&OscPacket::Message(OscMessage {
        addr: crate::osc_contract::HEARTBEAT_ACK.into(),
        args: vec![],
    }))
    .unwrap();
    send(&ack);

    awaited("the ack is handled", &stats.heartbeat_acks, 1);
    // The one message of each datagram at the limit, and the ack: nothing
    // of the four refused ones was handled.
    assert_eq!(stats.messages.load(Ordering::Relaxed), 3);
    worker.shutdown();
}
