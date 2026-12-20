use super::*;
use renderer::test_support::{TempDir, fixture_control};
use std::time::Duration;

/// The engine socket, a registry with two clients (the one that writes
/// and a bystander), and the bystander's socket.
struct Wire {
    engine: Arc<UdpSocket>,
    clients: Arc<OscClientRegistry>,
    writer: std::net::SocketAddr,
    bystander: UdpSocket,
    gaintable_cache: Arc<GaintableCache>,
}

fn wire() -> Wire {
    let engine = UdpSocket::bind("127.0.0.1:0").unwrap();
    // As OscSender's socket: without it macOS refuses the live-state
    // bundle (EMSGSIZE above net.inet.udp.maxdgram) and nothing arrives.
    crate::osc::transport::ensure_send_buffer(&engine);
    let engine = Arc::new(engine);
    let writer = UdpSocket::bind("127.0.0.1:0").unwrap();
    let bystander = UdpSocket::bind("127.0.0.1:0").unwrap();
    bystander
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(60)));
    clients.register(&Peer::Udp(writer.local_addr().unwrap()));
    clients.register(&Peer::Udp(bystander.local_addr().unwrap()));
    Wire {
        engine,
        clients,
        writer: writer.local_addr().unwrap(),
        bystander,
        gaintable_cache: Arc::new(GaintableCache::new()),
    }
}

fn send(
    wire: &Wire,
    control: &Arc<RendererControl>,
    addr: &str,
    args: Vec<OscType>,
) -> ControlOutcome {
    handle_control_message(
        &OscMessage {
            addr: addr.to_string(),
            args,
        },
        &Peer::Udp(wire.writer),
        control,
        None,
        &mut RealtimeSeqState::default(),
        &mut HrtfUpload::default(),
        &mut FileUpload::default(),
        &wire.engine,
        &wire.clients,
        &wire.gaintable_cache,
    )
}

/// A maximum-size `backend/file/put`, sent through the control listener's
/// real UDP socket, is received whole, written and acknowledged: the
/// datagram is well over the 4 KiB the listener used to read.
#[test]
fn a_maximum_size_backend_file_put_crosses_the_socket() {
    use crate::osc::test_support::{SERIAL, listening_sender};
    // The listener registers in the process-wide port registry and its
    // drop consumes the resume target, like the yield tests.
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("orender-osc-big-put");
    let control = fixture_control();
    control.set_config_path(dir.join("config.yaml"));
    let (sender, port) = listening_sender(&control);

    let content = "x".repeat(BACKEND_FILE_MAX_BYTES);
    let put = rosc::encoder::encode(&rosc::OscPacket::Message(OscMessage {
        addr: osc_contract::CONTROL_BACKEND_FILE_PUT.to_string(),
        args: vec![
            OscType::String("test".into()),
            OscType::String("script".into()),
            OscType::String("big.lua".into()),
            OscType::String(content.clone()),
        ],
    }))
    .unwrap();
    assert!(put.len() > BACKEND_FILE_MAX_BYTES);
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    // A client has the same send limit to lift as the engine.
    crate::osc::transport::ensure_send_buffer(&client);
    client.send_to(&put, ("127.0.0.1", port)).unwrap();

    let ack = awaited(&client, osc_contract::STATE_BACKEND_FILE_CONTENT)
        .expect("the put is acknowledged");
    assert_eq!(ack.args.get(3), Some(&OscType::String(content.clone())));
    let path = backend_files::resolve(Some(&dir), "test", "big.lua", false).unwrap();
    assert_eq!(std::fs::read_to_string(path).unwrap(), content);

    drop(sender);
}

/// The first message on `addr` the socket receives. A reply produced on
/// the listener thread arrives when that thread gets to it, so this waits
/// for it rather than for the socket to go quiet like [`received`].
fn awaited(socket: &UdpSocket, addr: &str) -> Option<OscMessage> {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut buf = vec![0u8; 70_000];
    socket
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    while std::time::Instant::now() < deadline {
        let Ok(len) = socket.recv(&mut buf) else {
            continue;
        };
        if let Ok((_, rosc::OscPacket::Message(msg))) = rosc::decoder::decode_udp(&buf[..len])
            && msg.addr == addr
        {
            return Some(msg);
        }
    }
    None
}

/// Every message the bystander receives until the socket goes quiet.
fn received(socket: &UdpSocket) -> Vec<OscMessage> {
    received_with(socket, None)
}

