//! `sony` source: the JSON feed of the third-party Sony Head Tracker app.
//!
//! One UTF-8 JSON datagram per sample on loopback UDP (default port 4243),
//! schema `version` 2: `quaternion` = `[w, x, y, z]`, optional `device`
//! string, unknown fields ignored. The quaternion is kept in the sensor's own
//! frame (the engine's three-pose calibration maps it); it is only validated,
//! normalised and reordered to `(x, y, z, w)`.
//!
//! Decoder adapted from the contribution by PhorusYu (mgth/Omniphony PR 893
//! and 895). Plain blocking UDP: no async runtime.

use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Deserialize;
use tracing::{info, warn};

use crate::output::{Output, State, resumes};
use crate::shutdown::Shutdown;

pub const DEFAULT_PORT: u16 = 4243;
/// Larger datagrams are rejected (a real sample is ~200 bytes).
pub const MAX_DATAGRAM: usize = 8192;
/// Longest `device` string kept (characters).
const MAX_DEVICE_CHARS: usize = 80;
/// Receive timeout: bounds how late shutdown and staleness are noticed.
const POLL: Duration = Duration::from_millis(100);
/// Winsock `WSAEMSGSIZE`: an oversized datagram is reported, not truncated.
const WSAEMSGSIZE: i32 = 10040;

/// One valid sample.
#[derive(Clone, Debug, PartialEq)]
pub struct Sample {
    /// Unit quaternion, `(x, y, z, w)`.
    pub xyzw: [f32; 4],
    pub device: Option<String>,
}

#[derive(Deserialize)]
struct Wire<'a> {
    version: u32,
    quaternion: [f64; 4],
    // Optional metadata must not cost the pose: whatever JSON value it is,
    // it is skipped as an unknown field's would be (no number is ranged, no
    // nesting followed), and decoded only when it is a string.
    #[serde(default, borrow)]
    device: Option<&'a serde_json::value::RawValue>,
}

/// Validate and decode one datagram. The error says why it was rejected.
pub fn decode(bytes: &[u8]) -> Result<Sample, &'static str> {
    if bytes.len() > MAX_DATAGRAM {
        return Err("datagram too large");
    }
    // Serde would take an array for the struct, field by field.
    if bytes.trim_ascii_start().first() != Some(&b'{') {
        return Err("invalid telemetry JSON (expected an object)");
    }
    // The whole datagram, not only the fields read: serde skips the others
    // without looking at their encoding.
    let text = std::str::from_utf8(bytes).map_err(|_| "telemetry is not valid UTF-8")?;
    let wire: Wire = serde_json::from_str(text).map_err(|_| "invalid telemetry JSON")?;
    if wire.version != 2 {
        return Err("unsupported telemetry version (expected 2)");
    }
    if wire.quaternion.iter().any(|v| !v.is_finite()) {
        return Err("quaternion must contain finite numbers");
    }
    // Scaled by the largest component first: the norm of finite components
    // near `f64::MAX` would overflow, and the orientation is still defined.
    let scale = wire.quaternion.iter().fold(0.0_f64, |m, v| m.max(v.abs()));
    let scaled = wire
        .quaternion
        .map(|v| if scale > 0.0 { v / scale } else { v });
    let unit_norm = scaled.iter().fold(0.0_f64, |n, v| n.hypot(*v));
    // `scale * unit_norm` may overflow to infinity: that is no degeneracy.
    if scale * unit_norm < 1e-9 {
        return Err("degenerate quaternion");
    }
    let [w, x, y, z] = scaled.map(|v| (v / unit_norm) as f32);
    let device = wire
        .device
        .map(|raw| raw.get())
        .filter(|raw| raw.starts_with('"'))
        .and_then(|raw| serde_json::from_str::<String>(raw).ok())
        .map(|name| name.chars().take(MAX_DEVICE_CHARS).collect());
    Ok(Sample {
        xyzw: [x, y, z, w],
        device,
    })
}

/// Bind the loopback input. No `SO_REUSEADDR`: if another consumer owns the
/// port, fail clearly rather than share or steal it.
pub fn bind(port: u16) -> std::io::Result<UdpSocket> {
    let socket = bind_loopback(port)?;
    socket.set_read_timeout(Some(POLL))?;
    Ok(socket)
}

#[cfg(not(windows))]
fn bind_loopback(port: u16) -> std::io::Result<UdpSocket> {
    UdpSocket::bind((Ipv4Addr::LOCALHOST, port))
}

