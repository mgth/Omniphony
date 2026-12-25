//! Who keeps this machine's authenticated listener (`docs/remote-control.md`,
//! *Standby and the relay*), as an engine that takes the control port sees
//! it, and how a pairing request reaches whoever that is.
//!
//! - The engine it took the port from may stand by and keep relaying: the
//!   yield reply said so, with the port it relays on. This engine opens no
//!   listener of its own, and sends the pairing requests made on its
//!   control port on to that engine's standby socket, on loopback.
//! - On Windows, with the renderer service installed, remote control is the
//!   service's: an engine that is not the service opens no listener, and
//!   says why ([`service_reason`]). The service runs under its own account,
//!   which alone may read the key and the client registry.
//! - Otherwise this engine opens one when its config asks for it.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rosc::{OscMessage, OscPacket};
use runtime_control::osc_contract;
use sys::RendererService;

/// Who keeps the authenticated listener while this engine holds the
/// control port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Keeper {
    /// This engine: it opens the listener its config asks for.
    Itself,
    /// The engine this one took the control port from, which stands by and
    /// relays the clients it admits on `relay`; it answers pairing requests
    /// on its standby socket, `standby` on loopback.
    Standby { standby: u16, relay: u16 },
    /// The renderer service, which keeps remote control on this machine
    /// and is not standing by for this engine: why, and how to start it,
    /// told to whoever asks to pair.
    Service(String),
    /// Nobody: this engine's config gives the listener no address. Why,
    /// told to whoever asks to pair.
    Nobody(String),
}

/// The service's name, as `sc` and the service manager know it.
const SERVICE_NAME: &str = "omniphony-renderer";

/// Who keeps the authenticated listener once this engine has taken the
/// control port: `relayed` is what the yield reply said (standby socket,
/// relay port), `is_service` whether this engine is the renderer service,
/// `service` the service as the machine has it (asked only when the answer
/// depends on it), `configured` whether this engine's config asks for a
/// listener.
pub(crate) fn keeper(
    relayed: Option<(u16, u16)>,
    is_service: bool,
    service: impl FnOnce() -> RendererService,
    configured: bool,
) -> Keeper {
    if let Some((standby, relay)) = relayed {
        return Keeper::Standby { standby, relay };
    }
    if !is_service {
        let service = service();
        if service != RendererService::NotInstalled {
            return Keeper::Service(service_reason(service));
        }
    }
    if configured {
        Keeper::Itself
    } else {
        Keeper::Nobody(
            "the authenticated listener is off: set render.remote_control_port in \
             config.yaml and restart the engine (with the port set, \
             render.remote_control_bind must be an IPv4 address: the engine's log says \
             when it is not)"
                .to_string(),
        )
    }
}

/// Why an engine that is not the renderer service has no authenticated
/// listener, with the service installed: remote control needs the service
/// running, and it starts by hand unless its start type says otherwise.
/// Said as this engine found it when it started, and always to be settled
/// with this engine closed: a service that starts while another engine holds
/// the control port runs without it, and does not try again.
pub(crate) fn service_reason(service: RendererService) -> String {
    let what = format!(
        "remote control on this machine is the renderer service's ({SERVICE_NAME}), and \
         needs it running: the engine of a player or of Studio opens no authenticated \
         listener of its own"
    );
    match service {
        RendererService::Stopped => format!(
            "{what}. The service was not running when this engine started: close this engine \
             (the player), start the service (from Studio, or `sc start {SERVICE_NAME}`; \
             restart it if it runs by now), then open the player again. The service starts \
             only by hand unless its start type is Automatic"
        ),
        RendererService::Running => format!(
            "{what}. The service was running when this engine started, but did not hand it the \
             control port. If another player has just closed, ask again in a few seconds. \
             Otherwise the service has no authenticated listener or no control port, and its \
             log says why (render.remote_control_port not set in its config.yaml, files it may \
             not read, a control port already held when it started): close this engine (the \
             player), settle that, restart the service, then open the player again"
        ),
        RendererService::Unknown | RendererService::NotInstalled => format!(
            "{what}. The service manager could not be asked about the service (the engine's \
             log says why)"
        ),
    }
}

/// How long the standby engine has to answer a forwarded pairing request.
/// A revocation is answered once the engine relayed to has taken it, which
/// may take [`super::relay::ENGINE_PATIENCE`] to connect and as long again
/// for its answer. An engine that has stopped is told apart at once: the
/// socket is connected to its port, which refuses.
pub(crate) const FORWARD_PATIENCE: Duration = Duration::from_secs(12);

/// Forwarded pairing requests in flight at once: each holds a thread for
/// up to [`FORWARD_PATIENCE`].
const MAX_FORWARDS: usize = 4;
static FORWARDS: AtomicUsize = AtomicUsize::new(0);

