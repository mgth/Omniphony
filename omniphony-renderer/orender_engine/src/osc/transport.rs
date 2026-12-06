use std::net::{SocketAddr, SocketAddrV4, UdpSocket};

use super::peer::{Delivery, Peer};

use rosc::{OscBundle, OscMessage, OscPacket, OscTime, OscType};
use runtime_control::osc::{BroadcastUpdate, BroadcastValue};

use super::client_registry::OscClientRegistry;
use runtime_control::osc_contract;

/// Send buffer every socket that sends state or replies must have: larger
/// than any UDP payload, like the listener's receive buffer.
pub(crate) const TX_DATAGRAM_MAX: usize = 65_536;

/// Make sure `socket` can send the largest datagram the protocol carries.
///
/// macOS and the BSDs refuse a UDP send larger than the socket's send buffer
/// (`EMSGSIZE`), and that buffer starts at `net.inet.udp.maxdgram`: 9,216
/// bytes, where a state bundle runs to 65,000 and a backend file to 60,000.
/// The buffer is only ever raised: Linux starts well above this, and setting
/// it there would shrink it.
///
/// A failure is logged and the socket kept, since everything under the old
/// limit still goes through.
pub(crate) fn ensure_send_buffer(socket: &UdpSocket) {
    let socket = socket2::SockRef::from(socket);
    if socket
        .send_buffer_size()
        .is_ok_and(|size| size >= TX_DATAGRAM_MAX)
    {
        return;
    }
    if let Err(e) = socket.set_send_buffer_size(TX_DATAGRAM_MAX) {
        log::warn!(
            "OSC: could not raise the send buffer to {TX_DATAGRAM_MAX} bytes, larger datagrams may be refused: {e}"
        );
    }
}

/// Timetag of every bundle of state: "immediately".
pub(crate) const STATE_TIMETAG: OscTime = OscTime {
    seconds: 0,
    fractional: 1,
};

/// `/omniphony/state/generation [generation, full, part, parts]` (see
/// [`osc_contract::STATE_GENERATION`]): after a single update, `full = 0` and
/// part 0 of 1; in each datagram of a snapshot, `full = 1` with that
/// datagram's index and the snapshot's datagram count.
pub(crate) fn state_generation_message(
    generation: u32,
    full: bool,
    part: usize,
    parts: usize,
) -> OscPacket {
    let int = |value: usize| OscType::Int(i32::try_from(value).unwrap_or(i32::MAX));
    OscPacket::Message(OscMessage {
        addr: osc_contract::STATE_GENERATION.to_string(),
        // The wire's int is signed; the count is compared for equality only.
        args: vec![
            OscType::Int(generation as i32),
            OscType::Int(i32::from(full)),
            int(part),
            int(parts),
        ],
    })
}

/// Broadcast state updates, versioned: `capture` runs under the publication
/// lock, and each message it returns goes out in a bundle of its own with the
/// next state generation, so a client that missed one can tell. One per
/// datagram, as they went before they were numbered: a recompute's renderer,
/// layout and speakers together could outgrow a datagram.
///
/// For control-plane state only — a telemetry stream sent this way would move
/// the generation on every reading, and every client would keep asking for
/// snapshots. A value read on another thread than the one that changed it (a
/// recompute's result, the overlay, the loudness) is read in `capture`, so it
/// is never older than a publication that went out before it.
pub(crate) fn publish_state(
    socket: &UdpSocket,
    clients: &OscClientRegistry,
    capture: impl FnOnce() -> Vec<OscMessage>,
) {
    clients.publish(|generation| {
        for msg in capture() {
            let bundle = OscPacket::Bundle(OscBundle {
                timetag: STATE_TIMETAG,
                content: vec![
                    OscPacket::Message(msg),
                    state_generation_message(generation.advance(), false, 0, 1),
                ],
            });
            if let Ok(bytes) = rosc::encoder::encode(&bundle) {
                send_raw(socket, clients, &bytes);
            }
        }
    });
}

/// One state update whose value the caller holds already: the thread that
/// just changed it. See [`publish_state`].
fn broadcast_state(socket: &UdpSocket, clients: &OscClientRegistry, msg: OscMessage) {
    publish_state(socket, clients, || vec![msg]);
}

