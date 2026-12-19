//! Process-lifecycle controls from another machine (#680, step 4).

use super::*;
use renderer::test_support::fixture_control;

fn outcome(addr: &str, from: &Peer) -> ControlOutcome {
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    handle_control_message(
        &OscMessage {
            addr: addr.to_string(),
            args: Vec::new(),
        },
        from,
        &fixture_control(),
        None,
        &mut RealtimeSeqState::default(),
        &mut HrtfUpload::default(),
        &mut FileUpload::default(),
        &socket,
        &Arc::new(OscClientRegistry::new(std::time::Duration::from_secs(60))),
        &Arc::new(GaintableCache::new()),
    )
}

/// Refused from another machine, before anything happens: the request
/// flags (process-wide) are left as they were. The local path is the
/// engine's existing behaviour and would stop the test process.
#[test]
fn lifecycle_controls_from_another_machine_are_not_allowed() {
    let remote = Peer::Udp("192.0.2.10:9000".parse().unwrap());
    let standby_before = sys::shutdown::is_standby_requested();
    for addr in [
        osc_contract::CONTROL_QUIT,
        osc_contract::CONTROL_YIELD_PORT,
        osc_contract::CONTROL_RESUME,
    ] {
        assert!(
            matches!(outcome(addr, &remote), ControlOutcome::NotAllowed(_)),
            "{addr} from another machine"
        );
    }
    assert_eq!(sys::shutdown::is_standby_requested(), standby_before);
}

fn outcome_on(
    control: &Arc<RendererControl>,
    addr: &str,
    args: Vec<OscType>,
    from: &Peer,
) -> ControlOutcome {
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    handle_control_message(
        &OscMessage {
            addr: addr.to_string(),
            args,
        },
        from,
        control,
        None,
        &mut RealtimeSeqState::default(),
        &mut HrtfUpload::default(),
        &mut FileUpload::default(),
        &socket,
        &Arc::new(OscClientRegistry::new(std::time::Duration::from_secs(60))),
        &Arc::new(GaintableCache::new()),
    )
}

/// The remote-code chain the policy exists for: from another machine,
/// naming a bridge is refused and leaves the requested bridges as they
/// were, and so is the restart that would load it. From this machine the
/// same control is taken.
#[test]
fn bridges_are_named_from_this_machine_only() {
    let control = fixture_control();
    let remote = Peer::Udp("192.0.2.10:9000".parse().unwrap());
    let local = Peer::Udp("127.0.0.1:9000".parse().unwrap());
    let library = || vec![OscType::String("/tmp/planted_bridge.so".into())];
    let before = control.bridge_paths();
    for addr in [
        osc_contract::CONTROL_RENDER_BRIDGE_PATH,
        osc_contract::CONTROL_RENDER_BRIDGE_PATHS,
    ] {
        assert!(
            matches!(
                outcome_on(&control, addr, library(), &remote),
                ControlOutcome::NotAllowed(_)
            ),
            "{addr} from another machine"
        );
        assert_eq!(control.bridge_paths(), before, "{addr} changed the bridges");
    }
    for addr in [
        osc_contract::CONTROL_RESTART,
        osc_contract::CONTROL_RELOAD_CONFIG,
        osc_contract::CONTROL_SAVE_CONFIG,
        osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_BEGIN,
    ] {
        assert!(
            matches!(
                outcome_on(&control, addr, Vec::new(), &remote),
                ControlOutcome::NotAllowed(_)
            ),
            "{addr} from another machine"
        );
    }
    assert_eq!(
        outcome_on(
            &control,
            osc_contract::CONTROL_RENDER_BRIDGE_PATHS,
            library(),
            &local
        ),
        ControlOutcome::Handled
    );
    assert_eq!(
        control.bridge_paths(),
        vec![std::path::PathBuf::from("/tmp/planted_bridge.so")]
    );
}

/// Everything else stays open to the network: a remote control reaches
/// its handler, which here refuses the missing value, not the sender.
#[test]
fn other_controls_from_another_machine_are_taken() {
    let remote = Peer::Udp("192.0.2.10:9000".parse().unwrap());
    assert!(matches!(
        outcome(osc_contract::CONTROL_GAIN, &remote),
        ControlOutcome::Invalid(_)
    ));
}