/// A pairing reply, as one datagram, is at most this long: a client list of
/// a few hundred names.
const REPLY_MAX: usize = 64 * 1024;

/// Hold one of the [`MAX_FORWARDS`] forwarding slots until dropped.
pub(crate) struct ForwardSlot(());

impl ForwardSlot {
    pub(crate) fn take() -> Option<Self> {
        let previous = FORWARDS.fetch_add(1, Ordering::SeqCst);
        if previous >= MAX_FORWARDS {
            FORWARDS.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Self(()))
    }
}

impl Drop for ForwardSlot {
    fn drop(&mut self) {
        FORWARDS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Send a pairing request on to the standby engine at `standby` on
/// loopback, and return its answer: the `/omniphony/pair/reply` datagram as
/// it sent it, or why there is none. Blocks for up to
/// [`FORWARD_PATIENCE`]: call it off the dispatcher's thread.
pub(crate) fn forward_pairing(msg: &OscMessage, standby: u16) -> Result<Vec<u8>, String> {
    let unreachable = |e: &dyn std::fmt::Display| {
        format!(
            "the engine standing by on this machine keeps remote control, and could not be \
             asked ({e}): it may have stopped (on Windows, the renderer service \
             {SERVICE_NAME})"
        )
    };
    let target = SocketAddr::from((Ipv4Addr::LOCALHOST, standby));
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| unreachable(&e))?;
    // Connected: only the standby's datagrams are received, and a port
    // nobody holds any more is said at the next receive.
    socket.connect(target).map_err(|e| unreachable(&e))?;
    let request =
        rosc::encoder::encode(&OscPacket::Message(msg.clone())).map_err(|e| unreachable(&e))?;
    socket.send(&request).map_err(|e| unreachable(&e))?;
    let deadline = Instant::now() + FORWARD_PATIENCE;
    let mut buf = vec![0u8; REPLY_MAX];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(unreachable(&"it did not answer"));
        }
        socket
            .set_read_timeout(Some(left))
            .map_err(|e| unreachable(&e))?;
        match socket.recv(&mut buf) {
            Ok(len) => {
                let reply = &buf[..len];
                // Through the nesting guard, as every datagram from outside:
                // whoever holds the standby's port once it stopped is
                // answering here.
                if let Ok((_, OscPacket::Message(answer))) = super::decode::decode_datagram(reply)
                    && answer.addr == osc_contract::PAIR_REPLY
                {
                    return Ok(reply.to_vec());
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(unreachable(&"it did not answer"));
            }
            Err(e) => return Err(unreachable(&e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RELAYED: Option<(u16, u16)> = Some((40001, 9031));
    const STATES: [RendererService; 4] = [
        RendererService::NotInstalled,
        RendererService::Stopped,
        RendererService::Running,
        RendererService::Unknown,
    ];

    /// Told by the yield reply that the engine it displaced relays, an
    /// engine opens nothing of its own, wherever it runs and whatever its
    /// config says; the service manager is not asked.
    #[test]
    fn behind_a_relay_an_engine_opens_nothing_of_its_own() {
        for is_service in [false, true] {
            for configured in [false, true] {
                assert_eq!(
                    keeper(
                        RELAYED,
                        is_service,
                        || panic!("the service manager was asked"),
                        configured
                    ),
                    Keeper::Standby {
                        standby: 40001,
                        relay: 9031
                    }
                );
            }
        }
    }

    /// With the renderer service installed, an engine that is not the
    /// service never opens a listener: the files are the service's, and
    /// the reason says the service must run, and how to start it.
    #[test]
    fn with_the_service_installed_only_the_service_opens_one() {
        for service in &STATES[1..] {
            for configured in [false, true] {
                let Keeper::Service(reason) = keeper(None, false, || *service, configured) else {
                    panic!("{service:?}: a player's engine opened a listener");
                };
                assert!(
                    reason
                        .contains("renderer service's (omniphony-renderer), and needs it running"),
                    "{reason}"
                );
            }
            assert_eq!(
                keeper(
                    None,
                    true,
                    || panic!("the service asked about itself"),
                    true
                ),
                Keeper::Itself
            );
        }
        let reason = |service| match keeper(None, false, || service, true) {
            Keeper::Service(reason) => reason,
            other => panic!("{other:?}"),
        };
        let stopped = reason(RendererService::Stopped);
        assert!(stopped.contains("not running"), "{stopped}");
        assert!(stopped.contains("sc start omniphony-renderer"), "{stopped}");
        assert!(stopped.contains("only by hand"), "{stopped}");
        // Started beside this engine, the service would find the control
        // port held, and run without it.
        assert!(stopped.contains("close this engine"), "{stopped}");
        let running = reason(RendererService::Running);
        assert!(running.contains("render.remote_control_port"), "{running}");
        assert!(running.contains("ask again in a few seconds"), "{running}");
        assert!(running.contains("close this engine"), "{running}");
        let unknown = reason(RendererService::Unknown);
        assert!(unknown.contains("could not be asked"), "{unknown}");
    }

    /// Without the service (every Unix machine, and Windows without it) an
    /// engine opens what its config asks for, as before.
    #[test]
    fn without_the_service_the_config_decides() {
        for is_service in [false, true] {
            assert_eq!(
                keeper(None, is_service, || RendererService::NotInstalled, true),
                Keeper::Itself
            );
            let Keeper::Nobody(reason) =
                keeper(None, is_service, || RendererService::NotInstalled, false)
            else {
                panic!("opened a listener the config does not ask for");
            };
            assert!(reason.contains("render.remote_control_port"), "{reason}");
        }
    }

    /// Off Windows there is no service, and this process is not one.
    #[cfg(not(windows))]
    #[test]
    fn off_windows_there_is_no_service() {
        assert_eq!(sys::renderer_service(), RendererService::NotInstalled);
        assert!(!sys::is_renderer_service());
    }

    /// On Windows the service manager is asked, and answers; a test run is
    /// not the service.
    #[cfg(windows)]
    #[test]
    fn the_service_manager_answers() {
        assert_ne!(sys::renderer_service(), RendererService::Unknown);
        assert!(!sys::is_renderer_service());
    }

    /// The forwarding slots are bounded, and given back.
    #[test]
    fn forwarding_slots_are_bounded() {
        // The forwarding tests elsewhere take slots too.
        let _serial = super::super::test_support::SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let slots: Vec<_> = std::iter::from_fn(ForwardSlot::take).take(64).collect();
        assert!(slots.len() <= MAX_FORWARDS);
        drop(slots);
        assert!(ForwardSlot::take().is_some());
    }

    /// Nobody on the standby socket: a clear refusal, in time.
    #[test]
    fn a_forward_to_nobody_says_so() {
        let free = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let started = Instant::now();
        let msg = OscMessage {
            addr: osc_contract::PAIR_LIST.into(),
            args: vec![],
        };
        let error = forward_pairing(&msg, port).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "a port nobody holds is said at once: {:?}",
            started.elapsed()
        );
        assert!(error.contains("standing by"), "{error}");
    }

    /// Whatever answers on the standby's port answers through the nesting
    /// guard: a reply nested deep enough to overflow the decoder's stack
    /// (3,000 bundles, one datagram) is passed over, not decoded,
    /// and the pairing reply after it is taken.
    #[test]
    fn a_deeply_nested_reply_is_passed_over_undecoded() {
        let standby = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = standby.local_addr().unwrap().port();
        let answering = std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            let (_, asker) = standby.recv_from(&mut buf).unwrap();
            let deep = runtime_control::osc_contract::nesting::nested_bundles(3_000);
            // macOS sends at most 9 KiB from a socket left as it is.
            crate::osc::transport::ensure_send_buffer(&standby);
            standby.send_to(&deep, asker).unwrap();
            let reply = rosc::encoder::encode(&OscPacket::Message(OscMessage {
                addr: osc_contract::PAIR_REPLY.into(),
                args: vec![rosc::OscType::String("{\"ok\":true}".into())],
            }))
            .unwrap();
            standby.send_to(&reply, asker).unwrap();
        });
        let msg = OscMessage {
            addr: osc_contract::PAIR_LIST.into(),
            args: vec![],
        };
        let reply = forward_pairing(&msg, port).unwrap();
        assert!(reply.len() < 1024, "the pairing reply, not the nested one");
        answering.join().unwrap();
    }

    /// Only the standby's own answer, and only a pairing reply, is taken.
    #[test]
    fn a_forward_takes_only_the_standbys_pairing_reply() {
        let standby = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = standby.local_addr().unwrap().port();
        let answering = std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            let (_, asker) = standby.recv_from(&mut buf).unwrap();
            let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
            let encode = |addr: &str| {
                rosc::encoder::encode(&OscPacket::Message(OscMessage {
                    addr: addr.into(),
                    args: vec![rosc::OscType::String("{\"ok\":true}".into())],
                }))
                .unwrap()
            };
            stranger
                .send_to(&encode(osc_contract::PAIR_REPLY), asker)
                .unwrap();
            standby
                .send_to(&encode(osc_contract::CONTROL_GAIN), asker)
                .unwrap();
            standby
                .send_to(&encode(osc_contract::PAIR_REPLY), asker)
                .unwrap();
        });
        let msg = OscMessage {
            addr: osc_contract::PAIR_LIST.into(),
            args: vec![],
        };
        let reply = forward_pairing(&msg, port).unwrap();
        let (_, OscPacket::Message(reply)) = rosc::decoder::decode_udp(&reply).unwrap() else {
            panic!("not a message");
        };
        assert_eq!(reply.addr, osc_contract::PAIR_REPLY);
        answering.join().unwrap();
    }
}
