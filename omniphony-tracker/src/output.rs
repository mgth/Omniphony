//! Where poses and status go: the line protocol on stdout (what the engine
//! reads) or OSC over UDP (standalone use).
//!
//! stdio protocol, one event per line, flushed per line:
//! - `P <x> <y> <z> <w>`: unit quaternion in the tracker's own sensor frame.
//! - `S <json>`: status object, emitted on every change (never per sample).

use std::io::Write as _;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use tracing::{info, warn};

use crate::lines::Lines;
use crate::pose::{Orientation, nlerp};
use crate::shutdown::Shutdown;

/// No valid sample for this long = `stale`.
pub const STALE_AFTER: Duration = Duration::from_secs(2);

/// Whether a sample at `now` resumes a stream that was silent for
/// [`STALE_AFTER`] or more since its `last` one: the poses on either side are
/// of two sessions, and the reader is told so (`stale`) before the new one,
/// even when the sample comes before the clock was next looked at.
pub fn resumes(last: Option<Instant>, now: Instant) -> bool {
    last.is_some_and(|last| now.duration_since(last) >= STALE_AFTER)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
// `scanning` / `connecting` are only reached by the `nx` source.
#[cfg_attr(not(feature = "nx"), allow(dead_code))]
pub enum State {
    Starting,
    Scanning,
    Connecting,
    Waiting,
    Receiving,
    Stale,
    Error,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Status {
    pub state: State,
    pub device: Option<String>,
    pub battery: Option<u8>,
    pub message: Option<String>,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            state: State::Starting,
            device: None,
            battery: None,
            message: None,
        }
    }
}

/// `P <x> <y> <z> <w>` (no newline). `Display` for `f32` is the shortest
/// round-trip decimal and never uses exponent notation.
pub fn pose_line(xyzw: [f32; 4]) -> String {
    let [x, y, z, w] = xyzw;
    format!("P {x} {y} {z} {w}")
}

/// `S <json>` (no newline).
pub fn status_line(status: &Status) -> String {
    // Serialising this struct cannot fail (no maps with non-string keys).
    let json = serde_json::to_string(status).unwrap_or_else(|_| "{}".into());
    format!("S {json}")
}

/// OSC output settings (standalone use).
pub struct OscSettings {
    pub target: String,
    pub address: String,
    pub max_hz: f64,
    pub smoothing: f32,
    pub recenter_on_start: bool,
}

pub struct Output {
    sink: Sink,
    status: Status,
    emitted: Option<Status>,
}

enum Sink {
    Stdio(Lines),
    Osc(Box<OscSink>),
}

struct OscSink {
    socket: UdpSocket,
    target: SocketAddr,
    address: String,
    min_interval: Duration,
    smoothing: f32,
    recenter: Arc<AtomicBool>,
    yaw_offset: f32,
    smoothed: Option<[f32; 4]>,
    last_send: Option<Instant>,
}

impl Output {
    pub fn stdio(shutdown: Shutdown) -> Result<Self> {
        Ok(Self {
            sink: Sink::Stdio(stdout_lines(shutdown)?),
            status: Status::default(),
            emitted: None,
        })
    }