/// As [`received`], for an answer the listener thread produces when it
/// gets to it: with `awaited`, a quiet socket ends the wait only once a
/// message on that address has come (or after ten seconds, with what
/// came). A loaded machine can leave the socket quiet for longer than
/// the pause that ends [`received`] before the answer starts.
fn received_with(socket: &UdpSocket, awaited: Option<&str>) -> Vec<OscMessage> {
    fn flatten(packet: rosc::OscPacket, out: &mut Vec<OscMessage>) {
        match packet {
            rosc::OscPacket::Message(msg) => out.push(msg),
            rosc::OscPacket::Bundle(bundle) => {
                for inner in bundle.content {
                    flatten(inner, out);
                }
            }
        }
    }
    let mut out = Vec::new();
    let mut buf = vec![0u8; 70_000];
    socket
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut pending = awaited;
    loop {
        match socket.recv(&mut buf) {
            Ok(len) => {
                let (_, packet) = rosc::decoder::decode_udp(&buf[..len]).expect("valid OSC");
                flatten(packet, &mut out);
                // An awaited answer that never comes ends the wait even
                // on a socket that never goes quiet.
                if pending.is_some() && std::time::Instant::now() >= deadline {
                    break;
                }
            }
            Err(_) => {
                if pending.is_some_and(|addr| out.iter().any(|m| m.addr == addr)) {
                    pending = None;
                }
                if pending.is_none() || std::time::Instant::now() >= deadline {
                    break;
                }
            }
        }
    }
    out
}

fn state_json(messages: &[OscMessage], addr: &str) -> Option<serde_json::Value> {
    messages.iter().rev().find(|m| m.addr == addr).map(|m| {
        let Some(OscType::String(json)) = m.args.first() else {
            panic!("{addr} carries no JSON");
        };
        serde_json::from_str(json).expect("valid JSON")
    })
}

fn saw_dirty(messages: &[OscMessage]) -> bool {
    messages
        .iter()
        .any(|m| m.addr == osc_contract::STATE_CONFIG_SAVED && m.args == [OscType::Int(0)])
}

#[test]
fn a_generator_param_write_reaches_the_other_clients() {
    let control = fixture_control();
    control.live.write().options.object_generator_id = "pad".to_string();
    let wire = wire();
    let generation = control.live_state_generation();
    send(
        &wire,
        &control,
        osc_contract::CONTROL_OBJECT_GENERATOR_PARAM,
        vec![OscType::String("strength".into()), OscType::Float(0.25)],
    );
    // The Save button lights on every client right away …
    assert!(saw_dirty(&received(&wire.bystander)));
    // … and the value is queued for the OSC loop's next live-state
    // bundle, which is what the loop broadcasts on a generation change.
    assert_ne!(control.live_state_generation(), generation);
    broadcast_live_state(&control, None, &wire.engine, &wire.clients);
    let renderer = state_json(&received(&wire.bystander), osc_contract::STATE_RENDERER)
        .expect("bundle carries /state/renderer");
    assert_eq!(
        renderer["objectGeneratorParamValuesById"]["pad"]["strength"],
        0.25
    );
}

#[test]
fn a_monitoring_rate_write_broadcasts_the_bundle_to_the_other_clients() {
    let control = fixture_control();
    let wire = wire();
    send(
        &wire,
        &control,
        osc_contract::CONTROL_METERING_RATE_HZ,
        vec![OscType::Float(12.0)],
    );
    let messages = received(&wire.bystander);
    // A cadence is view state: it never lights the Save button.
    assert!(!saw_dirty(&messages));
    assert!(
        !control
            .config_dirty
            .load(std::sync::atomic::Ordering::Relaxed)
    );
    let monitoring = state_json(&messages, osc_contract::STATE_MONITORING)
        .expect("the bundle went out with the write");
    assert_eq!(monitoring["meterRateHz"], 12.0);
}