pub(crate) fn broadcast_args(
    socket: &UdpSocket,
    clients: &OscClientRegistry,
    addr: &str,
    args: Vec<OscType>,
) {
    let msg = OscMessage {
        addr: addr.to_string(),
        args,
    };
    broadcast_state(socket, clients, msg);
}

pub(crate) fn broadcast_float(
    socket: &UdpSocket,
    clients: &OscClientRegistry,
    addr: &str,
    value: f32,
) {
    let msg = OscMessage {
        addr: addr.to_string(),
        args: vec![OscType::Float(value)],
    };
    broadcast_state(socket, clients, msg);
}

pub(crate) fn broadcast_int(
    socket: &UdpSocket,
    clients: &OscClientRegistry,
    addr: &str,
    value: i32,
) {
    let msg = OscMessage {
        addr: addr.to_string(),
        args: vec![OscType::Int(value)],
    };
    broadcast_state(socket, clients, msg);
}

pub(crate) fn broadcast_fff(
    socket: &UdpSocket,
    clients: &OscClientRegistry,
    addr: &str,
    a: f32,
    b: f32,
    c: f32,
) {
    let msg = OscMessage {
        addr: addr.to_string(),
        args: vec![OscType::Float(a), OscType::Float(b), OscType::Float(c)],
    };
    broadcast_state(socket, clients, msg);
}

/// Not versioned, unlike the helpers above: its one user is the head pose,
/// a ~30 Hz stream.
pub(crate) fn broadcast_ffff(
    socket: &UdpSocket,
    clients: &OscClientRegistry,
    addr: &str,
    a: f32,
    b: f32,
    c: f32,
    d: f32,
) {
    let msg = OscMessage {
        addr: addr.to_string(),
        args: vec![
            OscType::Float(a),
            OscType::Float(b),
            OscType::Float(c),
            OscType::Float(d),
        ],
    };
    if let Ok(bytes) = rosc::encoder::encode(&OscPacket::Message(msg)) {
        send_raw_droppable(socket, clients, &bytes);
    }
}

pub(crate) fn broadcast_string(
    socket: &UdpSocket,
    clients: &OscClientRegistry,
    addr: &str,
    value: &str,
) {
    let msg = OscMessage {
        addr: addr.to_string(),
        args: vec![OscType::String(value.to_string())],
    };
    broadcast_state(socket, clients, msg);
}

/// Broadcast a single OSC `blob` arg (raw bytes). For bulk binary payloads such
/// as the chunked, compressed speaker gain table — which has its own versions
/// and resend, so this one is not versioned.
pub(crate) fn broadcast_blob(
    socket: &UdpSocket,
    clients: &OscClientRegistry,
    addr: &str,
    bytes: &[u8],
) {
    let packet = OscPacket::Message(OscMessage {
        addr: addr.to_string(),
        args: vec![OscType::Blob(bytes.to_vec())],
    });
    if let Ok(data) = rosc::encoder::encode(&packet) {
        send_raw(socket, clients, &data);
    }
}

pub(crate) fn encode_log_record(record: &live_log::BufferedLogRecord) -> Option<Vec<u8>> {
    let packet = OscPacket::Message(OscMessage {
        addr: osc_contract::LOG.to_string(),
        args: vec![
            OscType::Long(record.seq as i64),
            OscType::String(record.level.clone()),
            OscType::String(record.target.clone()),
            OscType::String(record.message.clone()),
        ],
    });
    rosc::encoder::encode(&packet).ok()
}

pub(crate) fn send_buffered_logs_to_client(socket: &UdpSocket, client: &Peer, last_seq: u64) {
    for record in live_log::records_since(last_seq) {
        if let Some(bytes) = encode_log_record(&record) {
            if let Err(e) = client.send_with(socket, &bytes, Delivery::Droppable) {
                log::warn!("Failed to send log record to {}: {}", client, e);
                break;
            }
        }
    }
}

