//! Optional loopback Sony Head Tracker input, owned by the service clock.
//! The external tracker reads HID; Studio translates its JSON into the existing
//! renderer tracking feed. No Python process, HID driver or UI timer is involved.

use std::net::UdpSocket;
use std::time::{Duration, Instant};

use super::Tick;
use crate::host::commands::{OscControlMsg, SharedState, binaural, send_control};

pub const DEFAULT_PORT: u16 = 4243;
const ADDRESS: &str = "/sony/head";
const POLL: Duration = Duration::from_millis(20);
const STALE: Duration = Duration::from_secs(2);
const MAX_PACKET: usize = 8192;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Disconnected,
    Waiting,
    Receiving,
    Stale,
    Error,
}

/// Read-only UI snapshot; connection requests are transient, never auto-saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub enabled: bool,
    pub port: u16,
    pub phase: Phase,
    pub device: Option<String>,
    pub packets: u64,
    pub invalid: u64,
    pub error: Option<String>,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_PORT,
            phase: Phase::Disconnected,
            device: None,
            packets: 0,
            invalid: 0,
            error: None,
        }
    }
}

pub fn status(state: &SharedState) -> Status {
    state.sony_tracker.lock().unwrap().clone()
}

/// Binding happens on the service thread; clicking cannot block the UI.
pub fn connect(state: &SharedState, port: u16) {
    *state.sony_tracker.lock().unwrap() = Status {
        enabled: true,
        port,
        phase: Phase::Waiting,
        ..Default::default()
    };
    (state.waker)();
}

pub fn disconnect(state: &SharedState) {
    let mut status = state.sony_tracker.lock().unwrap();
    status.enabled = false;
    status.phase = Phase::Disconnected;
    drop(status);
    (state.waker)();
}

#[derive(serde::Deserialize)]
struct Sample {
    version: u32,
    quaternion: [f64; 4],
    device: Option<String>,
}

fn decode(bytes: &[u8]) -> Option<([f32; 4], Option<String>)> {
    if bytes.len() > MAX_PACKET {
        return None;
    }
    let sample: Sample = serde_json::from_slice(bytes).ok()?;
    if sample.version != 2 || sample.quaternion.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let norm = sample.quaternion.iter().fold(0.0_f64, |n, v| n.hypot(*v));
    if !norm.is_finite() || norm < 1e-9 {
        return None;
    }
    let [w, x, y, z] = sample.quaternion.map(|v| (v / norm) as f32);
    Some((
        [x, y, z, w],
        sample.device.map(|s| s.chars().take(80).collect()),
    ))
}

#[derive(Default)]
pub struct SonyTracker {
    socket: Option<UdpSocket>,
    last_sample: Option<Instant>,
    configured_epoch: Option<Option<i32>>,
}