#[test]
fn a_registry_option_write_waits_for_save_and_reaches_the_other_clients() {
    let dir = TempDir::new("orender-dispatch-option-persist");
    let control = fixture_control();
    let wire = wire();
    let path = dir.join("config.yaml");
    std::fs::write(&path, "render:\n  some_future_key: 42\n").unwrap();
    control.set_config_path(path.clone());

    // The legacy dedicated address is an alias of `/control/option`.
    send(
        &wire,
        &control,
        osc_contract::CONTROL_SURROUND_PLACEMENT,
        vec![OscType::String("back".into())],
    );
    let messages = received(&wire.bystander);
    assert!(saw_dirty(&messages));
    let renderer = state_json(&messages, osc_contract::STATE_RENDERER)
        .expect("the bundle went out with the write");
    assert_eq!(renderer["options"]["surround_placement"], "back");
    // An option changes what is heard: it waits for the Save button.
    let written = std::fs::read_to_string(&path).unwrap();
    assert_eq!(written, "render:\n  some_future_key: 42\n");

    // The same value again changes nothing, so it lights nothing.
    control.mark_clean();
    send(
        &wire,
        &control,
        osc_contract::CONTROL_SURROUND_PLACEMENT,
        vec![OscType::String("back".into())],
    );
    assert!(!saw_dirty(&received(&wire.bystander)));
}

/// A realtime speaker gain for a speaker of the layout is stored; one
/// past it (a slider left over from a larger layout) is refused, and
/// stores neither its gain nor its sequence number.
#[test]
fn a_realtime_speaker_gain_past_the_layout_is_refused() {
    let control = fixture_control();
    let wire = wire();
    let speakers = control.with_editable_layout(|layout| layout.speakers.len());
    assert!(speakers > 0);
    let gain = |idx: i32, value: f32, seq: i32| {
        send(
            &wire,
            &control,
            osc_contract::CONTROL_REALTIME_SPEAKER_GAIN,
            vec![OscType::Int(idx), OscType::Float(value), OscType::Int(seq)],
        )
    };
    gain(speakers as i32, 0.5, 1);
    gain(4095, 0.5, 1);
    assert!(control.live.read().speakers.is_empty());
    gain(speakers as i32 - 1, 0.5, 1);
    assert_eq!(control.live.read().speakers[&(speakers - 1)].gain, 0.5);
    assert_eq!(control.live.read().speakers.len(), 1);
}

#[test]
fn both_master_gain_addresses_share_one_validation() {
    let control = fixture_control();
    let wire = wire();
    control.live.write().master_gain = 0.5;
    send(
        &wire,
        &control,
        osc_contract::CONTROL_REALTIME_MASTER_GAIN,
        vec![OscType::Float(f32::NAN), OscType::Int(1)],
    );
    send(
        &wire,
        &control,
        osc_contract::CONTROL_GAIN,
        vec![OscType::Float(-1.0)],
    );
    assert_eq!(control.live.read().master_gain, 0.5);
    assert!(!saw_dirty(&received(&wire.bystander)));

    let generation = control.live_state_generation();
    send(
        &wire,
        &control,
        osc_contract::CONTROL_REALTIME_MASTER_GAIN,
        vec![OscType::Float(0.75), OscType::Int(2)],
    );
    assert_eq!(control.live.read().master_gain, 0.75);
    // Above the ceiling, through the registry's address: rejected like
    // the realtime one, not clamped.
    send(
        &wire,
        &control,
        osc_contract::CONTROL_GAIN,
        vec![OscType::Float(runtime_control::osc::MAX_LINEAR_GAIN * 2.0)],
    );
    assert_eq!(control.live.read().master_gain, 0.75);
    let messages = received(&wire.bystander);
    assert!(saw_dirty(&messages));
    assert!(
        messages
            .iter()
            .any(|m| m.addr == osc_contract::STATE_REALTIME_MASTER_GAIN)
    );
    assert_ne!(control.live_state_generation(), generation);
}

/// Datagrams nested thousands of levels deep, in bundles and in arrays,
/// are dropped and the listener goes on answering. Decoded, either one
/// overflows the listener thread's stack, which aborts the whole process;
/// only the larger receive buffer lets a datagram hold that many levels.
#[test]
fn a_deeply_nested_datagram_does_not_take_the_listener_down() {
    use crate::osc::test_support::{SERIAL, listening_sender};
    use osc_contract::nesting::{nested_arrays, nested_bundles};
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    let (sender, port) = listening_sender(&control);

    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    crate::osc::transport::ensure_send_buffer(&client);
    for nested in [nested_bundles(3_000), nested_arrays(30_000)] {
        assert_eq!(nested.len(), 60_008);
        client.send_to(&nested, ("127.0.0.1", port)).unwrap();
    }

    let heartbeat = rosc::encoder::encode(&rosc::OscPacket::Message(OscMessage {
        addr: osc_contract::HEARTBEAT.to_string(),
        args: vec![],
    }))
    .unwrap();
    client.send_to(&heartbeat, ("127.0.0.1", port)).unwrap();
    assert!(
        awaited(&client, osc_contract::HEARTBEAT_UNKNOWN).is_some(),
        "the listener still answers"
    );

    drop(sender);
}

