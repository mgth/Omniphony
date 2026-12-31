use super::*;

#[test]
fn listener_shutdown_flushes_final_commands_and_releases_its_port() {
    for _ in 0..4 {
        let (renderer, _tcp) = super::test_ports::datagram_renderer();
        renderer
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let live = Arc::new(Mutex::new(Live::new(
            crate::model::app_state::AppState::new(Vec::new()),
        )));
        let (port, tx, mut worker) = spawn_listener(
            live.clone(),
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
        tx.send(Control::Send {
            address: "/test/final-stop".into(),
            args: vec![],
        })
        .unwrap();
        worker.shutdown();
        let mut observed = false;
        let mut buffer = [0; 2048];
        // Two registration messages precede the final command.
        for _ in 0..3 {
            let (size, _) = renderer.recv_from(&mut buffer).unwrap();
            if let Ok((_, OscPacket::Message(message))) = decoder::decode_udp(&buffer[..size]) {
                observed |= message.addr == "/test/final-stop";
            }
        }
        assert!(observed);
        assert_eq!(Arc::strong_count(&live), 1);
        let rebound = UdpSocket::bind(("0.0.0.0", port)).unwrap();
        drop(rebound);
    }
}

/// Local, then a renderer on another machine, then local again, in one
/// session: the socket follows, on the same port. Bound to loopback for
/// good, it never heard the remote renderer's telemetry.
#[test]
fn the_listener_follows_its_target_between_local_and_remote() {
    use std::net::{IpAddr, Ipv4Addr};
    let local: SocketAddr = "127.0.0.1:9000".parse().unwrap();
    let remote: SocketAddr = "192.0.2.7:9000".parse().unwrap();
    let mut socket = UdpSocket::bind((listen_address(Some(local)), 0)).unwrap();
    let port = socket.local_addr().unwrap().port();
    let bound = |socket: &UdpSocket| socket.local_addr().unwrap();

    // Same kind of target: the socket is left alone.
    assert_eq!(
        rebind_for_target(&mut socket, local, port, READ_TIMEOUT),
        port
    );
    assert_eq!(
        bound(&socket),
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port)
    );

    assert_eq!(
        rebind_for_target(&mut socket, remote, port, READ_TIMEOUT),
        port
    );
    assert_eq!(
        bound(&socket),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port)
    );
    assert_eq!(socket.read_timeout().unwrap(), Some(READ_TIMEOUT));

    assert_eq!(
        rebind_for_target(&mut socket, local, port, READ_TIMEOUT),
        port
    );
    assert_eq!(
        bound(&socket),
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port)
    );
}

