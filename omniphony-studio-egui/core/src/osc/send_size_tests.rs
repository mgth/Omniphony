//! What the two sending sockets must get past the operating system. macOS and
//! the BSDs refuse a UDP send larger than the socket's send buffer, which
//! starts at 9,216 bytes there, so these only pass on them when the socket has
//! had it raised.

use super::*;

/// The largest file the renderer accepts in a `backend/file/put` (its
/// `BACKEND_FILE_MAX_BYTES`).
const LARGEST_BACKEND_FILE: usize = 60_000;
/// `net.inet.udp.maxdgram` as macOS ships it.
const MACOS_DEFAULT_SEND_BUFFER: usize = 9_216;

fn send_buffer(socket: &UdpSocket) -> usize {
    socket2::SockRef::from(socket).send_buffer_size().unwrap()
}

fn socket_with_send_buffer(size: usize) -> UdpSocket {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket2::SockRef::from(&socket)
        .set_send_buffer_size(size)
        .unwrap();
    socket
}

/// "At least", since Linux reports twice what it was asked for.
#[test]
fn a_small_send_buffer_is_raised() {
    let socket = socket_with_send_buffer(8_192);
    assert!(send_buffer(&socket) < SEND_BUF);
    ensure_send_buffer(&socket);
    assert!(send_buffer(&socket) >= SEND_BUF);
}

/// Asking for the minimum on a socket already past it would shrink it,
/// which is what a plain `set` does to the Linux default.
#[test]
fn a_large_send_buffer_is_left_alone() {
    let socket = socket_with_send_buffer(2 * SEND_BUF);
    let before = send_buffer(&socket);
    assert!(before > SEND_BUF);
    ensure_send_buffer(&socket);
    assert_eq!(send_buffer(&socket), before);
}

#[test]
fn a_maximum_size_backend_file_put_leaves_the_listener_socket() {
    a_maximum_size_backend_file_put_leaves(crate::osc_contract::GUARD_SINCE_REVISION - 1);
}

/// With its guard before it, it is still one datagram.
#[test]
fn a_guarded_maximum_size_backend_file_put_leaves_the_listener_socket() {
    a_maximum_size_backend_file_put_leaves(crate::osc_contract::GUARD_SINCE_REVISION);
}

fn a_maximum_size_backend_file_put_leaves(revision: u32) {
    let (renderer, _tcp) = super::test_ports::datagram_renderer();
    renderer
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
    live.said.capabilities(Some(revision));
    live.said
        .profiles(r#"{"generation":4294967295,"instance_epoch":-1}"#);
    let guarded = matches!(live.said.issued(), issued::Issued::Guarded(_));
    let live = Arc::new(Mutex::new(live));
    let (_, tx, mut worker) = spawn_listener(
        live,
        Arc::new(|| {}),
        OscStats::new(),
        ListenerConfig {
            listen_port: 0,
            register: Some(renderer.local_addr().unwrap()),
            metering: false,
            playout_sync: true,
        },
    )
    .unwrap();
    let content = "x".repeat(LARGEST_BACKEND_FILE);
    tx.send(Control::Send {
        address: crate::osc_contract::CONTROL_BACKEND_FILE_PUT.into(),
        args: vec![
            OscType::String("script".into()),
            OscType::String("file".into()),
            OscType::String("big.lua".into()),
            OscType::String(content.clone()),
            OscType::String("request".into()),
        ],
    })
    .unwrap();
    // Shutting down sends what is still queued.
    worker.shutdown();

    let mut buf = vec![0u8; RECV_BUF];
    let mut sent = None;
    // The registration messages come first.
    while let Ok(len) = renderer.recv(&mut buf) {
        let message = match decoder::decode_udp(&buf[..len]) {
            Ok((_, OscPacket::Message(message))) if !guarded => message,
            Ok((_, OscPacket::Bundle(mut bundle))) if guarded => match bundle.content.pop() {
                Some(OscPacket::Message(message)) => message,
                _ => continue,
            },
            _ => continue,
        };
        if message.addr == crate::osc_contract::CONTROL_BACKEND_FILE_PUT {
            sent = Some(message);
            break;
        }
    }
    let sent = sent.expect("the put reaches the renderer");
    assert_eq!(sent.args.get(3), Some(&OscType::String(content)));
}

#[test]
fn a_synthetic_bundle_over_the_default_send_buffer_leaves_the_feed_socket() {
    // Every tick's bundle is then several times that default, and still
    // one datagram.
    const OBJECTS: u32 = 256;
    let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
    listener
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut worker = spawn_synthetic(OBJECTS, 50.0, port, None).unwrap();

    let mut buf = vec![0u8; RECV_BUF];
    let received = listener.recv(&mut buf);
    worker.shutdown();

    let len = received.expect("a bundle reaches the listener");
    let Ok((_, OscPacket::Bundle(bundle))) = decoder::decode_udp(&buf[..len]) else {
        panic!("the feed sends bundles");
    };
    let positions = bundle
        .content
        .iter()
        .filter(|packet| matches!(packet, OscPacket::Message(m) if m.addr.ends_with("/xyz")))
        .count();
    assert_eq!(positions, OBJECTS as usize);
    assert!(len > 2 * MACOS_DEFAULT_SEND_BUFFER, "only {len} bytes");
}