/// Argument lists: a few a control plausibly accepts, so that changes are
/// applied, and the ways a sender gets them wrong — none at all, too few,
/// the wrong type, a non-finite number, out of range, and many.
fn argument_lists() -> Vec<Vec<OscType>> {
    vec![
        vec![OscType::Int(0)],
        vec![OscType::Float(0.5)],
        vec![OscType::String("1".into())],
        vec![],
        vec![OscType::Int(1)],
        vec![OscType::Int(-1)],
        vec![OscType::Int(i32::MAX)],
        vec![OscType::Float(f32::NAN)],
        vec![OscType::Float(f32::INFINITY)],
        vec![OscType::Double(-1e300)],
        vec![OscType::String(String::new())],
        vec![OscType::String("x".into())],
        vec![OscType::Nil],
        vec![OscType::Blob(vec![0; 3])],
        (0..32).map(OscType::Int).collect(),
        (0..32).map(|i| OscType::String(i.to_string())).collect(),
    ]
}

/// Process lifecycle commands act on the whole test process (shutdown,
/// restart and standby flags) and read no argument but the log level's.
const PROCESS_COMMANDS: &[&str] = &[
    osc_contract::CONTROL_RELOAD_CONFIG,
    osc_contract::CONTROL_RESTART,
    osc_contract::CONTROL_QUIT,
    osc_contract::CONTROL_YIELD_PORT,
    osc_contract::CONTROL_RESUME,
];

/// Every control address a sender can reach: the contract's, minus the
/// process lifecycle commands, plus each prefixed family's real fields —
/// the registry's prefixed rows and the hand-wired ones — and a few
/// malformed instances of each family. The contract lists the families by
/// prefix only, so without the real fields their handlers go unswept.
fn control_addresses() -> Vec<String> {
    let mut addresses: Vec<String> = osc_contract::ALL_CONTROL
        .iter()
        .filter(|address| !PROCESS_COMMANDS.contains(address))
        .map(|address| address.to_string())
        .collect();
    let registry_fields =
        renderer::options::LIVE_OPTIONS
            .iter()
            .filter_map(|spec| match spec.legacy_control_addr {
                renderer::options::LegacyAddr::Prefixed { prefix, tail } => {
                    Some(format!("{prefix}{tail}"))
                }
                _ => None,
            });
    addresses.extend(registry_fields);
    // Hand-wired fields, outside the registry.
    for (prefix, tail) in [
        (osc_contract::CONTROL_HYBRID_PREFIX, "curve"),
        (osc_contract::CONTROL_HYBRID_PREFIX, "external_backend"),
        (osc_contract::CONTROL_HYBRID_PREFIX, "internal_backend"),
        (osc_contract::CONTROL_DISTANCE_DIFFUSE_PREFIX, "threshold"),
        (osc_contract::CONTROL_OBJECT_PREFIX, "1/mute"),
        (osc_contract::CONTROL_OBJECT_PREFIX, "0/mute"),
        (osc_contract::CONTROL_OBJECT_PREFIX, "-1/mute"),
        (osc_contract::CONTROL_OBJECT_PREFIX, "4294967296/mute"),
    ] {
        addresses.push(format!("{prefix}{tail}"));
    }
    // And what a sender gets wrong under each family.
    for prefix in [
        osc_contract::CONTROL_OBJECT_PREFIX,
        osc_contract::CONTROL_DISTANCE_DIFFUSE_PREFIX,
        osc_contract::CONTROL_HYBRID_PREFIX,
        osc_contract::CONTROL_RENDER_EVALUATION_CARTESIAN_PREFIX,
        osc_contract::CONTROL_RENDER_EVALUATION_POLAR_PREFIX,
    ] {
        for suffix in ["", "1", "x", "x/y/z", "x/mute"] {
            addresses.push(format!("{prefix}{suffix}"));
        }
    }
    addresses.sort();
    addresses.dedup();
    addresses
}

