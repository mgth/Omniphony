//! Test fixtures shared by the core's tests that hold a renderer.

use std::net::UdpSocket;

/// A renderer on 127.0.0.1 over datagrams only: its UDP socket, and the
/// same port number held over TCP without listening, so Studio's stream
/// attempt to it is refused rather than reaching another test's
/// listener. Kept alive for as long as the renderer is needed; a test
/// that serves the stream has the held socket listen.
///
/// A port free over both protocols is looked for three ways in turn,
/// because Windows reserves ranges of ports per protocol (Hyper-V,
/// WinNAT) inside the range it hands out, and a run of ephemeral ports
/// of one protocol can sit entirely in a range reserved for the other:
/// a UDP port refused over TCP 64 times in a row on CI, and a TCP port
/// refused over UDP as many times. So: the port TCP picks, the port UDP
/// picks, and one drawn from 20000 to 44999, below the range Windows
/// hands out by default.
///
/// The UDP socket asks for a large receive buffer, as the fixture of the
/// engine's telemetry tests does: a file goes out as a burst of 32 KiB
/// datagrams, the default buffer holds about two on Windows (64 KiB),
/// and one lost because the test's thread was not scheduled in time is
/// not what these tests are about. The kernel may grant less: the test
/// below checks that it is enough.
pub(crate) fn datagram_renderer() -> (UdpSocket, socket2::Socket) {
    let at = |port: u16| std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let seed = std::process::id()
        ^ std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
    let mut last_error = None;
    for attempt in 0..96u32 {
        let tcp = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )
        .unwrap();
        let udp_first = |addr| {
            let udp = UdpSocket::bind(addr)?;
            tcp.bind(&udp.local_addr()?.into())?;
            Ok(udp)
        };
        let udp = match attempt % 3 {
            0 => tcp
                .bind(&at(0).into())
                .and_then(|()| tcp.local_addr())
                .and_then(|addr| UdpSocket::bind(addr.as_socket().expect("an IPv4 address"))),
            1 => udp_first(at(0)),
            _ => {
                let drawn = seed.wrapping_add(attempt.wrapping_mul(7919)) % 25_000;
                udp_first(at(20_000 + drawn as u16))
            }
        };
        match udp {
            Ok(udp) => {
                let _ = socket2::SockRef::from(&udp).set_recv_buffer_size(4 << 20);
                return (udp, tcp);
            }
            Err(e) => last_error = Some(e),
        }
    }
    panic!("no port free over both UDP and TCP; last refusal: {last_error:?}");
}

/// The burst of the upload tests (three chunks of 32 KiB and a short one)
/// with room to spare, sent whole before anything is read.
#[test]
fn the_renderer_holds_a_burst_it_has_not_read_yet() {
    const BURST: u8 = 8;
    let (renderer, _tcp) = datagram_renderer();
    renderer
        .set_read_timeout(Some(std::time::Duration::from_secs(1)))
        .unwrap();
    let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    super::ensure_send_buffer(&sender);
    for n in 0..BURST {
        sender
            .send_to(&[n; 32 * 1024], renderer.local_addr().unwrap())
            .unwrap();
    }
    let mut buf = vec![0; 65536];
    let mut held = Vec::new();
    while held.len() < usize::from(BURST)
        && let Ok((32_768, _)) = renderer.recv_from(&mut buf)
    {
        held.push(buf[0]);
    }
    assert_eq!(
        held,
        (0..BURST).collect::<Vec<_>>(),
        "receive buffer granted: {:?} bytes",
        socket2::SockRef::from(&renderer).recv_buffer_size()
    );
}
