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
struct Wire {
    version: u32,
    quaternion: [f64; 4],
    // A non-string device must not cost the pose: read it loosely.
    #[serde(default)]
    device: Option<serde_json::Value>,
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
    let wire: Wire = serde_json::from_slice(bytes).map_err(|_| "invalid telemetry JSON")?;
    if wire.version != 2 {
        return Err("unsupported telemetry version (expected 2)");
    }
    if wire.quaternion.iter().any(|v| !v.is_finite()) {
        return Err("quaternion must contain finite numbers");
    }
    let norm = wire.quaternion.iter().fold(0.0_f64, |n, v| n.hypot(*v));
    if !norm.is_finite() || norm < 1e-9 {
        return Err("degenerate quaternion");
    }
    let [w, x, y, z] = wire.quaternion.map(|v| (v / norm) as f32);
    let device = match wire.device {
        Some(serde_json::Value::String(s)) => Some(s.chars().take(MAX_DEVICE_CHARS).collect()),
        _ => None,
    };
    Ok(Sample {
        xyzw: [x, y, z, w],
        device,
    })
}

/// Bind the loopback input. No `SO_REUSEADDR`: if another consumer owns the
/// port, fail clearly rather than share or steal it.
pub fn bind(port: u16) -> std::io::Result<UdpSocket> {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, port))?;
    socket.set_read_timeout(Some(POLL))?;
    Ok(socket)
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

    while !shutdown.requested() {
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
        stream.tick(Instant::now(), out);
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
        out.pose(sample.xyzw);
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
