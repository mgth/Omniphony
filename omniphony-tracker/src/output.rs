//! Where poses and status go: the line protocol on stdout (what the engine
//! reads) or OSC over UDP (standalone use).
//!
//! stdio protocol, one event per line, flushed per line:
//! - `P <x> <y> <z> <w>`: unit quaternion in the tracker's own sensor frame.
//! - `S <json>`: status object, emitted on every change (never per sample).

use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use tracing::{debug, info, warn};

use crate::lines::{Kind, Lines};
use crate::pose::{Orientation, nlerp};
use crate::shutdown::Shutdown;

/// Largest OSC smoothing factor. Each sample moves the output by
/// `1 - smoothing` of the way: at this factor a turn already takes about
/// ten thousand samples (a minute or more) to show, and a range that stops
/// short of 1 keeps every accepted factor one whose steps the filter's `f64`
/// state can add up.
pub const MAX_SMOOTHING: f64 = 0.9999;

/// No valid sample for this long = `stale`.
pub const STALE_AFTER: Duration = Duration::from_secs(2);

/// Whether a sample at `now` resumes a stream that was silent for
/// [`STALE_AFTER`] or more since its `last` one: the poses on either side are
/// of two sessions, and the reader is told so (`stale`) before the new one,
/// even when the sample comes before the clock was next looked at.
pub fn resumes(last: Option<Instant>, now: Instant) -> bool {
    last.is_some_and(|last| now.duration_since(last) >= STALE_AFTER)
}

/// A request to recenter (Enter, or `--recenter-on-start`) and when it was
/// made: a request made after a stream went silent is the next stream's,
/// even when the helper notices the silence later.
pub struct Recenter {
    epoch: Instant,
    /// Nanoseconds from `epoch` to the latest request, plus one; 0 = none.
    asked: AtomicU64,
}

impl Default for Recenter {
    fn default() -> Self {
        Self {
            epoch: Instant::now(),
            asked: AtomicU64::new(0),
        }
    }
}

impl Recenter {
    /// Ask now.
    pub fn ask(&self) {
        self.ask_at(Instant::now());
    }

    fn ask_at(&self, at: Instant) {
        self.asked.store(self.code(at), Ordering::Relaxed);
    }

    fn code(&self, at: Instant) -> u64 {
        let nanos = at.saturating_duration_since(self.epoch).as_nanos();
        u64::try_from(nanos).unwrap_or(u64::MAX - 1) + 1
    }

    /// When the request still open was made.
    fn asked(&self) -> Option<Instant> {
        match self.asked.load(Ordering::Relaxed) {
            0 => None,
            code => Some(self.epoch + Duration::from_nanos(code - 1)),
        }
    }