/// The same through the running listener: a Reconnect to a remote target
/// opens the port to every interface, one back to a local renderer
/// closes it again and registers there. Seen from outside through
/// `127.0.0.2`, which a socket on `0.0.0.0` holds and one on `127.0.0.1`
/// does not.
///
/// Not on macOS, where only 127.0.0.1 is configured, nor on Windows,
/// where a socket on one address and a socket on every address share a
/// port, so the probe binds either way. The test above checks the
/// address the socket is bound to, on every platform.
#[cfg(not(any(target_os = "macos", windows)))]
#[test]
fn a_reconnect_reopens_the_socket_for_the_new_target() {
    let (renderer, _tcp) = super::test_ports::datagram_renderer();
    renderer
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let local = renderer.local_addr().unwrap();
    let live = Arc::new(Mutex::new(Live::new(
        crate::model::app_state::AppState::new(Vec::new()),
    )));
    let stats = OscStats::new();
    let (port, tx, mut worker) = spawn_listener(
        live,
        Arc::new(|| {}),
        stats.clone(),
        ListenerConfig {
            listen_port: 0,
            register: Some(local),
            metering: false,
            playout_sync: true,
        },
    )
    .unwrap();
    let hears_the_network = || UdpSocket::bind(("127.0.0.2", port)).is_err();
    let settles = |open: bool| {
        let deadline = Instant::now() + Duration::from_secs(3);
        while hears_the_network() != open {
            assert!(Instant::now() < deadline, "the listener never moved");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    assert!(!hears_the_network(), "a local renderer: loopback only");

    tx.send(Control::Reconnect {
        request: 1,
        target: "192.0.2.7:9000".parse().unwrap(),
    })
    .unwrap();
    settles(true);

    // Drain what the first registration sent, then come back.
    let mut buffer = [0; 2048];
    renderer
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    while renderer.recv_from(&mut buffer).is_ok() {}
    renderer
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    tx.send(Control::Reconnect {
        request: 2,
        target: local,
    })
    .unwrap();
    settles(false);
    let (_, from) = renderer.recv_from(&mut buffer).expect("registered again");
    assert_eq!(from.port(), port, "from the same port as before");
    assert_eq!(stats.listen_port.load(Ordering::Relaxed), u64::from(port));
    worker.shutdown();
}

/// An upload that finishes after a newer choice does not select its
/// file, and a choice made while one selects lands after it.
#[test]
fn a_stale_upload_never_selects_over_a_newer_choice() {
    let link = Arc::new(UploadLink::default());
    let older = link.ticket(Setting::Hrir);
    let newer = link.choose(Setting::Hrir, |ticket| ticket);
    assert!(!link.select_if_latest(older, || panic!("stale selection")));
    let order = Arc::new(Mutex::new(Vec::new()));
    let (entered, go) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
    let worker = {
        let (link, order) = (link.clone(), order.clone());
        let (entered, go) = (entered.0, go.1);
        std::thread::spawn(move || {
            link.select_if_latest(newer, || {
                entered.send(()).unwrap();
                go.recv().unwrap();
                order.lock().unwrap().push("upload");
            })
        })
    };
    entered.1.recv().unwrap();
    let chooser = {
        let (link, order) = (link.clone(), order.clone());
        std::thread::spawn(move || {
            link.choose(Setting::Hrir, |_| order.lock().unwrap().push("choice"))
        })
    };
    std::thread::sleep(Duration::from_millis(50));
    go.0.send(()).unwrap();
    assert!(worker.join().unwrap());
    chooser.join().unwrap();
    assert_eq!(*order.lock().unwrap(), ["upload", "choice"]);
}

/// A choice supersedes only the choices for its own setting: clearing
/// speaker 1's filter leaves speaker 0's upload to select its file. And
/// it ends a transfer under way for that setting (an engine that
/// activates a file on its `end` must not get it), not another's.
#[test]
fn a_choice_supersedes_its_own_setting_only() {
    let link = UploadLink::default();
    let speaker0 = link.ticket(Setting::CorrectionFilter(0));
    let transfer = link.begin_as(speaker0).unwrap();
    link.choose(Setting::CorrectionFilter(1), |_| ());
    link.choose(Setting::Hrir, |_| ());
    assert!(link.steady(transfer), "another setting's transfer goes on");
    assert!(link.select_if_latest(speaker0, || ()));

    let sofa = link.ticket(Setting::Hrir);
    let transfer = link.begin_as(sofa).unwrap();
    link.choose(Setting::Hrir, |_| ());
    assert_eq!(
        link.settled(transfer, 1, Duration::from_millis(10)),
        UploadFate::Superseded
    );
    assert!(!link.select_if_latest(sofa, || panic!("chosen over")));

    // A download reserved, chosen over before it arrives: it never
    // becomes an upload. Not chosen over: it does.
    let download = link.reserve(Setting::Hrir);
    link.choose(Setting::Hrir, |_| ());
    assert_eq!(link.renew(download), None);
    let download = link.reserve(Setting::Hrir);
    let upload = link.renew(download).expect("still the last choice");
    assert!(link.begin_as(upload).is_some());

    // An upload under way, then a download chosen that arrives on a
    // path the engine reads: made effective, it ends that transfer.
    let older = link.ticket(Setting::Hrir);
    let transfer = link.begin_as(older).unwrap();
    let download = link.reserve(Setting::Hrir);
    assert!(link.enact(download, || ()));
    assert_eq!(
        link.settled(transfer, 1, Duration::from_millis(10)),
        UploadFate::Superseded
    );
    assert!(!link.select_if_latest(older, || panic!("chosen over")));
}

/// Forget while the engine is held offline (no stream to revoke): what
/// was queued before Forget, metering included, never reaches it in the
/// clear; what follows does, once the holds are lifted in queue order.
#[test]
fn controls_queued_before_forget_are_not_sent_in_the_clear() {
    // The TCP port held too, not listening: Studio's stream attempt is
    // refused, never taken by a parallel test's listener.
    let (renderer, _tcp) = super::test_ports::datagram_renderer();
    let local = renderer.local_addr().unwrap();
    let stats = OscStats::new();
    // Paired once, its pairing gone: held, offline.
    stats.remote.hold(local);
    let live = Arc::new(Mutex::new(Live::new(
        crate::model::app_state::AppState::new(Vec::new()),
    )));
    let (_, tx, mut worker) = spawn_listener(
        live.clone(),
        Arc::new(|| {}),
        stats.clone(),
        ListenerConfig {
            listen_port: 0,
            register: Some(local),
            metering: false,
            playout_sync: true,
        },
    )
    .unwrap();
    let send = |address: &str| Control::Send {
        address: address.into(),
        args: Vec::new(),
    };
    tx.send(send("/before/forget")).unwrap();
    tx.send(Control::SetMetering { enabled: true }).unwrap();
    // As if the stream Forget closes had been connected and ready: it
    // is not, once Forget has closed it.
    stats.registered.store(true, Ordering::Relaxed);
    live.lock().unwrap().app.osc_snapshot_ready = true;
    tx.send(Control::Forgotten {
        release: vec![local],
    })
    .unwrap();
    tx.send(send("/after/forget")).unwrap();
    renderer
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let mut heard: Vec<Vec<u8>> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut buf = [0; 4096];
    while Instant::now() < deadline {
        if let Ok((n, _)) = renderer.recv_from(&mut buf) {
            heard.push(buf[..n].to_vec());
        }
        let has = |needle: &[u8]| {
            heard
                .iter()
                .any(|p| p.windows(needle.len()).any(|w| w == needle))
        };
        if has(b"/after/forget") {
            break;
        }
    }
    // Read while the listener runs: its shutdown clears `registered`
    // itself.
    let registered = stats.registered.load(Ordering::Relaxed);
    let snapshot_ready = live.lock().unwrap().app.osc_snapshot_ready;
    worker.shutdown();
    let has = |needle: &[u8]| {
        heard
            .iter()
            .any(|p| p.windows(needle.len()).any(|w| w == needle))
    };
    assert!(has(b"/after/forget"), "what follows Forget reaches it");
    assert!(!has(b"/before/forget"), "nothing queued before Forget");
    assert!(!stats.remote.secure_only(local));
    assert!(!registered, "no longer connected");
    assert!(!snapshot_ready, "its state is asked for again");
}

/// A legacy HRTF transfer superseded after its `begin` sends nothing
/// more to the renderer: none of its chunks, no `end`, and no abort.
/// 0.7.0 through early revision 12 have one ownerless upload slot,
/// which another Studio's transfer may hold by then (a client cannot
/// tell those from later revision-12 builds): any `end` from this one
/// would discard that transfer (or, from the old code, activate this
/// one's stale file).
#[test]
fn a_superseded_legacy_transfer_sends_nothing_more() {
    use crate::osc_contract::{
        CONTROL_BINAURAL_HRTF_UPLOAD_BEGIN as BEGIN, CONTROL_BINAURAL_HRTF_UPLOAD_CHUNK as CHUNK,
        CONTROL_BINAURAL_HRTF_UPLOAD_END as END,
    };
    let (renderer, _tcp) = super::test_ports::datagram_renderer();
    renderer
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let local = renderer.local_addr().unwrap();
    let stats = OscStats::new();
    let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
    live.said.capabilities(Some(0));
    let (_, tx, mut worker) = spawn_listener(
        Arc::new(Mutex::new(live)),
        Arc::new(|| {}),
        stats.clone(),
        ListenerConfig {
            listen_port: 0,
            register: Some(local),
            metering: false,
            playout_sync: true,
        },
    )
    .unwrap();
    let ticket = stats.upload_link.ticket(Setting::Hrir);
    let transfer = stats.upload_link.begin_as(ticket).unwrap();
    let upload = |first: bool, address: &str, args: Vec<OscType>| Control::SendUpload {
        transfer,
        first,
        address: address.into(),
        args,
        bytes: 0,
    };
    tx.send(upload(
        true,
        BEGIN,
        vec![OscType::String("a.sofa".into()), OscType::Int(8)],
    ))
    .unwrap();
    let mut buf = [0; 4096];
    let mut next = |within: Duration| {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            let Ok((n, _)) = renderer.recv_from(&mut buf) else {
                continue;
            };
            if let Ok((_, rosc::OscPacket::Message(m))) = rosc::decoder::decode_udp(&buf[..n]) {
                if m.addr
                    .starts_with("/omniphony/control/binaural/hrtf_upload")
                {
                    return Some(m);
                }
            }
        }
        None
    };
    assert_eq!(
        next(Duration::from_secs(3)).map(|m| m.addr),
        Some(BEGIN.to_string())
    );
    // A built-in source chosen while it is under way; the rest of it was
    // already queued.
    stats.upload_link.choose(Setting::Hrir, |_| ());
    tx.send(upload(
        false,
        CHUNK,
        vec![OscType::Int(0), OscType::Blob(vec![0; 8])],
    ))
    .unwrap();
    tx.send(upload(false, END, vec![OscType::Int(1)])).unwrap();
    let after = next(Duration::from_millis(600));
    worker.shutdown();
    assert!(after.is_none(), "sent after it was superseded: {after:?}");
}

#[test]
fn replies_from_a_separate_renderer_socket_are_accepted() {
    let control = UdpSocket::bind("127.0.0.1:0").unwrap();
    let replies = UdpSocket::bind("127.0.0.1:0").unwrap();
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    replies
        .send_to(b"reply", client.local_addr().unwrap())
        .unwrap();
    let (_, sender) = client.recv_from(&mut [0; 64]).unwrap();
    assert_ne!(control.local_addr().unwrap().port(), sender.port());
    assert!(accepts_sender(Some(control.local_addr().unwrap()), sender));
    assert!(!accepts_sender(
        Some("127.0.0.2:9000".parse().unwrap()),
        sender
    ));
    assert!(accepts_sender(None, sender));
}

/// A renderer on this machine: the listener is not on the network at all.
#[test]
fn the_listener_binds_loopback_for_a_local_renderer() {
    use std::net::{IpAddr, Ipv4Addr};
    let local: SocketAddr = "127.0.0.1:9000".parse().unwrap();
    let remote: SocketAddr = "192.168.1.20:9000".parse().unwrap();
    assert_eq!(listen_address(Some(local)), IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_eq!(
        listen_address(Some(remote)),
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    );
    assert_eq!(listen_address(None), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
}

#[test]
fn registration_epochs_ignore_repeated_acks_and_track_producer_swaps() {
    let stats = OscStats::new();
    let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
    assert_eq!(stats.connection_state(), ConnectionState::Initializing);
    *stats.target.lock().unwrap() = Some("127.0.0.1:9000".parse().unwrap());
    assert_eq!(stats.connection_state(), ConnectionState::Reconnecting);
    let ack = |epoch| OscMessage {
        addr: "/omniphony/heartbeat/ack".into(),
        args: vec![OscType::Int(epoch)],
    };
    handle_message(&ack(1), &mut live, &stats, &mut PacketOutcome::default());
    assert_eq!(stats.connection_state(), ConnectionState::Connected);
    assert_eq!(stats.connection_epoch.load(Ordering::Relaxed), 1);
    let mut unchanged = PacketOutcome::default();
    handle_message(&ack(1), &mut live, &stats, &mut unchanged);
    assert_eq!(unchanged.change, Change::None);
    assert_eq!(stats.connection_epoch.load(Ordering::Relaxed), 1);
    live.app.orender_input_pipe = Some("stale".into());
    let mut swapped = PacketOutcome::default();
    handle_message(&ack(2), &mut live, &stats, &mut swapped);
    assert!(swapped.reregister);
    assert!(live.app.orender_input_pipe.is_none());
    assert_eq!(live.app.producer_epoch, Some(2));
    assert_eq!(stats.connection_epoch.load(Ordering::Relaxed), 2);
    handle_message(
        &OscMessage {
            addr: "/omniphony/heartbeat/unknown".into(),
            args: vec![],
        },
        &mut live,
        &stats,
        &mut PacketOutcome::default(),
    );
    assert_eq!(stats.connection_state(), ConnectionState::Reconnecting);
}

/// The renderer that restarted was not asked the first step.
#[test]
fn a_profile_step_ends_with_the_renderer_it_was_for() {
    use crate::host::services::profile_steps::{Pending, Step};
    let stats = OscStats::new();
    let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
    let ack = |epoch| OscMessage {
        addr: "/omniphony/heartbeat/ack".into(),
        args: vec![OscType::Int(epoch)],
    };
    handle_message(&ack(1), &mut live, &stats, &mut PacketOutcome::default());
    live.profile_step = Some(Pending::new(Step::SwitchTo("C".into())));
    handle_message(&ack(1), &mut live, &stats, &mut PacketOutcome::default());
    assert!(live.profile_step.is_some());
    handle_message(&ack(2), &mut live, &stats, &mut PacketOutcome::default());
    assert!(live.profile_step.is_none());
    assert_eq!(live.log.len(), 1, "and the log says so");
}

/// The review's loss case, through the real parser and dispatch: the
/// first datagram of a two-part snapshot is lost and the last one arrives,
/// `snapshot_complete` and all. The acknowledgement that follows reports
/// the snapshot's generation, and the client still asks again, and is
/// current once the refresh is in.
#[test]
fn a_split_snapshot_missing_its_first_part_is_asked_again() {
    use crate::osc_contract;
    let stats = OscStats::new();
    *stats.target.lock().unwrap() = Some("127.0.0.1:9000".parse().unwrap());
    let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
    let message = |addr: &str, args: Vec<OscType>| OscMessage {
        addr: addr.into(),
        args,
    };
    let generation = |part, parts| {
        message(
            osc_contract::STATE_GENERATION,
            vec![
                OscType::Int(4),
                OscType::Int(1),
                OscType::Int(part),
                OscType::Int(parts),
            ],
        )
    };
    let handle = |m: &OscMessage, live: &mut Live| {
        handle_message(m, live, &stats, &mut PacketOutcome::default())
    };
    // Part 0 of 2, carrying the log level, never arrives.
    handle(&generation(1, 2), &mut live);
    handle(
        &message(osc_contract::STATE_SNAPSHOT_COMPLETE, vec![OscType::Int(1)]),
        &mut live,
    );
    handle(
        &message(
            osc_contract::HEARTBEAT_ACK,
            vec![OscType::Int(7), OscType::Int(4)],
        ),
        &mut live,
    );
    assert!(live.app.osc_snapshot_ready);
    assert_ne!(
        live.app.log_level.as_deref(),
        Some("debug"),
        "the lost part's state is missing"
    );
    assert!(
        live.state_sync.refresh_due(Instant::now()),
        "and the client knows it"
    );

    // The refresh: the same generation, whole.
    for m in [
        generation(0, 1),
        message(
            osc_contract::STATE_LOG_LEVEL,
            vec![OscType::String("debug".into())],
        ),
        message(osc_contract::STATE_SNAPSHOT_COMPLETE, vec![OscType::Int(1)]),
    ] {
        handle(&m, &mut live);
    }
    assert_eq!(live.app.log_level.as_deref(), Some("debug"));
    assert!(!live.state_sync.is_stale());
}

#[test]
fn graceful_shutdown_disconnects_immediately_after_a_fresh_ack() {
    let stats = OscStats::new();
    *stats.target.lock().unwrap() = Some("127.0.0.1:9000".parse().unwrap());
    let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
    handle_message(
        &OscMessage {
            addr: "/omniphony/heartbeat/ack".into(),
            args: vec![],
        },
        &mut live,
        &stats,
        &mut PacketOutcome::default(),
    );
    let mut outcome = PacketOutcome::default();
    handle_message(
        &OscMessage {
            addr: crate::osc_contract::STATE_SHUTDOWN.into(),
            args: vec![],
        },
        &mut live,
        &stats,
        &mut outcome,
    );
    assert_eq!(stats.connection_state(), ConnectionState::Reconnecting);
    assert_eq!(outcome.change, Change::Snapshot);
}

#[test]
fn a_goodbye_is_kept_for_the_watchdog_until_a_renderer_registers_again() {
    let stats = OscStats::new();
    *stats.target.lock().unwrap() = Some("127.0.0.1:9000".parse().unwrap());
    let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
    let mut handle = |addr: &str| {
        handle_message(
            &OscMessage {
                addr: addr.into(),
                args: vec![],
            },
            &mut live,
            &stats,
            &mut PacketOutcome::default(),
        )
    };
    let ack = crate::osc_contract::HEARTBEAT_ACK;
    handle(ack);
    assert_eq!(stats.goodbye.at(), None, "a registration is no goodbye");
    let before = Instant::now();
    handle(crate::osc_contract::STATE_SHUTDOWN);
    let heard = stats.goodbye.at().expect("the goodbye is recorded");
    assert!(heard >= before);
    // The watchdog thread, parked on its next pass, is woken for it.
    let woken = Arc::new(AtomicBool::new(false));
    let waiter = std::thread::spawn({
        let woken = woken.clone();
        move || {
            std::thread::park();
            woken.store(true, Ordering::Relaxed);
        }
    });
    stats.goodbye.wake(Some(waiter.thread().clone()));
    handle(crate::osc_contract::STATE_SHUTDOWN);
    waiter.join().unwrap();
    assert!(woken.load(Ordering::Relaxed));
    stats.goodbye.wake(None);
    // A renderer answers again: the goodbye is forgotten.
    handle(ack);
    assert_eq!(stats.connection_state(), ConnectionState::Connected);
    assert_eq!(stats.goodbye.at(), None);
}

#[test]
fn a_goodbye_forgotten_by_the_watchdog_is_only_the_one_it_saw() {
    let goodbye = Goodbye::default();
    let first = Instant::now();
    goodbye.heard(first);
    let second = first + Duration::from_millis(10);
    goodbye.heard(second);
    goodbye.forget_if(first);
    assert_eq!(goodbye.at(), Some(second));
    goodbye.forget_if(second);
    assert_eq!(goodbye.at(), None);
}

#[test]
fn input_pipe_is_applied_and_repaints_only_on_change() {
    let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
    let event = || parser::OscEvent::StateInputPipe {
        value: "input.pipe".into(),
    };
    assert_eq!(apply_event(&mut live, event()), Change::Snapshot);
    assert_eq!(live.app.orender_input_pipe.as_deref(), Some("input.pipe"));
    assert_eq!(apply_event(&mut live, event()), Change::None);
}
#[test]
fn native_file_choices_wait_for_the_matching_transport_transition() {
    use crate::host::commands::{app, layout_io::SessionToken};
    let state = crate::host::commands::tests::state();
    app::connect_to(&state, "127.0.0.1", 9000).unwrap();
    let request = state.read().queued_connection_request.unwrap();
    let queued_choice = SessionToken::new(&state);
    assert!(!queued_choice.is_current(&state));
    apply_connection_reset(&mut state.inner.lock().unwrap(), request);
    assert!(!queued_choice.is_current(&state));
    assert!(SessionToken::new(&state).is_current(&state));

    app::connect_to(&state, "127.0.0.2", 9000).unwrap();
    let queued = state.read().queued_connection_request.unwrap();
    let dns = app::begin_connection(&state);
    // A producer restart on the old endpoint cannot finish either phase.
    reset_connection_model(&mut state.inner.lock().unwrap());
    assert_eq!(state.read().pending_connection_request, Some(dns));
    assert_eq!(state.read().queued_connection_request, Some(queued));
    apply_connection_reset(&mut state.inner.lock().unwrap(), queued);
    assert_eq!(state.read().queued_connection_request, None);
    assert_eq!(state.read().pending_connection_request, Some(dns));
    assert!(!SessionToken::new(&state).is_current(&state));
}

#[test]
fn draining_an_old_reconnect_does_not_release_a_newer_queued_transition() {
    use crate::host::commands::{app, layout_io::SessionToken};
    let state = crate::host::commands::tests::state();
    app::connect_to(&state, "127.0.0.1", 9000).unwrap();
    let first = state.read().queued_connection_request.unwrap();
    app::connect_to(&state, "127.0.0.2", 9000).unwrap();
    let last = state.read().queued_connection_request.unwrap();
    apply_connection_reset(&mut state.inner.lock().unwrap(), first);
    assert_eq!(state.read().queued_connection_request, Some(last));
    assert!(!SessionToken::new(&state).is_current(&state));
    apply_connection_reset(&mut state.inner.lock().unwrap(), last);
    assert!(SessionToken::new(&state).is_current(&state));
}

#[test]
fn transport_reset_invalidates_native_file_choices_before_new_ack() {
    let state = crate::host::commands::tests::state();
    crate::host::commands::app::begin_connection(&state);
    let token = crate::host::commands::layout_io::SessionToken::new(&state);
    reset_connection_model(&mut state.inner.lock().unwrap());
    assert!(!token.is_current(&state));
}
#[test]
fn resampler_arrivals_survive_no_frames_and_reconnect_resets_the_trace() {
    let state = crate::host::commands::tests::state();
    crate::host::diagnostics::select_resample(&state, true);
    let mut trace = crate::host::diagnostics::Trace::default();
    {
        let mut live = state.inner.lock().unwrap();
        for value in [10.0, 20.0, 30.0] {
            apply_event(&mut live, parser::OscEvent::StateLatencyInstant { value });
        }
        apply_event(
            &mut live,
            parser::OscEvent::StateResampleRatio { value: 1.001 },
        );
        live.resampling.copy_to(&mut trace);
        live.resampling.copy_to(&mut trace);
        assert_eq!(trace.series["latency"].len(), 3);
        assert_eq!(trace.series["ppm"].len(), 1);
        reset_connection_model(&mut live);
        apply_event(
            &mut live,
            parser::OscEvent::StateLatencyInstant { value: 40.0 },
        );
        live.resampling.copy_to(&mut trace);
        assert_eq!(trace.series["latency"].len(), 1);
        assert_eq!(trace.series["latency"][0].1, 40.0);
        assert!(trace.series["ppm"].is_empty());
    }
    crate::host::diagnostics::select_resample(&state, false);
    crate::host::diagnostics::select_resample(&state, true);
    state.read().resampling.copy_to(&mut trace);
    assert!(trace.series.values().all(|samples| samples.is_empty()));
}

#[test]
fn reconnect_keeps_diagnostic_selection_without_a_ui_frame() {
    let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
    live.diagnostics
        .select(&std::collections::BTreeSet::from(["x".into()]));
    apply_event(
        &mut live,
        parser::OscEvent::StateDiagValues {
            value: "{\"x\":1}".into(),
        },
    );
    let mut trace = crate::host::diagnostics::Trace::default();
    live.diagnostics.copy_to(&mut trace);
    reset_connection_model(&mut live);
    apply_event(
        &mut live,
        parser::OscEvent::StateDiagValues {
            value: "{\"x\":2}".into(),
        },
    );
    live.diagnostics.copy_to(&mut trace);
    assert_eq!(trace.series["x"].len(), 1);
    assert_eq!(trace.series["x"][0].1, 2.0);
}
#[test]
fn file_request_outcomes_survive_repeated_resets_until_consumed() {
    use crate::host::{commands::app, services::backend_files};
    use dispatch::BackendFileFailure;
    for complete in 0..3 {
        let state = crate::host::commands::tests::state();
        backend_files::begin(&state, "script", "file");
        if complete == 1 {
            let due = state.read().backend_file_pending.as_ref().unwrap().due;
            backend_files::tick(&state, due);
        } else if complete == 2 {
            apply_event(
                &mut state.inner.lock().unwrap(),
                parser::OscEvent::StateBackendFileContent {
                    backend: "script".into(),
                    key: "file".into(),
                    name: "file.lua".into(),
                    content: "saved".into(),
                    request_id: None,
                },
            );
        }
        reset_connection_model(&mut state.inner.lock().unwrap());
        reset_connection_model(&mut state.inner.lock().unwrap());
        let failure = app::take_backend_file_error(&state, "script", "file").unwrap();
        assert!(matches!(
            (complete, failure),
            (1, BackendFileFailure::TimedOut) | (0 | 2, BackendFileFailure::ConnectionChanged)
        ));
        assert!(app::take_backend_file_error(&state, "script", "file").is_none());
    }
}

/// A file chosen under one profile, whose download or upload ends under
/// another, or once Studio is pointed at another engine, is not used there.
/// A reconnection in between, which says the same profile again, is no change.
#[test]
fn a_file_chosen_for_one_profile_or_engine_is_not_used_in_another() {
    use crate::host::commands::engine_files::{reserve_choice, upload_ticket};
    let state = crate::host::commands::tests::state();
    let announce = |profile: &str| {
        dispatch::apply_event(
            &mut state.inner.lock().unwrap(),
            parser::OscEvent::StateProfiles {
                value: format!(r#"{{"active":"{profile}","names":["A","B"]}}"#),
            },
        );
    };
    announce("B");
    announce("A");
    let kept = upload_ticket(&state, Setting::Hrir);
    reset_connection_model(&mut state.inner.lock().unwrap());
    announce("A");
    assert!(kept.select_if_latest(&state, || ()), "the same profile");
    // The profile changed while the link was down.
    reset_connection_model(&mut state.inner.lock().unwrap());
    announce("B");
    assert!(!kept.select_if_latest(&state, || panic!("used in B")));
    announce("A");

    for elsewhere in ["profile", "engine"] {
        let uploaded = upload_ticket(&state, Setting::Hrir);
        let downloaded = reserve_choice(&state, Setting::ObjectClip);
        match elsewhere {
            "profile" => announce("B"),
            _ => *state.stats.target.lock().unwrap() = Some("192.0.2.1:9000".parse().unwrap()),
        }
        let used = || panic!("used under another {elsewhere}");
        assert!(!uploaded.select_if_latest(&state, used));
        assert!(!downloaded.enact(&state, used));
        assert!(downloaded.renew(&state).is_none());
    }
}

/// The part of a gain table received stays when the link is lost, when another
/// renderer answers and when Studio is pointed at one: the rest completes it.
#[test]
fn a_gain_table_on_its_way_outlives_a_reconnection() {
    use super::gain_table::transfer_tests::in_two_chunks;
    let stats = OscStats::new();
    let ack = |epoch| message("/omniphony/heartbeat/ack", OscType::Int(epoch));
    for (version, event) in (0x5eed_0100..).zip(["lost", "another", "reconnect"]) {
        let mut live = Live::new(crate::model::app_state::AppState::new(Vec::new()));
        let receive = |live: &mut Live, m: OscMessage| {
            handle_message(&m, live, &stats, &mut PacketOutcome::default());
        };
        let (meta, [first, second]) = in_two_chunks(version);
        receive(&mut live, ack(1));
        receive(&mut live, message(GAIN_TABLE_META, OscType::String(meta)));
        receive(&mut live, message(GAIN_TABLE_CHUNK, OscType::Blob(first)));
        assert!(live.gain_tables.is_empty());
        match event {
            "lost" => link_lost(&mut live),
            "another" => receive(&mut live, ack(2)),
            _ => apply_connection_reset(&mut live, 1),
        }
        receive(&mut live, message(GAIN_TABLE_CHUNK, OscType::Blob(second)));
        let table = live.gain_tables.get(&-1);
        assert_eq!(table.map(|t| t.version()), Some(version), "{event}");
    }
}

/// The listener asks for the chunks a stalled transfer misses with no packet to
/// wake it, whether the transfer began on its link or before it was started.
#[test]
fn the_listener_asks_for_the_missing_chunks_of_a_gain_table() {
    use super::gain_table::transfer_tests::in_two_chunks;
    use crate::osc_contract::CONTROL_DEBUG_SPEAKER_GAINTABLE_NACK as NACK;
    for (version, before) in [(0x5eed_0110, false), (0x5eed_0111, true)] {
        let (renderer, _tcp) = super::test_ports::datagram_renderer();
        renderer
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let (meta, [first, second]) = in_two_chunks(version);
        let begin = [
            message(GAIN_TABLE_META, OscType::String(meta)),
            message(GAIN_TABLE_CHUNK, OscType::Blob(first)),
        ];
        let mut model = Live::new(crate::model::app_state::AppState::new(Vec::new()));
        let stats = OscStats::new();
        if before {
            for m in &begin {
                handle_message(m, &mut model, &stats, &mut PacketOutcome::default());
            }
        }
        let live = Arc::new(Mutex::new(model));
        let (port, _tx, mut worker) = spawn_listener(
            live.clone(),
            Arc::new(|| {}),
            stats,
            ListenerConfig {
                listen_port: 0,
                register: Some(renderer.local_addr().unwrap()),
                metering: false,
                playout_sync: true,
            },
        )
        .unwrap();
        let send = |packet: OscPacket| {
            let bytes = rosc::encoder::encode(&packet).unwrap();
            renderer.send_to(&bytes, ("127.0.0.1", port)).unwrap();
        };
        if !before {
            // Together: the first request is then for the second chunk alone.
            send(OscPacket::Bundle(OscBundle {
                timetag: OscTime {
                    seconds: 0,
                    fractional: 1,
                },
                content: begin.into_iter().map(OscPacket::Message).collect(),
            }));
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut buf = [0; 4096];
        let asked = loop {
            assert!(Instant::now() < deadline, "not asked for");
            let Ok((n, _)) = renderer.recv_from(&mut buf) else {
                continue;
            };
            if let Ok((_, OscPacket::Message(m))) = rosc::decoder::decode_udp(&buf[..n])
                && m.addr == NACK
            {
                break m.args;
            }
        };
        assert_eq!(asked, [OscType::Int(version as i32), OscType::Int(1)]);
        let last = message(GAIN_TABLE_CHUNK, OscType::Blob(second));
        send(OscPacket::Message(last));
        while live.lock().unwrap().gain_tables.is_empty() {
            assert!(Instant::now() < deadline, "not completed");
            std::thread::sleep(Duration::from_millis(5));
        }
        worker.shutdown();
    }
}

use crate::osc_contract::{
    STATE_DEBUG_SPEAKER_GAINTABLE_CHUNK as GAIN_TABLE_CHUNK,
    STATE_DEBUG_SPEAKER_GAINTABLE_META as GAIN_TABLE_META,
};

fn message(address: &str, arg: OscType) -> OscMessage {
    OscMessage {
        addr: address.into(),
        args: vec![arg],
    }
}