/// Windows (same user, "enhanced socket security") lets a bind to a
/// specific address succeed while another socket holds the port on the
/// wildcard address, `SO_EXCLUSIVEADDRUSE` or not, and that bind then takes
/// the loopback traffic from the wildcard owner. So the loopback is claimed
/// first, with `SO_EXCLUSIVEADDRUSE` (a wildcard listener that comes later
/// may bind, but without the loopback: the helper's traffic stays its own).
/// The system's table of UDP endpoints is read before that bind, so that an
/// owner of the port on the wildcard address is not bound over even for a
/// moment, and after it, for one that came in between: either makes the
/// port occupied.
/// Nothing is bound on the wildcard address, which a firewall would ask
/// about. Port 0 (any free port) needs no check: the system picks a port
/// nobody holds.
#[cfg(windows)]
fn bind_loopback(port: u16) -> std::io::Result<UdpSocket> {
    use windows_sys::Win32::Networking::WinSock::WSAEADDRINUSE;
    // `std` starts Winsock with the first socket it makes.
    drop(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?);
    let occupied = || Err(std::io::Error::from_raw_os_error(WSAEADDRINUSE));
    // An owner already there is not bound over at all: the bind would take
    // its loopback traffic while the table is read.
    if port != 0 && wildcard_owner(port)? {
        return occupied();
    }
    let socket = bind_exclusive(Ipv4Addr::LOCALHOST, port)?;
    // One that came in between.
    if port != 0 && wildcard_owner(port)? {
        return occupied();
    }
    Ok(socket)
}

/// Whether a socket holds UDP `0.0.0.0:port` (`GetExtendedUdpTable`).
#[cfg(windows)]
fn wildcard_owner(port: u16) -> std::io::Result<bool> {
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedUdpTable, UDP_TABLE_OWNER_PID,
    };
    use windows_sys::Win32::Networking::WinSock::AF_INET;
    // `MIB_UDPTABLE_OWNER_PID`: a count, then rows of three `u32` (address
    // and port in network order, owner's pid), read as `u32`s.
    let mut size: u32 = 0;
    let mut table: Vec<u32> = Vec::new();
    // The table may grow between the call that sizes it and the next.
    for _ in 0..8 {
        table.resize((size as usize).div_ceil(4), 0);
        let data = if table.is_empty() {
            std::ptr::null_mut()
        } else {
            table.as_mut_ptr().cast()
        };
        // SAFETY: `data` is null with `size` 0, or `size` writable bytes.
        let status = unsafe {
            GetExtendedUdpTable(
                data,
                &mut size,
                0,
                u32::from(AF_INET),
                UDP_TABLE_OWNER_PID,
                0,
            )
        };
        match status {
            NO_ERROR => {
                let Some((&count, rows)) = table.split_first() else {
                    return Ok(false);
                };
                return Ok(rows
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .take(count as usize)
                    .any(|row| row[0] == 0 && u16::from_be(row[1] as u16) == port));
            }
            ERROR_INSUFFICIENT_BUFFER => {}
            error => return Err(std::io::Error::from_raw_os_error(error as i32)),
        }
    }
    Err(std::io::Error::other("the UDP endpoint table kept growing"))
}

/// A UDP socket bound to `ip:port` with `SO_EXCLUSIVEADDRUSE` set before the
/// bind. `std` binds as it creates the socket, so this one is made by hand.
#[cfg(windows)]
fn bind_exclusive(ip: Ipv4Addr, port: u16) -> std::io::Result<UdpSocket> {
    use std::os::windows::io::FromRawSocket as _;
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, IN_ADDR, IN_ADDR_0, INVALID_SOCKET, IPPROTO_UDP, SO_EXCLUSIVEADDRUSE, SOCK_DGRAM,
        SOCKADDR, SOCKADDR_IN, SOL_SOCKET, WSA_FLAG_NO_HANDLE_INHERIT, WSA_FLAG_OVERLAPPED,
        WSAGetLastError, WSASocketW, bind, setsockopt,
    };
    let last_error = || std::io::Error::from_raw_os_error(unsafe { WSAGetLastError() });
    // SAFETY: plain Winsock calls on a socket this function owns; the
    // option value and the address are valid for the lengths given.
    unsafe {
        let raw = WSASocketW(
            AF_INET as i32,
            SOCK_DGRAM,
            IPPROTO_UDP,
            std::ptr::null(),
            0,
            WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT,
        );
        if raw == INVALID_SOCKET {
            return Err(last_error());
        }
        // Owned from here: closed on every return.
        let socket = UdpSocket::from_raw_socket(raw as _);
        let exclusive: i32 = 1;
        if setsockopt(
            raw,
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            (&raw const exclusive).cast(),
            std::mem::size_of::<i32>() as i32,
        ) != 0
        {
            return Err(last_error());
        }
        let address = SOCKADDR_IN {
            sin_family: AF_INET,
            sin_port: port.to_be(),
            sin_addr: IN_ADDR {
                S_un: IN_ADDR_0 {
                    S_addr: u32::from(ip).to_be(),
                },
            },
            sin_zero: [0; 8],
        };
        if bind(
            raw,
            (&raw const address).cast::<SOCKADDR>(),
            std::mem::size_of::<SOCKADDR_IN>() as i32,
        ) != 0
        {
            return Err(last_error());
        }
        Ok(socket)
    }
}