/// The address list reaches the prefixed families' real fields, not only
/// the contract's exact addresses: one per registry row with a prefixed
/// address, and the hand-wired hybrid curve.
#[test]
fn the_sweeps_reach_every_prefixed_field() {
    let addresses = control_addresses();
    let prefixed = renderer::options::LIVE_OPTIONS
        .iter()
        .filter(|spec| {
            matches!(
                spec.legacy_control_addr,
                renderer::options::LegacyAddr::Prefixed { .. }
            )
        })
        .count();
    assert!(
        prefixed > 5,
        "the registry declares prefixed fields: {prefixed}"
    );
    let in_families = |prefix: &str| {
        addresses
            .iter()
            .filter(|a| a.starts_with(prefix) && a.len() > prefix.len() + 1)
            .count()
    };
    assert!(in_families(osc_contract::CONTROL_HYBRID_PREFIX) > 3);
    assert!(addresses.contains(&format!("{}curve", osc_contract::CONTROL_HYBRID_PREFIX)));
    assert!(in_families(osc_contract::CONTROL_RENDER_EVALUATION_CARTESIAN_PREFIX) >= 4);
}

/// A control datagram is untrusted: whatever its arguments, the handler
/// ignores or applies it and never panics, which would end the control
/// listener thread and leave the engine deaf to every client.
#[test]
fn no_control_address_panics_on_malformed_arguments() {
    // The sweep drives the process-global overlay and port registry too.
    let _overlay = crate::overlay::TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _serial = crate::osc::test_support::SERIAL
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dir = tempfile_dir("control-sweep");
    let control = fixture_control();
    // Save, profiles and backend files write beside the config: here.
    control.set_config_path(dir.join("config.yaml"));
    let wire = wire();

    let addresses = control_addresses();

    let mut sent = 0;
    for address in &addresses {
        for args in argument_lists() {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                send(&wire, &control, address, args.clone())
            }));
            assert!(
                outcome.is_ok(),
                "{address} with {args:?} panicked the control handler"
            );
            sent += 1;
        }
    }
    assert!(sent > 1000, "too few cases to mean anything: {sent}");
}

/// What may write `config.yaml` without the Save button
/// (docs/persistence-policy.md): the Save itself, the profile operations,
/// and the view-state exceptions — head-tracker recenter and calibration,
/// and the monitoring cadences.
const WRITES_CONFIG: &[&str] = &[
    osc_contract::CONTROL_SAVE_CONFIG,
    osc_contract::CONTROL_PROFILE_SWITCH,
    osc_contract::CONTROL_PROFILE_CREATE,
    osc_contract::CONTROL_PROFILE_DELETE,
    osc_contract::CONTROL_PROFILE_RENAME,
    osc_contract::CONTROL_HEAD_RECENTER,
    osc_contract::CONTROL_HEAD_CALIBRATE,
    osc_contract::CONTROL_METERING_RATE_HZ,
    osc_contract::CONTROL_DIAG_RATE_HZ,
];

/// The persistence policy, checked where it is enforced: no control
/// message but the ones it names changes `config.yaml`, whatever its
/// arguments. A render or engine change marks the config dirty and waits
/// for the Save. The source tripwire (runtime_control's
/// persistence_policy.rs) lists the writers; this watches the file.
#[test]
fn only_save_profiles_and_view_state_change_the_config_file() {
    let _overlay = crate::overlay::TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _serial = crate::osc::test_support::SERIAL
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dir = tempfile_dir("persistence-net");
    let config = dir.join("config.yaml");
    let original = "render:\n  ramp_mode: sample\n";
    std::fs::write(&config, original).unwrap();
    let control = fixture_control();
    control.set_config_path(config.clone());
    let wire = wire();

    let addresses = control_addresses();
    let mut writers_seen = Vec::new();
    let mut violations = Vec::new();
    for address in &addresses {
        let address = address.as_str();
        for args in argument_lists() {
            let _ = send(&wire, &control, address, args.clone());
            let now = std::fs::read_to_string(&config).unwrap_or_default();
            if now != original {
                if WRITES_CONFIG.contains(&address) {
                    writers_seen.push(address);
                } else {
                    violations.push(format!("{address} {args:?}"));
                }
                std::fs::write(&config, original).unwrap();
            }
            // A profile operation may move the control to another file.
            control.set_config_path(config.clone());
        }
    }
    assert!(
        violations.is_empty(),
        "these controls wrote config.yaml without the Save button; mark the config \
         dirty instead, or name the write in docs/persistence-policy.md's \
         exceptions with its reason:\n{}",
        violations.join("\n")
    );
    // The net must see a write when one happens, or it proves nothing.
    assert!(
        writers_seen.contains(&osc_contract::CONTROL_SAVE_CONFIG),
        "Save never changed the file: the check is not watching the right file"
    );
}

fn tempfile_dir(tag: &str) -> TempDir {
    TempDir::new(&format!("orender-{tag}"))
}