pub(crate) fn flush_pending_logs(
    socket: &UdpSocket,
    clients: &OscClientRegistry,
    last_seq: &mut u64,
) {
    let records = live_log::records_since(*last_seq);
    if records.is_empty() {
        return;
    }
    for record in &records {
        if let Some(bytes) = encode_log_record(record) {
            send_raw_droppable(socket, clients, &bytes);
        }
    }
    if let Some(last) = records.last() {
        *last_seq = last.seq;
    }
}

pub(crate) fn send_raw(socket: &UdpSocket, clients: &OscClientRegistry, bytes: &[u8]) {
    send_raw_filtered(socket, clients, bytes, |_| true);
}

pub(crate) fn send_raw_filtered<F>(
    socket: &UdpSocket,
    clients: &OscClientRegistry,
    bytes: &[u8],
    predicate: F,
) where
    F: Fn(&super::client_registry::OscClientState) -> bool,
{
    clients.send_filtered(socket, bytes, Delivery::Reliable, predicate);
}

/// Telemetry to every client: a stream client too slow to take it loses it,
/// as a datagram client would (see [`Delivery`]).
pub(crate) fn send_raw_droppable(socket: &UdpSocket, clients: &OscClientRegistry, bytes: &[u8]) {
    clients.send_filtered(socket, bytes, Delivery::Droppable, |_| true);
}

pub(crate) fn send_metering_state(socket: &UdpSocket, client: &Peer, enabled: bool) {
    let packet = OscPacket::Message(OscMessage {
        addr: osc_contract::STATE_OSC_METERING.to_string(),
        args: vec![OscType::Int(if enabled { 1 } else { 0 })],
    });
    if let Ok(bytes) = rosc::encoder::encode(&packet) {
        if let Err(e) = client.send(socket, &bytes) {
            log::warn!("Failed to send metering state to {}: {}", client, e);
        }
    }
}

pub(crate) fn send_diag_state(socket: &UdpSocket, client: &Peer, enabled: bool) {
    let packet = OscPacket::Message(OscMessage {
        addr: osc_contract::STATE_OSC_DIAG.to_string(),
        args: vec![OscType::Int(if enabled { 1 } else { 0 })],
    });
    if let Ok(bytes) = rosc::encoder::encode(&packet) {
        if let Err(e) = client.send(socket, &bytes) {
            log::warn!("Failed to send diag state to {}: {}", client, e);
        }
    }
}

/// Send a single [`BroadcastUpdate`] to one specific client (unicast), bypassing
/// the registry fan-out. Used to push the gain table only to the subscriber(s)
/// that asked for it.
pub(crate) fn send_update_to_client(socket: &UdpSocket, client: &Peer, update: &BroadcastUpdate) {
    let args = match &update.value {
        BroadcastValue::Int(i) => vec![OscType::Int(*i)],
        BroadcastValue::Float(f) => vec![OscType::Float(*f)],
        BroadcastValue::Fff(a, b, c) => {
            vec![OscType::Float(*a), OscType::Float(*b), OscType::Float(*c)]
        }
        BroadcastValue::String(s) => vec![OscType::String(s.clone())],
        BroadcastValue::Args(args) => args.clone(),
        BroadcastValue::Blob(b) => vec![OscType::Blob(b.clone())],
    };
    let packet = OscPacket::Message(OscMessage {
        addr: update.addr.clone(),
        args,
    });
    if let Ok(bytes) = rosc::encoder::encode(&packet) {
        if let Err(e) = client.send(socket, &bytes) {
            log::warn!("Failed to send {} to {}: {}", update.addr, client, e);
        }
    }
}

/// Send a multi-arg OSC message straight to one client (the requester), rather
/// than broadcasting to all registered clients. Used for point-to-point replies
/// such as backend-file content/list/error, which are only of interest to the
/// editor that asked.
pub(crate) fn send_message_to_client(
    socket: &UdpSocket,
    client: &Peer,
    addr: &str,
    args: Vec<OscType>,
) {
    let packet = OscPacket::Message(OscMessage {
        addr: addr.to_string(),
        args,
    });
    if let Ok(bytes) = rosc::encoder::encode(&packet) {
        if let Err(e) = client.send(socket, &bytes) {
            log::warn!("Failed to send {addr} to {client}: {e}");
        }
    }
}