/// Receive until shutdown. Returns `Err` only for fatal errors (port in use,
/// socket failure).
pub fn run(port: u16, out: &mut Output, shutdown: &Shutdown) -> Result<()> {
    let socket = bind(port).with_context(|| {
        format!(
            "cannot listen on UDP 127.0.0.1:{port} (is another Sony Head Tracker consumer running?)"
        )
    })?;
    let local: SocketAddr = socket.local_addr().context("reading the bound address")?;
    info!("listening for Sony Head Tracker JSON on {local}");
    out.set_state(State::Waiting, Some(format!("listening on {local}")));

    let mut buf = vec![0_u8; MAX_DATAGRAM + 1];
    let mut stream = Stream::default();
    let mut invalid: u64 = 0;
    let mut note_invalid = |why: &str| {
        invalid += 1;
        if invalid == 1 || invalid.is_multiple_of(100) {
            warn!("ignored invalid telemetry ({invalid}): {why}");
        }
    };

    let mut timeout = POLL;
    while !shutdown.requested() {
        // A pose the OSC rate cap holds back is due before the next poll:
        // wake for it.
        let wait = out
            .pending_due(Instant::now())
            .map_or(POLL, |due| due.clamp(Duration::from_millis(1), POLL));
        if wait != timeout {
            socket
                .set_read_timeout(Some(wait))
                .context("setting the receive timeout")?;
            timeout = wait;
        }
        match socket.recv_from(&mut buf) {
            Ok((len, _)) => match decode(&buf[..len]) {
                Ok(sample) => stream.sample(sample, Instant::now(), out),
                Err(why) => note_invalid(why),
            },
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.raw_os_error() == Some(WSAEMSGSIZE) => note_invalid("datagram too large"),
            Err(e) => return Err(e).context("receiving Sony Head Tracker telemetry"),
        }
        let now = Instant::now();
        stream.tick(now, out);
        out.tick(now);
    }
    Ok(())
}

/// The valid samples as one stream: when the last came, to end the session
/// its silence closes.
#[derive(Default)]
struct Stream {
    last_sample: Option<Instant>,
}

impl Stream {
    /// Publish a sample received at `now`. One that resumes a stream silent
    /// for the stale delay is of another session: `stale` is reported first,
    /// even if the clock was not looked at since ([`Stream::tick`]).
    ///
    /// The device's name is optional in each packet: the last one known is
    /// kept while the stream lasts, so that a sender naming itself in some
    /// packets only is one device with one status. Another known name is
    /// another status.
    fn sample(&mut self, sample: Sample, now: Instant, out: &mut Output) {
        if resumes(self.last_sample, now) {
            self.stale(out);
        }
        self.last_sample = Some(now);
        out.update(|s| {
            s.state = State::Receiving;
            if sample.device.is_some() {
                s.device = sample.device;
            }
            s.message = None;
        });
        out.pose_at(sample.xyzw, now);
    }

    /// Report the stream stale once it has been silent for the stale delay.
    fn tick(&mut self, now: Instant, out: &mut Output) {
        if resumes(self.last_sample, now) {
            self.stale(out);
        }
    }