/// What a control came to, as its sender is told: taken, refused with a
/// reason, or taken by nobody.
#[test]
fn every_control_comes_back_with_an_outcome() {
    let control = fixture_control();
    let wire = wire();
    assert_eq!(
        send(&wire, &control, osc_contract::CONTROL_UNKNOWN, vec![]),
        ControlOutcome::Unhandled
    );
    assert!(matches!(
        send(
            &wire,
            &control,
            osc_contract::CONTROL_OVERLAY_ENABLED,
            vec![OscType::String("yes".into())],
        ),
        ControlOutcome::Invalid(_)
    ));
    let ControlOutcome::Invalid(reason) = send(
        &wire,
        &control,
        osc_contract::CONTROL_OPTION,
        vec![OscType::String("no_such_option".into()), OscType::Int(1)],
    ) else {
        panic!("an unknown option key is refused");
    };
    assert!(reason.contains("no_such_option"), "got: {reason}");
    assert_eq!(
        send(
            &wire,
            &control,
            osc_contract::CONTROL_OVERLAY_ENABLED,
            vec![OscType::Int(1)],
        ),
        ControlOutcome::Handled
    );
    // Well formed, but no tracker pose to take yet: not applied, and
    // only a malformed step is invalid.
    control.live.write().binaural.tracking.source = renderer::binaural::HeadTrackingSource::Nx;
    assert!(matches!(
        send(&wire, &control, osc_contract::CONTROL_HEAD_RECENTER, vec![]),
        ControlOutcome::NotApplied(_)
    ));
    assert!(matches!(
        send(
            &wire,
            &control,
            osc_contract::CONTROL_HEAD_CALIBRATE,
            vec![OscType::String("front".into())],
        ),
        ControlOutcome::NotApplied(_)
    ));
    assert!(matches!(
        send(
            &wire,
            &control,
            osc_contract::CONTROL_HEAD_CALIBRATE,
            vec![OscType::String("junk".into())],
        ),
        ControlOutcome::Invalid(_)
    ));
}

/// A grouped option write applies the pairs it can and reports the ones
/// it dropped, rather than one silently masking the other.
#[test]
fn a_grouped_option_write_reports_the_pair_it_refused() {
    let control = fixture_control();
    let wire = wire();
    let ControlOutcome::Invalid(reason) = send(
        &wire,
        &control,
        osc_contract::CONTROL_OPTIONS,
        vec![
            OscType::String("ramp_mode".into()),
            OscType::String("frame".into()),
            OscType::String("ramp_mode".into()),
            OscType::String("no_such_mode".into()),
        ],
    ) else {
        panic!("the invalid pair is reported");
    };
    assert!(reason.contains("ramp_mode"), "got: {reason}");
}

/// Single state updates go out with the next generation, `full = 0`; a
/// broadcast snapshot closes on the one after, `full = 1`; a snapshot sent
/// to one client reports the current one and moves nothing.
#[test]
fn state_updates_and_snapshots_carry_the_generation_in_sequence() {
    let control = fixture_control();
    let wire = wire();
    let generations = |messages: &[OscMessage]| -> Vec<(i32, i32, i32, i32)> {
        messages
            .iter()
            .filter(|m| m.addr == osc_contract::STATE_GENERATION)
            .map(|m| match m.args[..] {
                [
                    OscType::Int(g),
                    OscType::Int(full),
                    OscType::Int(part),
                    OscType::Int(parts),
                ] => (g, full, part, parts),
                _ => panic!("malformed generation: {:?}", m.args),
            })
            .collect()
    };
    let start = wire.clients.state_generation() as i32;
    broadcast_int(
        &wire.engine,
        &wire.clients,
        osc_contract::STATE_CONFIG_SAVED,
        0,
    );
    broadcast_string(
        &wire.engine,
        &wire.clients,
        osc_contract::STATE_LOG_LEVEL,
        "info",
    );
    broadcast_live_state(&control, None, &wire.engine, &wire.clients);
    assert_eq!(
        generations(&received(&wire.bystander)),
        [
            (start + 1, 0, 0, 1),
            (start + 2, 0, 0, 1),
            (start + 3, 1, 0, 1)
        ]
    );

    crate::osc::export::send_live_state_to(
        &control,
        None,
        &wire.engine,
        &wire.clients,
        &Peer::Udp(wire.bystander.local_addr().unwrap()),
    );
    let messages = received(&wire.bystander);
    assert_eq!(generations(&messages), [(start + 3, 1, 0, 1)]);
    assert_eq!(
        messages.last().map(|m| m.addr.as_str()),
        Some(osc_contract::STATE_SNAPSHOT_COMPLETE),
        "the snapshot still ends on its marker"
    );
}