/// Most bytes of the received address a control error echoes.
pub(crate) const ECHOED_ADDRESS_MAX: usize = 64;
/// Most bytes of a control error's explanation, which can quote what the
/// client sent.
pub(crate) const ERROR_MESSAGE_MAX: usize = 256;

/// `text` if it fits in `max` bytes, else its start cut on a character and
/// marked with `…`, `max` bytes at most in all.
pub(crate) fn bounded(text: &str, max: usize) -> std::borrow::Cow<'_, str> {
    renderer::diag::bounded(text, max)
}

/// `/omniphony/state/control_error [address, code, message]` to the sender of
/// a control the engine did not apply. The address and the message are what
/// the client sent or are built from it: both are bounded, so the reply is
/// small and always fits a datagram.
pub(crate) fn send_control_error(
    socket: &UdpSocket,
    client: &Peer,
    address: &str,
    code: &str,
    message: &str,
) {
    send_message_to_client(
        socket,
        client,
        osc_contract::STATE_CONTROL_ERROR,
        vec![
            OscType::String(bounded(address, ECHOED_ADDRESS_MAX).into_owned()),
            OscType::String(code.to_string()),
            OscType::String(bounded(message, ERROR_MESSAGE_MAX).into_owned()),
        ],
    );
}

/// The client a register, heartbeat or refresh speaks for: a datagram
/// client's listening port may differ from its source port and is given as
/// the first argument. A stream client is its connection, whatever it says.
pub(crate) fn resolve_register_addr(src: &Peer, args: &[OscType]) -> Peer {
    let Peer::Udp(src) = src else {
        return src.clone();
    };
    if let Some(OscType::Int(port)) = args.first() {
        if let Ok(port) = u16::try_from(*port) {
            return Peer::Udp(match *src {
                SocketAddr::V4(v4) => SocketAddr::V4(SocketAddrV4::new(*v4.ip(), port)),
                SocketAddr::V6(mut v6) => {
                    v6.set_port(port);
                    SocketAddr::V6(v6)
                }
            });
        }
    }
    Peer::Udp(*src)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a client gets back for a refused control sent to `address`
    /// with the explanation `message`.
    fn control_error_for(address: &str, message: &str) -> (usize, Vec<OscType>) {
        let engine = UdpSocket::bind("127.0.0.1:0").unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let peer = Peer::Udp(client.local_addr().unwrap());
        send_control_error(&engine, &peer, address, "unknown_address", message);
        let mut buf = vec![0u8; 1 << 17];
        let len = client.recv(&mut buf).expect("the refusal is sent");
        let (_, packet) = rosc::decoder::decode_udp(&buf[..len]).unwrap();
        let OscPacket::Message(reply) = packet else {
            panic!("a message: {packet:?}");
        };
        assert_eq!(reply.addr, osc_contract::STATE_CONTROL_ERROR);
        (len, reply.args)
    }

    /// Every control address the engine knows is echoed whole when refused:
    /// the exact ones, the registry's rows under a prefix family, the
    /// hand-wired family members (the contract names them by prefix only),
    /// and the object mute at the largest index it parses.
    #[test]
    fn every_known_control_address_fits_the_echo() {
        let mut addresses: Vec<String> = osc_contract::ALL_CONTROL
            .iter()
            .map(|address| address.to_string())
            .collect();
        addresses.extend(renderer::options::LIVE_OPTIONS.iter().filter_map(|spec| {
            match spec.legacy_control_addr {
                renderer::options::LegacyAddr::Prefixed { prefix, tail } => {
                    Some(format!("{prefix}{tail}"))
                }
                _ => None,
            }
        }));
        let families: [(&str, &[&str]); 4] = [
            (
                osc_contract::CONTROL_HYBRID_PREFIX,
                &[
                    "external_backend",
                    "internal_backend",
                    "metric",
                    "curve",
                    "curve_smoothing",
                ],
            ),
            (
                osc_contract::CONTROL_DISTANCE_DIFFUSE_PREFIX,
                &["enabled", "threshold", "curve", "metric", "mirror_axes"],
            ),
            (
                osc_contract::CONTROL_RENDER_EVALUATION_CARTESIAN_PREFIX,
                &["x_size", "y_size", "z_size", "z_neg_size"],
            ),
            (
                osc_contract::CONTROL_RENDER_EVALUATION_POLAR_PREFIX,
                &[
                    "azimuth_resolution",
                    "elevation_resolution",
                    "distance_res",
                    "distance_max",
                ],
            ),
        ];
        for (prefix, tails) in families {
            addresses.extend(tails.iter().map(|tail| format!("{prefix}{tail}")));
        }
        // The index is parsed as a `usize`.
        addresses.push(format!(
            "{}{}/mute",
            osc_contract::CONTROL_OBJECT_PREFIX,
            usize::MAX
        ));
        for address in &addresses {
            // (The test sentinel `CONTROL_UNKNOWN` is catalogued, not known.)
            assert!(
                osc_contract::is_known_control(address) || address == osc_contract::CONTROL_UNKNOWN,
                "{address}"
            );
            assert!(address.len() <= ECHOED_ADDRESS_MAX, "{address}");
        }
        // Every family the contract names by prefix only is exercised by a
        // member, the longest hand-wired one among them.
        for prefix in [
            osc_contract::CONTROL_OBJECT_PREFIX,
            osc_contract::CONTROL_DISTANCE_DIFFUSE_PREFIX,
            osc_contract::CONTROL_HYBRID_PREFIX,
            osc_contract::CONTROL_RENDER_EVALUATION_CARTESIAN_PREFIX,
            osc_contract::CONTROL_RENDER_EVALUATION_POLAR_PREFIX,
        ] {
            assert!(
                addresses
                    .iter()
                    .any(|a| a.len() > prefix.len() && a.starts_with(prefix)),
                "no member of {prefix}"
            );
        }
        let polar_elevation = format!(
            "{}elevation_resolution",
            osc_contract::CONTROL_RENDER_EVALUATION_POLAR_PREFIX
        );
        assert!(addresses.contains(&polar_elevation), "{polar_elevation}");
    }

    /// A short address and message are echoed as sent; a long one, up to
    /// the largest a datagram holds, comes back cut and marked, and the
    /// refusal is still sent and small.
    #[test]
    fn a_control_error_echoes_a_bounded_address_and_message() {
        let short = osc_contract::CONTROL_ROOM_RATIO_REAR;
        let (_, args) = control_error_for(short, "unknown control address");
        assert_eq!(args[0], OscType::String(short.into()));
        assert_eq!(args[2], OscType::String("unknown control address".into()));

        for size in [400, 65_000] {
            // Multi-byte characters, so a cut must find a boundary.
            let long = format!(
                "{}{}",
                osc_contract::CONTROL_OBJECT_PREFIX,
                "é".repeat(size / 2)
            );
            let (len, args) = control_error_for(&long, &long);
            assert!(len < 1024, "{size}: a {len}-byte reply");
            let OscType::String(echoed) = &args[0] else {
                panic!("{args:?}");
            };
            assert!(echoed.len() <= ECHOED_ADDRESS_MAX, "{}", echoed.len());
            assert!(echoed.ends_with('…'));
            assert!(long.starts_with(echoed.trim_end_matches('…')));
            let OscType::String(message) = &args[2] else {
                panic!("{args:?}");
            };
            assert!(message.len() <= ERROR_MESSAGE_MAX, "{}", message.len());
            assert!(message.ends_with('…'));
        }
    }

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
        assert!(send_buffer(&socket) < TX_DATAGRAM_MAX);
        ensure_send_buffer(&socket);
        assert!(send_buffer(&socket) >= TX_DATAGRAM_MAX);
    }

    /// Asking for the minimum on a socket already past it would shrink it,
    /// which is what a plain `set` does to the Linux default.
    #[test]
    fn a_large_send_buffer_is_left_alone() {
        let socket = socket_with_send_buffer(2 * TX_DATAGRAM_MAX);
        let before = send_buffer(&socket);
        assert!(before > TX_DATAGRAM_MAX);
        ensure_send_buffer(&socket);
        assert_eq!(send_buffer(&socket), before);
    }
}