    /// The stream is over: whatever sends next may be another device.
    fn stale(&mut self, out: &mut Output) {
        self.last_sample = None;
        out.update(|s| {
            s.state = State::Stale;
            s.device = None;
            s.message = Some("no sample for 2 s — is the Sony Head Tracker app running?".into());
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rejected(bytes: &[u8]) {
        assert!(
            decode(bytes).is_err(),
            "accepted {:?}",
            String::from_utf8_lossy(&bytes[..bytes.len().min(80)])
        );
    }

    #[test]
    fn valid_sample_is_normalised_and_reordered_to_xyzw() {
        let s =
            decode(br#"{"version":2,"device":"WH-1000XM5","quaternion":[2,0,0,2],"extra":true}"#)
                .unwrap();
        let h = std::f32::consts::FRAC_1_SQRT_2;
        assert_eq!(s.xyzw, [0.0, 0.0, h, h]);
        assert_eq!(s.device.as_deref(), Some("WH-1000XM5"));
    }

    #[test]
    fn identity_and_unknown_fields() {
        let s =
            decode(br#"{"version":2,"quaternion":[1,0,0,0],"futureField":{"a":[1,2]}}"#).unwrap();
        assert_eq!(s.xyzw, [0.0, 0.0, 0.0, 1.0]);
        assert_eq!(s.device, None);
    }

    #[test]
    fn component_order_is_w_x_y_z_on_the_wire() {
        let s = decode(br#"{"version":2,"quaternion":[0.5,-0.5,0.5,-0.5]}"#).unwrap();
        assert_eq!(s.xyzw, [-0.5, 0.5, -0.5, 0.5]);
    }

    #[test]
    fn device_is_bounded_and_non_strings_are_dropped_without_the_pose() {
        let long = "x".repeat(200);
        let json = format!(r#"{{"version":2,"quaternion":[1,0,0,0],"device":"{long}"}}"#);
        assert_eq!(
            decode(json.as_bytes())
                .unwrap()
                .device
                .unwrap()
                .chars()
                .count(),
            80
        );
        let s = decode(br#"{"version":2,"quaternion":[1,0,0,0],"device":5}"#).unwrap();
        assert_eq!(s.device, None);
        let s = decode(br#"{"version":2,"quaternion":[1,0,0,0],"device":null}"#).unwrap();
        assert_eq!(s.device, None);
        // Whatever valid JSON the device is, the pose is kept, as it is
        // when the same value sits in a field nobody reads.
        let deep = format!("{}{}", "[".repeat(1000), "]".repeat(1000));
        for value in [
            "1e400",
            "-1e400",
            "1.5",
            "true",
            "[]",
            "{\"a\":[1,{}]}",
            &deep,
        ] {
            for field in ["device", "other"] {
                let json = format!(r#"{{"version":2,"{field}":{value},"quaternion":[1,0,0,0]}}"#);
                let s = decode(json.as_bytes())
                    .unwrap_or_else(|why| panic!("{field} = {:.40}: {why}", value));
                assert_eq!(s.xyzw, [0.0, 0.0, 0.0, 1.0]);
                assert_eq!(s.device, None);
            }
        }
        // An escaped name is decoded, and still bounded.
        let s =
            decode(br#"{"version":2,"quaternion":[1,0,0,0],"device":"WH \u00e9 \"x\""}"#).unwrap();
        assert_eq!(s.device.as_deref(), Some("WH \u{e9} \"x\""));
    }

    /// Bytes that are not UTF-8 make no sample wherever they are: in a
    /// field that is read, in one that is not, in a key, between values.
    #[test]
    fn a_datagram_that_is_not_utf8_is_rejected_whole() {
        let cases: [&[u8]; 5] = [
            b"{\"version\":2,\"quaternion\":[1,0,0,0],\"other\":\"\xff\"}",
            b"{\"version\":2,\"quaternion\":[1,0,0,0],\"device\":\"\xc3\"}",
            b"{\"version\":2,\"quaternion\":[1,0,0,0],\"k\xfe\":1}",
            b"{\"other\":\"\xed\xa0\x80\",\"version\":2,\"quaternion\":[1,0,0,0]}",
            b"{\"version\":2,\"quaternion\":[1,0,0,0]}\xff",
        ];
        for bytes in cases {
            rejected(bytes);
        }
        // The same fields in valid UTF-8 are a sample.
        assert!(
            decode("{\"version\":2,\"quaternion\":[1,0,0,0],\"other\":\"é\"}".as_bytes()).is_ok()
        );
    }

    #[test]
    fn malformed_external_samples_are_rejected() {
        // From PR 895 (Rust) and PR 893 (Python) test cases.
        for bytes in [
            b"not JSON".as_slice(),
            b"\xff",
            b"[]",
            b"[2,[0,0,1,0]]",
            b" [2,[0,0,1,0],null]",
            b"{}",
            br#"{"version":1,"quaternion":[1,0,0,0]}"#,
            br#"{"version":true,"quaternion":[1,0,0,0]}"#,
            br#"{"version":2.0,"quaternion":[1,0,0,0]}"#,
            br#"{"version":"2","quaternion":[1,0,0,0]}"#,
            br#"{"quaternion":[1,0,0,0]}"#,
            br#"{"version":2}"#,
            br#"{"version":2,"quaternion":null}"#,
            br#"{"version":2,"quaternion":[0,0,0,0]}"#,
            br#"{"version":2,"quaternion":[1,0,0]}"#,
            br#"{"version":2,"quaternion":[1,0,0,0,0]}"#,
            br#"{"version":2,"quaternion":[1e309,0,0,0]}"#,
            br#"{"version":2,"quaternion":[NaN,0,0,0]}"#,
            br#"{"version":2,"quaternion":[Infinity,0,0,0]}"#,
            br#"{"version":2,"quaternion":["1",0,0,0]}"#,
            br#"{"version":2,"quaternion":[true,0,0,0]}"#,
            br#"{"version":2,"quaternion":[null,0,0,0]}"#,
        ] {
            rejected(bytes);
        }
        // 10**400 as a JSON integer literal.
        let huge = format!(
            r#"{{"version":2,"quaternion":[1{},0,0,0]}}"#,
            "0".repeat(400)
        );
        rejected(huge.as_bytes());
        // Oversized, and too deeply nested.
        rejected(&vec![b' '; MAX_DATAGRAM + 1]);
        rejected(&vec![b'{'; 9000]);
        let nested = format!("{}{}", "[".repeat(2000), "]".repeat(2000));
        rejected(nested.as_bytes());
    }

    #[test]
    fn tiny_but_valid_quaternion_is_normalised() {
        let s = decode(br#"{"version":2,"quaternion":[1e-6,0,0,0]}"#).unwrap();
        assert_eq!(s.xyzw, [0.0, 0.0, 0.0, 1.0]);
        rejected(br#"{"version":2,"quaternion":[1e-10,0,0,0]}"#);
        rejected(br#"{"version":2,"quaternion":[1e-300,1e-300,0,0]}"#);
    }

    /// Finite components too large for their norm to be computed directly
    /// are an orientation like any other.
    #[test]
    fn huge_but_finite_quaternion_is_normalised() {
        let h = std::f32::consts::FRAC_1_SQRT_2;
        let s = decode(br#"{"version":2,"quaternion":[1.5e308,1.5e308,0,0]}"#).unwrap();
        assert_eq!(s.xyzw, [h, 0.0, 0.0, h]);
        let s = decode(br#"{"version":2,"quaternion":[1e308,1e308,1e308,-1e308]}"#).unwrap();
        assert_eq!(s.xyzw, [0.5, 0.5, -0.5, 0.5]);
    }

    /// A number is the same value however it is written: equal spellings
    /// of a component decode alike, also at the validity limits (the
    /// smallest norm accepted, the largest finite `f64`).
    #[test]
    fn equal_spellings_of_a_number_decode_alike() {
        let spellings: [&[&str]; 4] = [
            &[
                "1e-9",
                "1.0000000000000000e-9",
                "0.000000001",
                "10e-10",
                "1.000e-9",
            ],
            &[
                "1.7976931348623157e308",
                "1.797693134862315700e308",
                "17976931348623157e292",
            ],
            &["0.1", "0.10000000000000000000", "1e-1", "100e-3"],
            &["2", "2.0", "2e0", "0.2e1", "20000000000000000000e-19"],
        ];
        for spelled in spellings {
            let decoded: Vec<_> = spelled
                .iter()
                .map(|n| {
                    let json = format!(r#"{{"version":2,"quaternion":[{n},0,0,0]}}"#);
                    decode(json.as_bytes()).map(|s| s.xyzw)
                })
                .collect();
            assert!(decoded[0].is_ok(), "{}: {:?}", spelled[0], decoded[0]);
            for (n, d) in spelled.iter().zip(&decoded) {
                assert_eq!(d, &decoded[0], "{n} decodes unlike {}", spelled[0]);
            }
        }
    }

    #[test]
    fn loopback_receive_and_occupied_port() {
        let socket = bind(0).unwrap();
        let addr = socket.local_addr().unwrap();
        assert!(addr.ip().is_loopback());
        // A second consumer cannot share or steal the port.
        assert!(bind(addr.port()).is_err());

        let source = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        source.send_to(b"bad JSON", addr).unwrap();
        source
            .send_to(br#"{"version":2,"quaternion":[2,0,0,2]}"#, addr)
            .unwrap();
        let mut buf = vec![0_u8; MAX_DATAGRAM + 1];
        let (len, _) = socket.recv_from(&mut buf).unwrap();
        assert!(decode(&buf[..len]).is_err());
        let (len, _) = socket.recv_from(&mut buf).unwrap();
        let h = std::f32::consts::FRAC_1_SQRT_2;
        assert_eq!(decode(&buf[..len]).unwrap().xyzw, [0.0, 0.0, h, h]);

        // Dropping the socket really releases the port.
        drop(socket);
        let _reclaimed = bind(addr.port()).unwrap();
    }

    /// A consumer that listens on every address owns the port too: the
    /// helper must not take its loopback traffic (Windows would let a
    /// specific-address bind do so), and a wildcard listener that comes
    /// after the helper does not take the helper's (Windows lets it bind,
    /// without the loopback; elsewhere it cannot bind at all).
    #[test]
    fn a_port_held_on_the_wildcard_address_is_occupied() {
        let owner = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = owner.local_addr().unwrap().port();
        assert!(bind(port).is_err(), "bound next to a wildcard owner");
        drop(owner);
        let mine = bind(port).unwrap();
        assert!(mine.local_addr().unwrap().ip().is_loopback());
        assert!(UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).is_err());

        let late = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).ok();
        let source = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        source
            .send_to(b"to the helper", (Ipv4Addr::LOCALHOST, port))
            .unwrap();
        let mut buf = [0_u8; 64];
        let (len, _) = mine.recv_from(&mut buf).expect("the helper got nothing");
        assert_eq!(&buf[..len], b"to the helper");
        if let Some(late) = late {
            late.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            assert!(
                late.recv_from(&mut buf).is_err(),
                "a later wildcard listener took the helper's traffic"
            );
        }
    }

    /// The endpoint table finds a wildcard owner, and only that.
    #[cfg(windows)]
    #[test]
    fn the_endpoint_table_shows_a_wildcard_owner() {
        let owner = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = owner.local_addr().unwrap().port();
        assert!(wildcard_owner(port).unwrap());
        drop(owner);
        let loopback = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = loopback.local_addr().unwrap().port();
        assert!(!wildcard_owner(port).unwrap());
    }

    /// The stream's rules on a clock the test holds: the name kept while it
    /// lasts, and a sample after the stale delay taken as another stream's
    /// even when no tick came in between (its name is gone with the old one).
    #[test]
    fn a_sample_after_the_stale_delay_starts_another_stream() {
        let settings = crate::output::OscSettings {
            target: "127.0.0.1:9".into(),
            address: "/pose".into(),
            max_hz: 1000.0,
            smoothing: 0.0,
            recenter_on_start: false,
        };
        let mut out = Output::osc(&settings, Default::default()).unwrap();
        let sample = |device: Option<&str>| Sample {
            xyzw: [0.0, 0.0, 0.0, 1.0],
            device: device.map(Into::into),
        };
        let mut stream = Stream::default();
        let t = Instant::now();
        let ms = Duration::from_millis;

        stream.sample(sample(Some("A")), t, &mut out);
        stream.sample(sample(None), t + ms(1999), &mut out);
        assert_eq!(out.status().state, State::Receiving);
        assert_eq!(out.status().device.as_deref(), Some("A"), "one stream");
        // 2 s after the last sample, with no tick since.
        stream.sample(sample(None), t + ms(3999), &mut out);
        assert_eq!(out.status().state, State::Receiving);
        assert_eq!(out.status().device, None, "the name of the stream before");

        stream.sample(sample(Some("B")), t + ms(4100), &mut out);
        stream.tick(t + ms(6099), &mut out);
        assert_eq!(out.status().state, State::Receiving);
        stream.tick(t + ms(6100), &mut out);
        assert_eq!(out.status().state, State::Stale);
        assert_eq!(out.status().device, None);
        // Stale once: a later tick has nothing to end.
        stream.sample(sample(None), t + ms(9000), &mut out);
        assert_eq!(out.status().state, State::Receiving);
    }

    #[test]
    fn run_reports_an_occupied_port_as_fatal() {
        let owner = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = owner.local_addr().unwrap().port();
        let shutdown = Shutdown::new();
        let mut out = Output::stdio(shutdown.clone()).unwrap();
        let err = run(port, &mut out, &shutdown).unwrap_err();
        assert!(err.to_string().contains(&port.to_string()), "{err}");
    }
}