impl SonyTracker {
    pub fn tick(&mut self, state: &SharedState, now: Instant) -> Tick {
        let epoch = state.read().app.producer_epoch;
        let mut status = state.sony_tracker.lock().unwrap();
        if !status.enabled {
            self.socket = None;
            self.last_sample = None;
            self.configured_epoch = None;
            return Tick::idle();
        }
        let before = status.clone();
        if self.socket.is_none() {
            match UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, status.port)).and_then(|socket| {
                socket.set_nonblocking(true)?;
                Ok(socket)
            }) {
                Ok(socket) => {
                    status.port = socket.local_addr().unwrap().port();
                    self.socket = Some(socket);
                    self.last_sample = None;
                    self.configured_epoch = None;
                }
                Err(error) => {
                    status.enabled = false;
                    status.phase = Phase::Error;
                    status.error = Some(error.to_string());
                    return Tick {
                        changed: true,
                        next: None,
                    };
                }
            }
        }
        // Restate the input settings when a new renderer takes over (CLI/mpv).
        // They remain ordinary unsaved renderer options until the user saves.
        if self.configured_epoch != Some(epoch) {
            binaural::control_head_tracking_format(state, "quat".into());
            binaural::control_head_tracking_address(state, ADDRESS.into());
            self.configured_epoch = Some(epoch);
        }
        let socket = self.socket.as_ref().unwrap();
        let mut buffer = [0_u8; MAX_PACKET + 1];
        let mut latest = None;
        // Bound each pass, keeping only the latest valid orientation: an input
        // flood cannot starve the test-tone safety clock or queue old poses.
        for _ in 0..64 {
            match socket.recv_from(&mut buffer) {
                Ok((len, _)) => match decode(&buffer[..len]) {
                    Some((quat, device)) => {
                        latest = Some(quat);
                        status.device = device;
                        status.packets = status.packets.saturating_add(1);
                        self.last_sample = Some(now);
                    }
                    None => status.invalid = status.invalid.saturating_add(1),
                },
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                // Winsock reports an oversized UDP packet rather than truncating.
                Err(error) if error.raw_os_error() == Some(10040) => {
                    status.invalid = status.invalid.saturating_add(1);
                }
                Err(error) => {
                    status.error = Some(error.to_string());
                    status.phase = Phase::Error;
                    status.enabled = false;
                    self.socket = None;
                    return Tick {
                        changed: true,
                        next: None,
                    };
                }
            }
        }
        if let Some(quat) = latest {
            send_control(
                &state.osc_tx,
                OscControlMsg::SendArgs {
                    address: ADDRESS.into(),
                    args: quat.into_iter().map(rosc::OscType::Float).collect(),
                },
            );
        }
        status.phase = match self.last_sample {
            None => Phase::Waiting,
            Some(last) if now.saturating_duration_since(last) >= STALE => Phase::Stale,
            Some(_) => Phase::Receiving,
        };
        Tick {
            changed: *status != before,
            next: Some(now + POLL),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osc::Control;
    use std::sync::Arc;

    #[test]
    fn malformed_external_samples_are_rejected() {
        for bytes in [
            b"not JSON".as_slice(),
            br#"{"version":1,"quaternion":[1,0,0,0]}"#,
            br#"{"version":true,"quaternion":[1,0,0,0]}"#,
            br#"{"version":2,"quaternion":[0,0,0,0]}"#,
            br#"{"version":2,"quaternion":[1,0,0]}"#,
            br#"{"version":2,"quaternion":[1e309,0,0,0]}"#,
            br#"{"version":2,"quaternion":["1",0,0,0]}"#,
            br#"{"version":2,"quaternion":[null,0,0,0]}"#,
        ] {
            assert!(decode(bytes).is_none(), "accepted {bytes:?}");
        }
        assert!(decode(&vec![b' '; MAX_PACKET + 1]).is_none());
    }

    #[test]
    fn udp_input_forwards_normalized_xyzw_then_goes_stale_and_recovers() {
        let (state, outbox) = crate::host::commands::tests::state_with_outbox(Arc::new(|| {}));
        let mut service = SonyTracker::default();
        let now = Instant::now();
        connect(&state, 0);
        assert!(service.tick(&state, now).next.is_some());
        let waiting = status(&state);
        assert_eq!(waiting.phase, Phase::Waiting);
        assert_ne!(waiting.port, 0);
        outbox.try_iter().for_each(drop);
        let source = UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let target = (std::net::Ipv4Addr::LOCALHOST, waiting.port);
        source.send_to(b"bad JSON", target).unwrap();
        let packet = br#"{"version":2,"device":"WH-1000XM5","quaternion":[2,0,0,2],"extra":true}"#;
        source.send_to(packet, target).unwrap();
        service.tick(&state, now + POLL);
        let received = status(&state);
        assert_eq!(received.phase, Phase::Receiving);
        assert_eq!(received.invalid, 1);
        assert_eq!(received.packets, 1);
        assert_eq!(received.device.as_deref(), Some("WH-1000XM5"));
        let commands: Vec<_> = outbox.try_iter().collect();
        assert_eq!(commands.len(), 1);
        let Control::Send { address, args } = &commands[0] else {
            panic!("expected pose")
        };
        assert_eq!(address, ADDRESS);
        let half = std::f32::consts::FRAC_1_SQRT_2;
        assert_eq!(
            args,
            &vec![
                rosc::OscType::Float(0.0),
                rosc::OscType::Float(0.0),
                rosc::OscType::Float(half),
                rosc::OscType::Float(half)
            ]
        );
        service.tick(&state, now + POLL + STALE);
        assert_eq!(status(&state).phase, Phase::Stale);
        assert!(
            outbox.try_recv().is_err(),
            "stale input must not invent poses"
        );
        source.send_to(packet, target).unwrap();
        service.tick(&state, now + POLL + STALE + POLL);
        assert_eq!(status(&state).phase, Phase::Receiving);
        assert_eq!(status(&state).packets, 2);
        assert!(outbox.try_recv().is_ok());
        disconnect(&state);
        service.tick(&state, now + STALE + POLL * 3);
        assert_eq!(status(&state).phase, Phase::Disconnected);
        // Disconnect really relinquishes the input socket.
        let _reclaimed = UdpSocket::bind(target).unwrap();
    }

    #[test]
    fn occupied_port_is_reported_without_stealing_it() {
        let owner = UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let state = crate::host::commands::tests::state();
        connect(&state, owner.local_addr().unwrap().port());
        SonyTracker::default().tick(&state, Instant::now());
        let failed = status(&state);
        assert!(!failed.enabled);
        assert_eq!(failed.phase, Phase::Error);
        assert!(!failed.error.unwrap().is_empty());
    }

    #[test]
    fn renderer_handoff_restates_tracking_settings() {
        let (state, outbox) = crate::host::commands::tests::state_with_outbox(Arc::new(|| {}));
        let mut service = SonyTracker::default();
        connect(&state, 0);
        let now = Instant::now();
        service.tick(&state, now);
        let first: Vec<_> = outbox.try_iter().collect();
        assert_eq!(first.len(), 2);
        service.tick(&state, now + POLL);
        assert!(outbox.try_recv().is_err());
        state.inner.lock().unwrap().app.producer_epoch = Some(123);
        service.tick(&state, now + POLL * 2);
        let second: Vec<_> = outbox.try_iter().collect();
        assert_eq!(second.len(), 2);
        assert!(matches!(&second[0], Control::Send { address, args }
            if address == crate::osc_contract::CONTROL_HEAD_TRACKING_FORMAT
            && args == &vec![rosc::OscType::String("quat".into())]));
        assert!(matches!(&second[1], Control::Send { address, args }
            if address == crate::osc_contract::CONTROL_HEAD_TRACKING_ADDRESS
            && args == &vec![rosc::OscType::String(ADDRESS.into())]));
    }

    #[test]
    fn service_receives_without_ui_frames_and_shutdown_releases_port() {
        use std::sync::atomic::Ordering;
        let clock = super::super::ServiceClock::default();
        let (state, outbox) = crate::host::commands::tests::state_with_outbox({
            let clock = clock.clone();
            Arc::new(move || clock.nudge())
        });
        state.stats.registered.store(true, Ordering::Relaxed);
        state.stats.packets.store(1, Ordering::Relaxed);
        state.stats.last_packet_ms.store(
            state.stats.start.elapsed().as_millis() as u64,
            Ordering::Relaxed,
        );
        let state = Arc::new(state);
        let mut runtime = super::super::spawn(state.clone(), Arc::new(|| {}), clock).unwrap();
        connect(&state, 0);
        // The setup messages are emitted after the socket is bound, with no
        // draw frame or manual tick. A bounded wait fails if the clock sleeps.
        let until = Instant::now() + Duration::from_secs(3);
        while status(&state).port == 0 {
            assert!(Instant::now() < until, "service did not bind its input");
            std::thread::sleep(Duration::from_millis(5));
        }
        let port = status(&state).port;
        let source = UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        source
            .send_to(
                br#"{"version":2,"quaternion":[1,0,0,0]}"#,
                (std::net::Ipv4Addr::LOCALHOST, port),
            )
            .unwrap();
        loop {
            let command = outbox.recv_timeout(Duration::from_secs(3)).unwrap();
            if matches!(command, Control::Send { address, .. } if address == ADDRESS) {
                break;
            }
            assert!(Instant::now() < until, "no pose reached the renderer");
        }
        assert_eq!(status(&state).packets, 1);
        runtime.shutdown();
        let _reclaimed = UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
    }
}