    /// `recenter` is raised (by the caller's stdin reader) to set "forward =
    /// current heading".
    pub fn osc(settings: &OscSettings, recenter: Arc<AtomicBool>) -> Result<Self> {
        validate_osc_address(&settings.address)?;
        ensure!(
            (0.0..1.0).contains(&settings.smoothing),
            "the smoothing must be in [0, 1), not {}",
            settings.smoothing
        );
        let resolved = settings
            .target
            .to_socket_addrs()
            .with_context(|| format!("resolving OSC target {}", settings.target))?;
        let target = preferred_target(resolved)
            .with_context(|| format!("no socket address resolved for {}", settings.target))?;
        let bind: SocketAddr = if target.is_ipv4() {
            ([0, 0, 0, 0], 0).into()
        } else {
            (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
        };
        let socket = UdpSocket::bind(bind).context("binding UDP socket")?;
        if settings.recenter_on_start {
            recenter.store(true, Ordering::Relaxed);
        }
        info!(%target, address = %settings.address, "OSC output ready (x y z w floats)");
        Ok(Self {
            sink: Sink::Osc(Box::new(OscSink {
                socket,
                target,
                address: settings.address.clone(),
                min_interval: min_interval(settings.max_hz)?,
                smoothing: settings.smoothing,
                recenter,
                yaw_offset: 0.0,
                smoothed: None,
                last_send: None,
            })),
            status: Status::default(),
            emitted: None,
        })
    }

    // Only the `nx` source reads it back.
    #[cfg_attr(not(feature = "nx"), allow(dead_code))]
    pub fn status(&self) -> &Status {
        &self.status
    }

    /// Change the status; emits it only when it differs from the last one
    /// emitted.
    pub fn update(&mut self, f: impl FnOnce(&mut Status)) {
        f(&mut self.status);
        if self.emitted.as_ref() == Some(&self.status) {
            return;
        }
        let status = self.status.clone();
        match &mut self.sink {
            Sink::Stdio(lines) => lines.push((status_line(&status) + "\n").into(), false),
            Sink::Osc(osc) => {
                if status.state != State::Receiving {
                    osc.smoothed = None;
                }
                log_status(&status);
            }
        }
        self.emitted = Some(status);
    }

    /// Set the state (and message), keeping device and battery.
    pub fn set_state(&mut self, state: State, message: Option<String>) {
        self.update(|s| {
            s.state = state;
            s.message = message;
        });
    }

    /// One valid sample, `(x, y, z, w)` in the sensor frame.
    pub fn pose(&mut self, xyzw: [f32; 4]) {
        match &mut self.sink {
            Sink::Stdio(lines) => lines.push((pose_line(xyzw) + "\n").into(), true),
            Sink::Osc(osc) => osc.send(Orientation::from_xyzw(xyzw)),
        }
    }
}

/// The address to send to among those a target resolved to: the first IPv4
/// one, else the first. The engine listens on IPv4, and `localhost` usually
/// resolves to `::1` first.
fn preferred_target(resolved: impl IntoIterator<Item = SocketAddr>) -> Option<SocketAddr> {
    let mut first = None;
    for addr in resolved {
        if addr.is_ipv4() {
            return Some(addr);
        }
        first = first.or(Some(addr));
    }
    first
}

/// Shortest gap between two OSC sends for a rate cap of `max_hz` (positive and
/// finite; the CLI parser already refuses anything else).
fn min_interval(max_hz: f64) -> Result<Duration> {
    anyhow::ensure!(
        max_hz.is_finite() && max_hz > 0.0,
        "the OSC rate cap must be a positive number of Hz, not {max_hz}"
    );
    Duration::try_from_secs_f64(1.0 / max_hz)
        .with_context(|| format!("an OSC rate cap of {max_hz} Hz has no representable interval"))
}

/// Lines kept for an engine that pauses reading, and how long the last ones
/// may take to be written at the end.
const STDOUT_LINES: usize = 32;
const STDOUT_DRAIN: Duration = Duration::from_millis(250);

fn stdout_lines(shutdown: Shutdown) -> Result<Lines> {
    let write = |line: &[u8]| {
        let mut out = std::io::stdout().lock();
        out.write_all(line)?;
        out.flush()
    };
    Lines::spawn("stdout", STDOUT_LINES, write, move |e| {
        // The reader is gone (engine exited): nothing left to serve.
        if !shutdown.requested() {
            warn!("stdout closed ({e}) — shutting down");
            shutdown.request();
        }
    })
    .context("starting the output thread")
}

impl Drop for Output {
    fn drop(&mut self) {
        if let Sink::Stdio(lines) = &self.sink {
            lines.drain(STDOUT_DRAIN);
        }
    }
}

fn log_status(s: &Status) {
    let device = s.device.as_deref().unwrap_or("-");
    let battery = s
        .battery
        .map(|b| format!("{b}%"))
        .unwrap_or_else(|| "-".into());
    let message = s.message.as_deref().unwrap_or("");
    match s.state {
        State::Error | State::Stale => {
            warn!(state = ?s.state, device, battery, "{message}")
        }
        _ => info!(state = ?s.state, device, battery, "{message}"),
    }
}

impl OscSink {
    /// Recenter, smooth, rate-limit and send one orientation.
    fn send(&mut self, raw: Orientation) {
        if self.recenter.swap(false, Ordering::Relaxed) {
            self.yaw_offset = raw.yaw_deg;
            self.smoothed = None;
            info!(yaw_offset = self.yaw_offset, "recentered");
        }
        let centered = raw.with_yaw_offset(self.yaw_offset);
        let out = if self.smoothing > 0.0 {
            let next = match self.smoothed {
                Some(prev) => nlerp(prev, centered.quat, 1.0 - self.smoothing),
                None => centered.quat,
            };
            self.smoothed = Some(next);
            Orientation::from_quat(next[0], next[1], next[2], next[3])
        } else {
            centered
        };

        if self
            .last_send
            .is_none_or(|t| t.elapsed() >= self.min_interval)
        {
            self.last_send = Some(Instant::now());
            let message = osc_message(&self.address, out.xyzw());
            match rosc::encoder::encode(&rosc::OscPacket::Message(message)) {
                Ok(bytes) => {
                    if let Err(e) = self.socket.send_to(&bytes, self.target) {
                        warn!("OSC send failed: {e}");
                    }
                }
                Err(e) => warn!("OSC encode failed: {e}"),
            }
        }
    }
}

/// The OSC message: `<address> x y z w` (Android rotation-vector order; the
/// engine reads it as `from_quat(w, x, y, z)`).
pub fn osc_message(address: &str, xyzw: [f32; 4]) -> rosc::OscMessage {
    rosc::OscMessage {
        addr: address.to_string(),
        args: xyzw.into_iter().map(rosc::OscType::Float).collect(),
    }
}

fn validate_osc_address(address: &str) -> Result<()> {
    ensure!(
        address.starts_with('/') && !address.chars().any(|c| c.is_whitespace() || c == '\0'),
        "OSC address must start with / and contain no whitespace or NUL: {address:?}"
    );
    ensure!(address.len() <= 1024, "OSC address is too long");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sample_resumes_a_stream_from_the_stale_delay_on() {
        let t = Instant::now();
        assert!(!resumes(None, t), "the first sample resumes nothing");
        assert!(!resumes(
            Some(t),
            t + STALE_AFTER - Duration::from_millis(1)
        ));
        assert!(resumes(Some(t), t + STALE_AFTER));
        assert!(resumes(Some(t), t + STALE_AFTER * 3));
    }

    #[test]
    fn pose_line_is_four_plain_decimals_in_xyzw_order() {
        let h = std::f32::consts::FRAC_1_SQRT_2;
        assert_eq!(pose_line([0.0, 0.0, h, h]), "P 0 0 0.70710677 0.70710677");
        assert_eq!(pose_line([-0.5, 0.5, -0.5, 0.5]), "P -0.5 0.5 -0.5 0.5");
        // Tiny values must not switch to exponent notation.
        let line = pose_line([1e-7, 0.0, 0.0, 1.0]);
        assert!(!line.contains('e'), "{line}");
        let parsed: Vec<f32> = line[2..].split(' ').map(|v| v.parse().unwrap()).collect();
        assert_eq!(parsed, vec![1e-7, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn status_line_has_every_field_with_nulls() {
        assert_eq!(
            status_line(&Status::default()),
            r#"S {"state":"starting","device":null,"battery":null,"message":null}"#
        );
        let s = Status {
            state: State::Receiving,
            device: Some("nx \"tracker\"".into()),
            battery: Some(80),
            message: Some("ok".into()),
        };
        let line = status_line(&s);
        assert!(!line.contains('\n'));
        let v: serde_json::Value = serde_json::from_str(&line[2..]).unwrap();
        assert_eq!(v["state"], "receiving");
        assert_eq!(v["device"], "nx \"tracker\"");
        assert_eq!(v["battery"], 80);
        assert_eq!(v["message"], "ok");
    }

    #[test]
    fn every_state_serialises_to_the_contract_name() {
        let names = [
            (State::Starting, "starting"),
            (State::Scanning, "scanning"),
            (State::Connecting, "connecting"),
            (State::Waiting, "waiting"),
            (State::Receiving, "receiving"),
            (State::Stale, "stale"),
            (State::Error, "error"),
        ];
        for (state, name) in names {
            assert_eq!(serde_json::to_value(state).unwrap(), name);
        }
    }

    #[test]
    fn osc_message_is_xyzw_floats() {
        let m = osc_message("/gamerotationvector", [0.1, 0.2, 0.3, 0.5]);
        let bytes = rosc::encoder::encode(&rosc::OscPacket::Message(m)).unwrap();
        let (_, pkt) = rosc::decoder::decode_udp(&bytes).unwrap();
        let rosc::OscPacket::Message(m) = pkt else {
            panic!("expected a message")
        };
        assert_eq!(m.addr, "/gamerotationvector");
        let floats: Vec<f32> = m
            .args
            .iter()
            .map(|a| match a {
                rosc::OscType::Float(f) => *f,
                _ => f32::NAN,
            })
            .collect();
        assert_eq!(floats, vec![0.1, 0.2, 0.3, 0.5]);
    }

    #[test]
    fn osc_output_sends_to_target() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let settings = OscSettings {
            target: receiver.local_addr().unwrap().to_string(),
            address: "/test".into(),
            max_hz: 1000.0,
            smoothing: 0.0,
            recenter_on_start: false,
        };
        let mut out = Output::osc(&settings, Arc::new(AtomicBool::new(false))).unwrap();
        out.pose([0.0, 0.0, 0.0, 1.0]);
        let mut buf = [0_u8; 256];
        let (len, _) = receiver.recv_from(&mut buf).unwrap();
        let (_, pkt) = rosc::decoder::decode_udp(&buf[..len]).unwrap();
        let rosc::OscPacket::Message(m) = pkt else {
            panic!("expected a message")
        };
        assert_eq!(m.addr, "/test");
        assert_eq!(m.args.len(), 4);
    }

    #[test]
    fn a_dual_stack_target_is_reached_over_ipv4() {
        let v6: SocketAddr = "[::1]:9000".parse().unwrap();
        let other_v6: SocketAddr = "[::2]:9000".parse().unwrap();
        let v4: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        assert_eq!(preferred_target([v6, v4]), Some(v4));
        assert_eq!(preferred_target([v4, v6]), Some(v4));
        assert_eq!(preferred_target([v6, other_v6]), Some(v6));
        assert_eq!(preferred_target([]), None);
    }

    #[test]
    fn a_fractional_rate_cap_keeps_its_interval() {
        assert_eq!(min_interval(0.5).unwrap(), Duration::from_secs(2));
        assert_eq!(
            min_interval(60.0).unwrap(),
            Duration::from_secs_f64(1.0 / 60.0)
        );
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, 1e-300] {
            assert!(min_interval(bad).is_err(), "{bad} must be refused");
        }
        assert_eq!(crate::cli::parse_max_hz("0.5"), Ok(0.5));
        for bad in ["0", "-2", "nan", "inf", "1e-300", "fast"] {
            assert!(
                crate::cli::parse_max_hz(bad).is_err(),
                "{bad} must be refused"
            );
        }
    }

    #[test]
    fn osc_address_is_validated() {
        assert!(validate_osc_address("/gamerotationvector").is_ok());
        assert!(validate_osc_address("gamerotationvector").is_err());
        assert!(validate_osc_address("/a b").is_err());
    }
}