/// Through the real listener: a refused control is answered to its sender
/// with the address and a code, the heartbeat ack carries the generation,
/// and a refresh brings the snapshot back.
#[test]
fn the_listener_answers_refusals_acks_with_the_generation_and_refreshes() {
    use crate::osc::test_support::{SERIAL, listening_sender};
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let control = fixture_control();
    let (sender, port) = listening_sender(&control);
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    let send_to_engine = |addr: &str, args: Vec<OscType>| {
        let bytes = rosc::encoder::encode(&rosc::OscPacket::Message(OscMessage {
            addr: addr.to_string(),
            args,
        }))
        .unwrap();
        client.send_to(&bytes, ("127.0.0.1", port)).unwrap();
    };
    let error = |code: &str| {
        let reply = awaited(&client, osc_contract::STATE_CONTROL_ERROR)
            .expect("a refused control is answered");
        assert_eq!(reply.args.get(1), Some(&OscType::String(code.to_string())));
        assert_conforms(&reply);
        reply
    };

    send_to_engine(osc_contract::CONTROL_UNKNOWN, vec![]);
    let reply = error(osc_contract::CONTROL_ERROR_UNKNOWN_ADDRESS);
    assert_eq!(
        reply.args.first(),
        Some(&OscType::String(osc_contract::CONTROL_UNKNOWN.into()))
    );
    send_to_engine(
        osc_contract::CONTROL_OVERLAY_ENABLED,
        vec![OscType::String("yes".into())],
    );
    error(osc_contract::CONTROL_ERROR_INVALID_ARGUMENTS);
    // Catalogued, but only a host with audio output takes it.
    send_to_engine(
        osc_contract::CONTROL_AUDIO_OUTPUT_DEVICE,
        vec![OscType::String("hw:0".into())],
    );
    error(osc_contract::CONTROL_ERROR_NOT_APPLIED);
    // Well formed, but the tracker has sent no pose to calibrate with.
    send_to_engine(
        osc_contract::CONTROL_HEAD_CALIBRATE,
        vec![OscType::String("left".into())],
    );
    let reply = error(osc_contract::CONTROL_ERROR_NOT_APPLIED);
    assert!(
        matches!(reply.args.get(2), Some(OscType::String(m)) if m.contains("head/calibrate") && m.contains("not sent a pose")),
        "the capture's reason comes back: {:?}",
        reply.args
    );

    let local_port = i32::from(client.local_addr().unwrap().port());
    send_to_engine(osc_contract::REGISTER, vec![OscType::Int(local_port)]);
    send_to_engine(osc_contract::HEARTBEAT, vec![OscType::Int(local_port)]);
    let ack = awaited(&client, osc_contract::HEARTBEAT_ACK).expect("the heartbeat is acked");
    assert!(
        matches!(ack.args[..], [OscType::Int(_), OscType::Int(_)]),
        "epoch and generation: {:?}",
        ack.args
    );

    // Whatever the registration sent is read; the refresh is what follows.
    let _ = received(&client);
    send_to_engine(
        osc_contract::CONTROL_STATE_REFRESH,
        vec![OscType::Int(local_port)],
    );
    // The listener answers when it gets to the request: wait for the
    // snapshot's end, then for the socket to go quiet.
    let messages = received_with(&client, Some(osc_contract::STATE_SNAPSHOT_COMPLETE));
    assert!(
        messages
            .iter()
            .any(|m| m.addr == osc_contract::STATE_SNAPSHOT_COMPLETE),
        "the refresh brings the snapshot back"
    );
    assert!(
        !messages.iter().any(|m| m.addr == osc_contract::LOG),
        "and nothing else"
    );

    drop(sender);
}

/// `msg` carries the arguments the contract's shape table gives its
/// address: the types in order, and a JSON argument that parses.
fn assert_conforms(msg: &OscMessage) {
    use osc_contract::shapes::Arg;
    let shape = osc_contract::shapes::state(&msg.addr)
        .unwrap_or_else(|| panic!("{} has no shape in the contract", msg.addr));
    assert!(
        msg.args.len() >= shape.len(),
        "{}: {:?} is shorter than {shape:?}",
        msg.addr,
        msg.args
    );
    for (arg, kind) in msg.args.iter().zip(shape) {
        let conforms = match (kind, arg) {
            (Arg::Int, OscType::Int(_))
            | (Arg::Float, OscType::Float(_))
            | (Arg::String, OscType::String(_))
            | (Arg::Blob, OscType::Blob(_)) => true,
            (Arg::Json, OscType::String(json)) => {
                serde_json::from_str::<serde_json::Value>(json).is_ok()
            }
            _ => false,
        };
        assert!(conforms, "{}: {arg:?} is not {kind:?}", msg.addr);
    }
}