    /// Close the request made `at`, unless a newer one replaced it.
    fn done(&self, at: Instant) {
        let _ = self
            .asked
            .compare_exchange(self.code(at), 0, Ordering::Relaxed, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
// `scanning` / `connecting` are only reached by the `nx` source.
#[cfg_attr(not(all(feature = "nx", target_os = "linux")), allow(dead_code))]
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
    pub smoothing: f64,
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
    smoothing: f64,
    recenter: Arc<Recenter>,
    yaw_offset: f32,
    /// The filter's state, kept at a precision the steps of a factor close
    /// to 1 do not round away (the wire's `f32` would freeze it).
    smoothed: Option<[f64; 4]>,
    /// The latest orientation the rate cap held back: sent when the
    /// interval is over, also if no other sample comes.
    pending: Option<Orientation>,
    /// The latest sample as received, while its stream lasts: the heading
    /// a recenter takes, when Enter is pressed and not at the next sample.
    latest_raw: Option<Orientation>,
    /// When `latest_raw` came.
    latest_at: Option<Instant>,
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

    /// `recenter` is asked (by the caller's stdin reader) to set "forward =
    /// current heading".
    pub fn osc(settings: &OscSettings, recenter: Arc<Recenter>) -> Result<Self> {
        validate_osc_address(&settings.address)?;
        ensure!(
            (0.0..=MAX_SMOOTHING).contains(&settings.smoothing),
            "the smoothing must be in [0, {MAX_SMOOTHING}], not {}",
            settings.smoothing
        );
        let resolved = settings
            .target
            .to_socket_addrs()
            .with_context(|| format!("resolving OSC target {}", settings.target))?;
        let target = preferred_target(resolved)
            .with_context(|| format!("no socket address resolved for {}", settings.target))?;
        // Port 0 is "any port" to a bind; nothing can be sent to it.
        ensure!(
            target.port() != 0,
            "the OSC target {} has no port to send to (port 0)",
            settings.target
        );
        let bind: SocketAddr = if target.is_ipv4() {
            ([0, 0, 0, 0], 0).into()
        } else {
            (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
        };
        let socket = UdpSocket::bind(bind).context("binding UDP socket")?;
        if target.is_ipv4() {
            // A broadcast target is refused (`EACCES`) without it; any
            // other target is unaffected.
            socket
                .set_broadcast(true)
                .context("allowing broadcast on the UDP socket")?;
        }
        if settings.recenter_on_start {
            recenter.ask();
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
                pending: None,
                latest_raw: None,
                latest_at: None,
                last_send: None,
            })),
            status: Status::default(),
            emitted: None,
        })
    }

    // Only the `nx` source reads it back.
    #[cfg_attr(not(all(feature = "nx", target_os = "linux")), allow(dead_code))]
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
            Sink::Stdio(lines) => {
                // Every state but `receiving` ends a stream of poses: the
                // reader must see one between two streams (`lines::Kind`).
                let kind = if status.state == State::Receiving {
                    Kind::State
                } else {
                    Kind::Boundary
                };
                lines.push((status_line(&status) + "\n").into(), kind);
            }
            Sink::Osc(osc) => {
                if status.state != State::Receiving {
                    // Enter pressed during the stream takes its last
                    // sample, not the next stream's first; pressed after
                    // the stream went silent, it waits for the next one.
                    osc.recenter_if_asked();
                    // The stream is over: its filter and the pose it still
                    // owed are not the next one's.
                    osc.smoothed = None;
                    osc.pending = None;
                    osc.latest_raw = None;
                    osc.latest_at = None;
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

    /// One valid sample, `(x, y, z, w)` in the sensor frame, that came
    /// `now`: the same instant the source judges its stream's silence on,
    /// so a recenter is judged against the same boundary.
    pub fn pose_at(&mut self, xyzw: [f32; 4], now: Instant) {
        match &mut self.sink {
            Sink::Stdio(lines) => lines.push((pose_line(xyzw) + "\n").into(), Kind::Sample),
            Sink::Osc(osc) => osc.send(Orientation::from_xyzw(xyzw), now),
        }
    }

    /// The clock moved: apply a recenter asked meanwhile, and send the pose
    /// the OSC rate cap held back if its interval is over. The source calls
    /// it between samples.
    pub fn tick(&mut self, now: Instant) {
        if let Sink::Osc(osc) = &mut self.sink {
            osc.recenter_if_asked();
            osc.flush(now);
        }
    }

    /// How long from `now` until a held-back pose may be sent: how soon the
    /// source should call [`tick`](Self::tick) again. `None` when nothing
    /// waits.
    pub fn pending_due(&self, now: Instant) -> Option<Duration> {
        match &self.sink {
            Sink::Stdio(_) => None,
            Sink::Osc(osc) => osc.pending.map(|_| osc.until_next_send(now)),
        }
    }
}

/// The address to send to among those a target resolved to: the first IPv4
/// one, else the first. The engine listens on IPv4, and `localhost` usually
/// resolves to `::1` first. An IPv4-mapped IPv6 address (`::ffff:a.b.c.d`)
/// is that IPv4 address: it is sent to from an IPv4 socket (with broadcast
/// allowed), which every system can do, where an IPv6 socket may not reach
/// it (Windows) nor be allowed a broadcast.
fn preferred_target(resolved: impl IntoIterator<Item = SocketAddr>) -> Option<SocketAddr> {
    let mut first = None;
    for addr in resolved {
        let addr = match addr {
            SocketAddr::V6(v6) => v6
                .ip()
                .to_ipv4_mapped()
                .map_or(addr, |v4| SocketAddr::from((v4, v6.port()))),
            v4 => v4,
        };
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
    // A reader that pauses (a full pipe, nonblocking or not) is waited for
    // on this thread, the queue dropping the oldest poses meanwhile; only a
    // stream that will take nothing more ends the writing.
    let write = |line: &[u8]| crate::pipe::write_all(crate::pipe::Stream::Stdout, line);
    Lines::spawn("stdout", STDOUT_LINES, write, move |e| {
        if crate::pipe::reader_is_gone(&e) {
            // The reader is gone (engine exited): nothing left to serve.
            if !shutdown.requested() {
                warn!("stdout closed ({e}) — shutting down");
                shutdown.request();
            }
        } else {
            // The protocol cannot be written (a full disk, a device that
            // refuses it): a failure, not an orderly end.
            tracing::error!("cannot write to stdout: {e}");
            shutdown.fail();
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
    /// Recenter and smooth one orientation, and send it, now or when the
    /// rate cap allows.
    fn send(&mut self, raw: Orientation, now: Instant) {
        // Enter pressed before this sample took the heading of the one
        // before (the head may have turned since). One that sample could
        // not serve (none yet, a request made once its stream went silent,
        // a vertical head) takes this one, if it has a heading.
        self.recenter_if_asked();
        if let Some(asked) = self.recenter.asked()
            && self.recenter_on(raw)
        {
            self.recenter.done(asked);
        }
        self.latest_raw = Some(raw);
        self.latest_at = Some(now);
        let out = self.shape(raw);
        // The latest replaces one still held back: the receiver gets where
        // the head is, not where it was.
        self.pending = Some(out);
        self.flush(now);
    }

    /// A recenter asked for (Enter) takes the latest sample of the current
    /// stream as forward, and the pose due for sending becomes that sample,
    /// recentered. It waits (for the next sample) when there is no sample
    /// yet, when it was asked [`STALE_AFTER`] or more after that sample (the
    /// stream was over by then, whenever the helper notices), or when that
    /// sample has no heading (a vertical head).
    fn recenter_if_asked(&mut self) {
        let (Some(raw), Some(at), Some(asked)) =
            (self.latest_raw, self.latest_at, self.recenter.asked())
        else {
            return;
        };
        if asked.saturating_duration_since(at) >= STALE_AFTER {
            return;
        }
        if self.recenter_on(raw) {
            self.recenter.done(asked);
            self.pending = Some(self.shape(raw));
        }
    }

    /// Take `raw`'s heading as forward; `false` (nothing changed) when it
    /// has none.
    fn recenter_on(&mut self, raw: Orientation) -> bool {
        let Some(heading) = raw.heading_deg() else {
            debug!(pitch = raw.pitch_deg, "no heading to recenter on: waiting");
            return false;
        };
        self.yaw_offset = heading;
        self.smoothed = None;
        info!(yaw_offset = self.yaw_offset, "recentered");
        true
    }

    /// One sample recentered, then smoothed.
    fn shape(&mut self, raw: Orientation) -> Orientation {
        let centered = raw.with_yaw_offset(self.yaw_offset);
        if self.smoothing > 0.0 {
            let target = centered.quat.map(f64::from);
            let next = match self.smoothed {
                Some(prev) => nlerp(prev, target, 1.0 - self.smoothing),
                None => target,
            };
            self.smoothed = Some(next);
            let [w, x, y, z] = next.map(|v| v as f32);
            Orientation::from_quat(w, x, y, z)
        } else {
            centered
        }
    }

    /// How long from `now` until the next send may go: the rest of the
    /// rate cap's interval since the last one (zero before the first).
    ///
    /// Counted in durations, never as an `Instant`: the interval is the
    /// user's, and one that `Duration` holds (a cap of 1e-19 Hz) would
    /// overflow the clock added to a time. The last send may also be later
    /// than `now` (it is when the send was done; `now` is the sample's).
    fn until_next_send(&self, now: Instant) -> Duration {
        let Some(sent) = self.last_send else {
            return Duration::ZERO;
        };
        match sent.checked_duration_since(now) {
            Some(ahead) => self.min_interval.saturating_add(ahead),
            None => self.min_interval.saturating_sub(now.duration_since(sent)),
        }
    }

    /// Send the pending orientation if the rate cap's interval is over.
    fn flush(&mut self, now: Instant) {
        if !self.until_next_send(now).is_zero() {
            return;
        }
        let Some(out) = self.pending.take() else {
            return;
        };
        let message = osc_message(&self.address, out.xyzw());
        match rosc::encoder::encode(&rosc::OscPacket::Message(message)) {
            Ok(bytes) => {
                if let Err(e) = self.socket.send_to(&bytes, self.target) {
                    warn!("OSC send failed: {e}");
                }
            }
            Err(e) => warn!("OSC encode failed: {e}"),
        }
        // The interval runs from when the send was done, not from the
        // sample's time: a send that was late (the thread not scheduled, a
        // slow socket) must not let the next one follow at once. `now` is
        // never later than the clock in use; it can be in tests, which set
        // their own times.
        self.last_send = Some(now.max(Instant::now()));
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

/// The address must name one OSC method: `/`-separated parts of printable
/// ASCII, without the characters the OSC address patterns reserve
/// (`rosc`'s validator, the one a receiver built on it dispatches with).
/// A conforming receiver could not route anything else to the method asked.
fn validate_osc_address(address: &str) -> Result<()> {
    ensure!(address.len() <= 1024, "OSC address is too long");
    ensure!(
        rosc::address::verify_address(address).is_ok(),
        "{address:?} is not an OSC address: it must start with / and each part \
         be printable ASCII without space or any of # * , / ? [ ] {{ }}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sample_resumes_a_stream_from_the_stale_delay_on() {
        let t = later();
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
        let mut out = Output::osc(&settings, Default::default()).unwrap();
        out.pose_at([0.0, 0.0, 0.0, 1.0], Instant::now());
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
        // An IPv4-mapped address is its IPv4 address, wherever it comes.
        let mapped: SocketAddr = "[::ffff:127.0.0.1]:9000".parse().unwrap();
        assert_eq!(preferred_target([mapped]), Some(v4));
        assert_eq!(preferred_target([v6, mapped]), Some(v4));
    }

    /// A target written as an IPv4-mapped IPv6 address is reached over
    /// IPv4: a pose arrives at an IPv4 receiver, and a mapped broadcast
    /// address may be sent to.
    #[test]
    fn an_ipv4_mapped_target_is_sent_to_over_ipv4() {
        let (receiver, _) = receiver();
        let port = receiver.local_addr().unwrap().port();
        let mut out = Output::osc(
            &settings(&format!("[::ffff:127.0.0.1]:{port}"), 1000.0, 0.0),
            Default::default(),
        )
        .unwrap();
        out.pose_at([0.0, 0.0, 0.0, 1.0], Instant::now());
        assert_eq!(received(&receiver), Some([0.0, 0.0, 0.0, 1.0]));

        let out = Output::osc(
            &settings("[::ffff:127.255.255.255]:9", 60.0, 0.0),
            Default::default(),
        )
        .unwrap();
        let Sink::Osc(osc) = &out.sink else {
            panic!("an OSC sink")
        };
        assert!(osc.target.is_ipv4(), "{}", osc.target);
        assert!(osc.socket.broadcast().unwrap());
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
        for good in ["/gamerotationvector", "/a/b", "/head-1/pose_2", "/a.b"] {
            assert!(validate_osc_address(good).is_ok(), "{good}");
        }
        for bad in [
            "gamerotationvector",
            "",
            "/",
            "/a b",
            "/a/",
            "//a",
            "/t\u{ea}te",
            "/pose#1",
            "/pose*",
            "/a?",
            "/a,b",
            "/a[0]",
            "/a{b}",
            "/a\0",
            "/a\tb",
        ] {
            assert!(validate_osc_address(bad).is_err(), "{bad:?}");
        }
        assert!(validate_osc_address(&format!("/{}", "a".repeat(1023))).is_ok());
        assert!(validate_osc_address(&format!("/{}", "a".repeat(1024))).is_err());
        // Refused at setup, before anything is sent.
        let mut settings = settings("127.0.0.1:9", 60.0, 0.0);
        settings.address = "/pose#1".into();
        assert!(Output::osc(&settings, Default::default()).is_err());
    }

    /// A base time for tests that set their own times: ahead of the clock
    /// for the whole test, so that a time the sink takes from the clock
    /// (when a send was done) never overtakes the test's own.
    fn later() -> Instant {
        Instant::now() + Duration::from_secs(3600)
    }

    fn settings(target: &str, max_hz: f64, smoothing: f64) -> OscSettings {
        OscSettings {
            target: target.into(),
            address: "/pose".into(),
            max_hz,
            smoothing,
            recenter_on_start: false,
        }
    }

    fn receiver() -> (UdpSocket, String) {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let target = receiver.local_addr().unwrap().to_string();
        (receiver, target)
    }

    /// The next quaternion received, `(x, y, z, w)`; `None` when nothing
    /// comes.
    fn received(receiver: &UdpSocket) -> Option<[f32; 4]> {
        let mut buf = [0_u8; 256];
        let (len, _) = receiver.recv_from(&mut buf).ok()?;
        let (_, rosc::OscPacket::Message(m)) = rosc::decoder::decode_udp(&buf[..len]).unwrap()
        else {
            panic!("expected a message")
        };
        let floats: Vec<f32> = m
            .args
            .iter()
            .map(|a| match a {
                rosc::OscType::Float(f) => *f,
                _ => f32::NAN,
            })
            .collect();
        Some(floats.try_into().unwrap())
    }

    #[test]
    fn a_target_without_a_port_is_refused() {
        for target in ["127.0.0.1:0", "[::1]:0", "localhost:0"] {
            let error = Output::osc(&settings(target, 60.0, 0.0), Default::default())
                .err()
                .unwrap_or_else(|| panic!("{target} was accepted"));
            assert!(format!("{error:#}").contains("port 0"), "{error:#}");
        }
        assert!(Output::osc(&settings("127.0.0.1:9", 60.0, 0.0), Default::default()).is_ok());
    }

    /// The rate cap holds a pose back, it does not lose it: the latest one
    /// is sent when the interval is over, with no other sample to trigger
    /// it, a recenter asked meanwhile included. A stream that ended owes
    /// nothing.
    #[test]
    fn the_latest_pose_held_back_is_sent_when_the_interval_is_over() {
        let (receiver, target) = receiver();
        let recenter = Arc::new(Recenter::default());
        let mut out = Output::osc(&settings(&target, 2.0, 0.0), Arc::clone(&recenter)).unwrap();
        let ms = Duration::from_millis;
        let h = std::f32::consts::FRAC_1_SQRT_2;
        let turned = [0.0, 0.0, h, h]; // 90 degrees of yaw
        let front = [0.0, 0.0, 0.0, 1.0];
        let near =
            |got: [f32; 4], want: [f32; 4]| got.iter().zip(want).all(|(g, w)| (g - w).abs() < 1e-5);
        let t = later();
        out.update(|s| s.state = State::Receiving);
        out.pose_at(turned, t);
        assert!(near(received(&receiver).unwrap(), turned));
        assert_eq!(out.pending_due(t), None);

        // Enter, then one more sample inside the interval.
        recenter.ask_at(t + ms(50));
        out.pose_at(turned, t + ms(100));
        assert_eq!(out.pending_due(t + ms(100)), Some(ms(400)));
        out.tick(t + ms(499));
        assert_eq!(received(&receiver), None, "sent before its interval");
        out.tick(t + ms(500));
        assert!(
            near(received(&receiver).unwrap(), front),
            "the recentered pose"
        );
        assert_eq!(out.pending_due(t + ms(500)), None);
        out.tick(t + ms(2000));
        assert_eq!(received(&receiver), None, "sent twice");

        // The last movement of a burst is the one sent.
        out.pose_at(front, t + ms(1000));
        received(&receiver).unwrap();
        out.pose_at(front, t + ms(1100));
        out.pose_at(turned, t + ms(1200));
        out.tick(t + ms(1500));
        // (Recentered on `turned`: it reads as the front, `front` as a
        // quarter turn the other way.)
        let last = received(&receiver).unwrap();
        assert!(near(last, front), "{last:?}");

        // A stream that ended owes nothing to the next one.
        out.pose_at(front, t + ms(1600));
        assert!(out.pending_due(t + ms(1600)).is_some());
        out.set_state(State::Stale, None);
        assert_eq!(out.pending_due(t + ms(1600)), None);
        out.tick(t + ms(5000));
        assert_eq!(received(&receiver), None);
    }

    /// At the largest smoothing, a turn so small that each step is below
    /// the wire's precision still turns the head: the steps add up in the
    /// filter. Past that largest factor, the setting is refused.
    #[test]
    fn steps_too_small_for_the_wire_still_add_up() {
        let (receiver, target) = receiver();
        let mut out =
            Output::osc(&settings(&target, 1e6, MAX_SMOOTHING), Default::default()).unwrap();
        out.update(|s| s.state = State::Receiving);
        let start = [0.5, 0.5, 0.5, 0.5];
        // A hundredth of a degree about the sensor's Z axis from `start`:
        // each step is about 4e-9, below an `f32`'s 3e-8 around 0.5.
        let turn = Orientation::from_quat(0.5, 0.5, 0.5, 0.5).with_yaw_offset(-0.01);
        let t = later();
        out.pose_at(start, t);
        assert_eq!(received(&receiver), Some(start));
        let mut last = start;
        for n in 1..=20_000_u32 {
            out.pose_at(turn.xyzw(), t + Duration::from_millis(u64::from(n)));
            last = received(&receiver).unwrap();
        }
        assert_ne!(last, start, "the orientation froze");
        let moved = |q: [f32; 4]| q.iter().zip(start).map(|(a, b)| (a - b).abs()).sum::<f32>();
        assert!(moved(last) < moved(turn.xyzw()), "it overshot");
        // The whole documented range parses, and is used as given.
        assert_eq!(
            crate::cli::parse_smoothing(&MAX_SMOOTHING.to_string()),
            Ok(MAX_SMOOTHING)
        );
        for refused in [MAX_SMOOTHING.next_up(), 0.9999999999999999, 1.0, -1e-300] {
            assert!(
                Output::osc(&settings(&target, 60.0, refused), Default::default()).is_err(),
                "{refused}"
            );
        }
    }

    /// Enter takes the heading the head had when it was pressed, not the
    /// one of the next sample: a turn made after it shows. The pose due for
    /// sending is recentered at once, sent when the rate cap allows, with
    /// no other sample needed. Before the first sample of a stream, Enter
    /// waits for it.
    #[test]
    fn enter_takes_the_heading_of_its_moment() {
        let (receiver, target) = receiver();
        let recenter = Arc::new(Recenter::default());
        let mut out = Output::osc(&settings(&target, 2.0, 0.0), Arc::clone(&recenter)).unwrap();
        let ms = Duration::from_millis;
        let yaw = |deg: f32| Orientation::from_quat(1.0, 0.0, 0.0, 0.0).with_yaw_offset(-deg);
        let yaw_of = |xyzw: [f32; 4]| Orientation::from_xyzw(xyzw).yaw_deg;
        let near = |got: f32, want: f32| (got - want).abs() < 1e-3;
        let t = later();
        out.update(|s| s.state = State::Receiving);

        // Facing 90 degrees, Enter, then a turn to 120 degrees.
        out.pose_at(yaw(90.0).xyzw(), t);
        assert!(near(yaw_of(received(&receiver).unwrap()), 90.0));
        recenter.ask_at(t + ms(5));
        out.tick(t + ms(10));
        out.pose_at(yaw(120.0).xyzw(), t + ms(600));
        let sent = yaw_of(received(&receiver).unwrap());
        assert!(near(sent, 30.0), "the turn after Enter was lost: {sent}");

        // A pose held back by the rate cap is recentered before it is sent,
        // and sent without another sample.
        out.pose_at(yaw(45.0).xyzw(), t + ms(700));
        assert_eq!(received(&receiver), None, "sent inside the interval");
        recenter.ask_at(t + ms(750));
        out.tick(t + ms(800));
        assert_eq!(received(&receiver), None, "sent inside the interval");
        out.tick(t + ms(1100));
        let sent = yaw_of(received(&receiver).unwrap());
        assert!(
            near(sent, 0.0),
            "the pending pose was not recentered: {sent}"
        );

        // Enter just before the stream ends takes its last sample (45
        // degrees), not the next stream's first.
        recenter.ask_at(t + ms(2690));
        out.set_state(State::Stale, None);
        out.update(|s| s.state = State::Receiving);
        out.pose_at(yaw(55.0).xyzw(), t + ms(2000));
        let sent = yaw_of(received(&receiver).unwrap());
        assert!(near(sent, 10.0), "{sent}");

        // Once the stream is over, Enter waits for the next one's first
        // sample.
        out.set_state(State::Stale, None);
        recenter.ask_at(t + ms(4000));
        out.tick(t + ms(5000));
        assert_eq!(received(&receiver), None);
        out.update(|s| s.state = State::Receiving);
        out.pose_at(yaw(-60.0).xyzw(), t + ms(6000));
        let sent = yaw_of(received(&receiver).unwrap());
        assert!(near(sent, 0.0), "{sent}");
    }

    /// Enter pressed once the stream went silent ([`STALE_AFTER`] after its
    /// last sample) is the next stream's, also when the helper notices the
    /// silence only later (its clock or its state): the next stream's first
    /// sample is forward.
    #[test]
    fn enter_after_the_silence_waits_for_the_next_stream() {
        let (receiver, target) = receiver();
        let recenter = Arc::new(Recenter::default());
        let mut out = Output::osc(&settings(&target, 1000.0, 0.0), Arc::clone(&recenter)).unwrap();
        let ms = Duration::from_millis;
        let yaw = |deg: f32| Orientation::from_quat(1.0, 0.0, 0.0, 0.0).with_yaw_offset(-deg);
        let yaw_of = |xyzw: [f32; 4]| Orientation::from_xyzw(xyzw).yaw_deg;
        let near = |got: f32, want: f32| (got - want).abs() < 1e-3;
        let t = later();
        out.update(|s| s.state = State::Receiving);
        out.pose_at(yaw(90.0).xyzw(), t);
        received(&receiver).unwrap();
        // Pressed 2.01 s after the last sample; the silence is noticed at
        // 2.08 s, by the clock, then by the state.
        recenter.ask_at(t + STALE_AFTER + ms(10));
        out.tick(t + ms(2080));
        out.set_state(State::Stale, None);
        out.update(|s| s.state = State::Receiving);
        out.pose_at(yaw(120.0).xyzw(), t + ms(3000));
        let sent = yaw_of(received(&receiver).unwrap());
        assert!(near(sent, 0.0), "the old stream took it: {sent}");

        // The same when the next sample comes before the silence was
        // noticed at all.
        recenter.ask_at(t + ms(3000) + STALE_AFTER);
        out.pose_at(yaw(150.0).xyzw(), t + ms(5500));
        let sent = yaw_of(received(&receiver).unwrap());
        assert!(near(sent, 0.0), "the old stream took it: {sent}");
    }

    /// A head straight up or down has no heading: a recenter asked then
    /// waits for a sample that has one, instead of taking a yaw that is
    /// rounding noise (it read as 180 degrees). The same for a recenter
    /// asked at start.
    #[test]
    fn a_vertical_head_defers_the_recenter() {
        let pitched = |yaw: f32, pitch: f32| {
            let half = pitch.to_radians() * 0.5;
            Orientation::from_quat(half.cos(), half.sin(), 0.0, 0.0).with_yaw_offset(-yaw)
        };
        let yaw_of = |xyzw: [f32; 4]| Orientation::from_xyzw(xyzw).yaw_deg;
        let near = |got: f32, want: f32| (got - want).abs() < 1e-2;
        let ms = Duration::from_millis;
        for pitch in [90.0, -90.0] {
            let (asked, target) = receiver();
            let recenter = Arc::new(Recenter::default());
            let mut out =
                Output::osc(&settings(&target, 1000.0, 0.0), Arc::clone(&recenter)).unwrap();
            let t = later();
            out.update(|s| s.state = State::Receiving);
            out.pose_at(pitched(0.0, 0.0).xyzw(), t);
            received(&asked).unwrap();
            out.pose_at(pitched(0.0, pitch).xyzw(), t + ms(10));
            received(&asked).unwrap();
            recenter.ask_at(t + ms(15));
            out.tick(t + ms(20));
            // Upright again, turned 40 degrees: that is forward now.
            out.pose_at(pitched(40.0, 0.0).xyzw(), t + ms(30));
            let sent = yaw_of(received(&asked).unwrap());
            assert!(near(sent, 0.0), "pitch {pitch}: {sent}");
            out.pose_at(pitched(70.0, 0.0).xyzw(), t + ms(40));
            let sent = yaw_of(received(&asked).unwrap());
            assert!(near(sent, 30.0), "pitch {pitch}: {sent}");

            // At start, with the first samples vertical.
            let (on_start_rx, target) = receiver();
            let mut on_start = settings(&target, 1000.0, 0.0);
            on_start.recenter_on_start = true;
            let mut out = Output::osc(&on_start, Default::default()).unwrap();
            out.update(|s| s.state = State::Receiving);
            out.pose_at(pitched(25.0, pitch).xyzw(), t);
            received(&on_start_rx).unwrap();
            out.pose_at(pitched(-50.0, 0.0).xyzw(), t + ms(10));
            let sent = yaw_of(received(&on_start_rx).unwrap());
            assert!(near(sent, 0.0), "pitch {pitch}, at start: {sent}");
        }
    }

    /// Any rate cap the setting accepts, down to an interval the clock
    /// cannot add to a time, holds a pose back without overflowing: the
    /// first pose is sent, the next one waits, and nothing panics.
    #[test]
    fn the_slowest_accepted_rate_cap_does_not_overflow_the_clock() {
        // 6e-20 Hz is close to the slowest cap accepted (an interval of
        // about 1.7e19 s, near `Duration::MAX`); slower ones are refused at
        // setup.
        for max_hz in [1e-19, 6e-20, 1e-12] {
            let interval = min_interval(max_hz).expect("an accepted cap");
            let (receiver, target) = receiver();
            let mut out = Output::osc(&settings(&target, max_hz, 0.0), Default::default()).unwrap();
            let t = later();
            out.update(|s| s.state = State::Receiving);
            out.pose_at([0.0, 0.0, 0.0, 1.0], t);
            assert!(received(&receiver).is_some(), "{max_hz}: first pose");
            out.tick(t + Duration::from_secs(1));
            out.pose_at([0.0, 0.0, 1.0, 0.0], t + Duration::from_secs(2));
            out.tick(t + Duration::from_secs(3));
            assert_eq!(
                received(&receiver),
                None,
                "{max_hz}: sent inside the interval"
            );
            let due = out.pending_due(t + Duration::from_secs(3)).unwrap();
            assert!(
                due > Duration::from_secs(3600),
                "{max_hz} ({interval:?}): due in {due:?}"
            );
        }
        assert!(min_interval(5e-20).is_err(), "past `Duration::MAX`");
    }

    /// The rate cap's interval runs from when a send was done: a send that
    /// left late (its sample was read 350 ms before) does not let the next
    /// sample follow it at once, though the samples are an interval apart.
    #[test]
    fn the_interval_runs_from_the_late_send() {
        let (receiver, target) = receiver();
        let mut out = Output::osc(&settings(&target, 5.0, 0.0), Default::default()).unwrap();
        let ms = Duration::from_millis;
        let read = Instant::now().checked_sub(ms(350)).unwrap();
        out.update(|s| s.state = State::Receiving);
        out.pose_at([0.0, 0.0, 0.0, 1.0], read);
        assert!(received(&receiver).is_some());
        // 250 ms after the first sample, 200 ms being the interval: still
        // inside it, counted from the send.
        out.pose_at([0.0, 0.0, 1.0, 0.0], read + ms(250));
        assert_eq!(received(&receiver), None, "sent inside the interval");
        let due = out.pending_due(read + ms(250)).unwrap();
        assert!(due >= ms(250), "due in {due:?}");
        // And it is sent once that interval is over.
        out.tick(Instant::now() + due);
        assert_eq!(received(&receiver), Some([0.0, 0.0, 1.0, 0.0]));
    }

    /// A broadcast target can be sent to.
    #[test]
    fn an_ipv4_target_may_be_a_broadcast_address() {
        let out = Output::osc(
            &settings("127.255.255.255:9", 60.0, 0.0),
            Default::default(),
        )
        .unwrap();
        let Sink::Osc(osc) = &out.sink else {
            panic!("an OSC sink")
        };
        assert!(osc.socket.broadcast().unwrap());
    }
}
