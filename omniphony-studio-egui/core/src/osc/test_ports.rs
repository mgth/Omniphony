//! Test fixtures shared by the listener's tests.

use std::net::UdpSocket;

/// A renderer on 127.0.0.1 over datagrams only: its UDP socket, and the
/// same port number held over TCP without listening, so Studio's stream
/// attempt to it is refused rather than reaching another test's
/// listener. Kept alive for as long as the renderer is needed.
///
/// A port free over both protocols is looked for three ways in turn,
/// as `stream_link_tests::FakeEngine` does: Windows reserves ranges of
/// ports per protocol inside the range it hands out. So: the port TCP
/// picks, the port UDP picks, and one drawn below that range.
pub(crate) fn datagram_renderer() -> (UdpSocket, socket2::Socket) {
    let tcp_socket = || {
        socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )
        .unwrap()
    };
    let at = |port: u16| std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let seed = std::process::id()
        ^ std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
    for attempt in 0..96u32 {
        let tcp = tcp_socket();
        let pair = match attempt % 3 {
            0 => tcp
                .bind(&at(0).into())
                .ok()
                .and_then(|()| tcp.local_addr().ok()?.as_socket())
                .and_then(|addr| UdpSocket::bind(addr).ok()),
            1 => {
                let udp = UdpSocket::bind(at(0)).unwrap();
                let addr = udp.local_addr().unwrap();
                tcp.bind(&addr.into()).ok().map(|()| udp)
            }
            _ => {
                let drawn = seed.wrapping_add(attempt.wrapping_mul(7919)) % 25_000;
                let addr = at(20_000 + drawn as u16);
                UdpSocket::bind(addr)
                    .ok()
                    .filter(|_| tcp.bind(&addr.into()).is_ok())
            }
        };
        if let Some(udp) = pair {
            return (udp, tcp);
        }
    }
    panic!("no port free over both UDP and TCP");
}