/// What the engine sends is what the contract says it sends, so the
/// shapes Studio's conformance test feeds its parser are the real ones.
#[test]
fn the_snapshot_and_state_updates_match_the_contract_shapes() {
    let control = fixture_control();
    let wire = wire();
    broadcast_live_state(&control, None, &wire.engine, &wire.clients);
    broadcast_int(
        &wire.engine,
        &wire.clients,
        osc_contract::STATE_CONFIG_SAVED,
        1,
    );
    let messages = received(&wire.bystander);
    assert!(
        messages
            .iter()
            .any(|m| m.addr == osc_contract::STATE_SNAPSHOT_COMPLETE)
    );
    for msg in &messages {
        // Per-object mutes are a family, not a catalogued address.
        if msg.addr.starts_with("/omniphony/state/object/") {
            continue;
        }
        assert_conforms(msg);
    }
}

/// The interleaving the publication lock is for: a snapshot asked for
/// while another publication is under way is captured when its turn
/// comes, not when it was asked for. Captured early, it would carry the
/// state from before a change made meanwhile under a count higher than
/// the change's own, and a client would take the older state for current.
#[test]
fn a_snapshot_captures_the_state_of_its_turn_under_the_lock() {
    use std::sync::mpsc;
    let control = fixture_control();
    control.live.write().master_gain = 1.0;
    let wire = wire();
    let (entered_tx, entered) = mpsc::channel();
    let (release, release_rx) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        // A publication in progress, holding the lock.
        let clients = &wire.clients;
        let held = scope.spawn(move || {
            clients.publish(|generation| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                generation.advance()
            })
        });
        entered.recv().unwrap();
        // A snapshot asked for now has to wait its turn …
        let snapshot =
            scope.spawn(|| broadcast_live_state(&control, None, &wire.engine, &wire.clients));
        std::thread::sleep(Duration::from_millis(100));
        // … so the change made while it waits is in it.
        control.live.write().master_gain = 0.5;
        release.send(()).unwrap();
        let held_generation = held.join().unwrap();
        snapshot.join().unwrap();
        assert_eq!(wire.clients.state_generation(), held_generation + 1);
    });
    let messages = received(&wire.bystander);
    let renderer = state_json(&messages, osc_contract::STATE_RENDERER).expect("a snapshot");
    assert_eq!(renderer["masterGain"], 0.5);
}

/// Several values captured together go out one datagram each, numbered
/// in sequence: together, a recompute's renderer, layout and speakers
/// could outgrow a datagram.
#[test]
fn values_published_together_go_out_one_numbered_datagram_each() {
    let wire = wire();
    let start = wire.clients.state_generation() as i32;
    crate::osc::transport::publish_state(&wire.engine, &wire.clients, || {
        [osc_contract::STATE_RENDERER, osc_contract::STATE_LAYOUT]
            .into_iter()
            .map(|addr| OscMessage {
                addr: addr.to_string(),
                args: vec![OscType::String("{}".into())],
            })
            .collect()
    });
    let mut buf = vec![0u8; 70_000];
    let mut numbered = Vec::new();
    while let Ok(len) = wire.bystander.recv(&mut buf) {
        let (_, rosc::OscPacket::Bundle(bundle)) = rosc::decoder::decode_udp(&buf[..len]).unwrap()
        else {
            panic!("a state update is a bundle");
        };
        let [
            rosc::OscPacket::Message(value),
            rosc::OscPacket::Message(generation),
        ] = &bundle.content[..]
        else {
            panic!("one value and its generation per datagram");
        };
        assert_conforms(generation);
        numbered.push((value.addr.clone(), generation.args[0].clone()));
        if numbered.len() == 2 {
            break;
        }
    }
    assert_eq!(
        numbered,
        [
            (
                osc_contract::STATE_RENDERER.to_string(),
                OscType::Int(start + 1)
            ),
            (
                osc_contract::STATE_LAYOUT.to_string(),
                OscType::Int(start + 2)
            ),
        ]
    );
}
