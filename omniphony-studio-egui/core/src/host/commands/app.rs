//! App-level commands: the full UI state snapshot, OSC connection config
//! (load/save + metering toggle) and the About box.
//!
//! These touch the shared [`AppState`] and the on-disk OSC config rather than
//! only forwarding over OSC.
//!
//! [`AppState`]: crate::model::app_state::AppState

use super::OscControlMsg;
use super::{SharedState, send_control};
use crate::host::config::OscConfig;

/// Return type for [`get_about_info`]. Public so the UI crate can name it; its
/// fields stay private, and the About box reads it serialised, as the web did.
#[derive(serde::Serialize)]
pub struct AboutInfo {
    name: &'static str,
    version: &'static str,
    license: &'static str,
    repository_url: &'static str,
    description: &'static str,
}

/// The metering switch: the model, the listener's registration and the config
/// file, which the next launch reads. The log line is the caller's.
pub fn set_metering_enabled(state: &SharedState, enabled: bool) {
    state.inner.lock().unwrap().app.osc_metering_enabled = Some(u8::from(enabled));
    send_control(&state.osc_tx, OscControlMsg::SetMeteringEnabled { enabled });
    if let Err(e) = state
        .config
        .update(|config| config.osc_metering_enabled = enabled)
    {
        eprintln!("[osc] could not save the configuration: {e}");
    }
}

/// "Follow the sound": show what describes a block of audio when it is heard
/// rather than when it was rendered (`osc::playout`). View state: the caller
/// keeps it in the Studio's prefs; nothing here is written.
pub fn set_playout_sync(state: &SharedState, enabled: bool) {
    send_control(&state.osc_tx, OscControlMsg::SetPlayoutSync { enabled });
}

/// The meter publish rate, applied and sent.
pub fn set_meter_rate_hz(state: &SharedState, hz: f32) {
    state.inner.lock().unwrap().app.meter_rate_hz = Some(hz);
    super::diag::control_metering_rate_hz(state, hz);
}

/// Passive/synthetic startup must not launch a real renderer implicitly.
/// An explicit launch action can re-arm the watchdog later.
pub fn suppress_autostart(state: &SharedState) {
    state.watchdog.lock().unwrap().suppressed = true;
}

/// Lift the watchdog's suppression, which installing the service sets: turning
/// auto-start back on is the user saying the watchdog may try again.
pub fn resume_watchdog(state: &SharedState) {
    state.watchdog.lock().unwrap().suppressed = false;
}

/// Finish operations on the current destination before enqueuing a target
/// change. The transport drains this channel in order, so STOP/restoration
/// are sent to the old renderer even when the next action reconnects elsewhere.
///
/// They are queued as parting commands (`ControlTx::parting`): no stamp
/// holds them back or guards them, since nothing can be told to that
/// renderer once the reconnection is applied, and each only stops something.
fn finish_session_operations(state: &SharedState) {
    state.osc_tx.parting(|| {
        crate::host::services::speaker_test::stop(state);
        super::gain::end_object_test(state);
        super::sofa::abandon_upload(state);
    });
}

/// End what plays on the renderer because the application is going away:
/// the speaker test and the object test, whatever the view's transport
/// shows. Nothing can be told to the renderer afterwards, so these are
/// parting commands too (`ControlTx::parting`): a renderer that has not
/// said what it is, or whose registration ended, still gets them, plain.
/// Stops only: nothing here starts or sets anything. Only what this side
/// still believes playing is ended: a stop already queued with an ordinary
/// stamp, and held, is not sent anew. (An upload under way is not given
/// up: the jobs are finished before the host goes.)
pub fn end_operations_on_exit(state: &SharedState) {
    state.osc_tx.parting(|| {
        crate::host::services::speaker_test::stop(state);
        super::gain::end_object_test(state);
    });
}

/// Reserve an intent before scheduling DNS, so a delayed startup request
/// cannot replace a later manual connection.
pub fn begin_connection(state: &SharedState) -> u64 {
    let mut request = state.connection_request.lock().unwrap();
    *request = request.wrapping_add(1);
    state.inner.lock().unwrap().pending_connection_request = Some(*request);
    *request
}

/// Point the client at a renderer: resolve the address (a hostname needs a
/// lookup, done here so the failure can be shown), reconnect, and say so in
/// the log. Returns the error message when nothing resolves.
pub fn connect_to(
    state: &SharedState,
    host: &str,
    port: u16,
) -> Result<std::net::SocketAddr, String> {
    let request = begin_connection(state);
    connect_requested(state, host, port, request)
}

pub fn connect_requested(
    state: &SharedState,
    host: &str,
    port: u16,
    request: u64,
) -> Result<std::net::SocketAddr, String> {
    connect_resolved(state, host, port, request, crate::osc::resolve)
}

fn connect_resolved(
    state: &SharedState,
    host: &str,
    port: u16,
    request: u64,
    resolve: impl FnOnce(&str) -> Option<std::net::SocketAddr>,
) -> Result<std::net::SocketAddr, String> {
    let host = host.trim().trim_matches(['[', ']']);
    let target = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => std::net::SocketAddr::new(ip, port).to_string(),
        Err(_) => format!("{host}:{port}"),
    };
    let Some(addr) = resolve(&target).filter(std::net::SocketAddr::is_ipv4) else {
        // A failed old lookup must not clear a newer pending intent. A
        // reconnect already queued earlier remains in its separate slot.
        let current = state.connection_request.lock().unwrap();
        if *current == request {
            state.inner.lock().unwrap().pending_connection_request = None;
        }
        let message = format!("cannot resolve {target}");
        state
            .inner
            .lock()
            .unwrap()
            .push_log("error", "osc", &message);
        return Err(message);
    };
    let current = state.connection_request.lock().unwrap();
    if *current != request {
        return Err("connection request superseded".into());
    }
    finish_session_operations(state);
    {
        let mut live = state.inner.lock().unwrap();
        live.pending_connection_request = None;
        live.queued_connection_request = Some(request);
    }
    send_control(
        &state.osc_tx,
        OscControlMsg::Reconnect {
            request,
            host: addr.ip().to_string(),
            rx_port: addr.port(),
            listen_port: *state.listen_port.lock().unwrap(),
        },
    );
    state
        .inner
        .lock()
        .unwrap()
        .push_log("info", "osc", format!("connecting to {addr}"));
    Ok(addr)
}

/// One line into the log the overlay shows. The view says what happened; the
/// model keeps it.
pub fn push_log(state: &SharedState, level: &str, target: &str, message: String) {
    state.inner.lock().unwrap().push_log(level, target, message);
}

/// Empty the log ring the overlay shows.
pub fn clear_log(state: &SharedState) {
    state.inner.lock().unwrap().log.clear();
}

/// Take the backend file the renderer sent, if it is the one being waited for.
///
/// Taking rather than reading: the editor owns the content once it has it, and
/// leaving the slot full would hand the same file to the next request that
/// happened to name the same backend and key.
pub fn take_backend_file(
    state: &SharedState,
    backend: &str,
    key: &str,
) -> Option<crate::osc::dispatch::BackendFile> {
    let mut live = state.inner.lock().unwrap();
    match &live.backend_file_content {
        Some(f) if f.backend == backend && f.key == key => live.backend_file_content.take(),
        _ => None,
    }
}

/// Consume a failure only for the editor that requested this parameter.
pub fn take_backend_file_error(
    state: &SharedState,
    backend: &str,
    key: &str,
) -> Option<crate::osc::dispatch::BackendFileFailure> {
    let mut live = state.inner.lock().unwrap();
    match &live.backend_file_error {
        Some(error) if error.backend == backend && error.key == key => {
            live.backend_file_error.take().map(|error| error.failure)
        }
        _ => None,
    }
}

pub fn get_state(state: &SharedState) -> serde_json::Value {
    let s = state.inner.lock().unwrap();
    serde_json::to_value(&s.app).unwrap_or(serde_json::Value::Null)
}

pub fn get_osc_config(state: &SharedState) -> OscConfig {
    state.config.snapshot()
}

/// Hostname loopback test used by the auto-start watchdog.
pub fn host_is_local(host: &str) -> bool {
    let host = host.trim().trim_matches(['[', ']']);
    host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || host == "::1"
        || host.starts_with("127.")
}

/// Whether the active transport target is loopback, so the renderer shares this
/// machine's filesystem. The native Browse dialog returns a path in this machine's
/// namespace, so the UI only offers it for editable file params when this is true;
/// editing a remote renderer's files still works through the OSC content channel.
pub fn renderer_is_local(state: &SharedState) -> bool {
    state
        .stats
        .target
        .lock()
        .unwrap()
        .is_some_and(|target| target.ip().is_loopback())
}

pub fn set_host_switches(
    state: &SharedState,
    auto_start: bool,
    keep_alive: bool,
) -> Result<(), String> {
    state.config.update(|config| {
        config.auto_start_renderer = auto_start;
        config.keep_renderer_alive_on_quit = keep_alive;
    })
}

pub fn get_about_info() -> AboutInfo {
    AboutInfo {
        name: "Omniphony Studio",
        version: env!("CARGO_PKG_VERSION"),
        license: "GPL-3.0-or-later",
        repository_url: "https://github.com/mgth/Omniphony",
        description: "Omniphony is an open spatial-audio project built around realtime rendering, transport, control, and monitoring tools for object-based audio workflows. Omniphony Studio is the visual control surface of that ecosystem.",
    }
}

pub fn save_osc_config(state: &SharedState, mut config: OscConfig) -> Result<(), String> {
    state.config.update(|persisted| {
        config.last_layout_import_dir = persisted.last_layout_import_dir.clone();
        *persisted = config.clone();
    })?;
    // A config change re-arms the auto-start watchdog after a failure streak.
    state.watchdog.lock().unwrap().rearm();
    state.inner.lock().unwrap().osc_metering_enabled =
        Some(if config.osc_metering_enabled { 1 } else { 0 });
    send_control(
        &state.osc_tx,
        OscControlMsg::SetMeteringEnabled {
            enabled: config.osc_metering_enabled,
        },
    );
    connect_to(state, &config.host, config.osc_rx_port)?;
    Ok(())
}

pub fn control_osc_metering(state: &SharedState, enable: i32) -> Result<(), String> {
    let enabled = enable != 0;
    state
        .config
        .update(|cfg| cfg.osc_metering_enabled = enabled)?;
    state.inner.lock().unwrap().osc_metering_enabled = Some(if enabled { 1 } else { 0 });
    send_control(&state.osc_tx, OscControlMsg::SetMeteringEnabled { enabled });
    Ok(())
}

#[cfg(test)]
mod reconnect_tests {
    use super::*;

    #[test]
    fn local_file_access_follows_transport_instead_of_persisted_preferences() {
        let state = crate::host::commands::tests::state();
        for saved_host in ["127.0.0.1", "192.0.2.10"] {
            state
                .config
                .update(|config| config.host = saved_host.into())
                .unwrap();
            for (target, local) in [
                (None, false),
                (Some("127.0.0.1:9000"), true),
                (Some("192.0.2.10:9000"), false),
                (Some("127.0.0.2:9010"), true),
            ] {
                *state.stats.target.lock().unwrap() = target.map(|value| value.parse().unwrap());
                assert_eq!(renderer_is_local(&state), local);
            }
        }
    }

    #[test]
    fn dns_failure_does_not_revalidate_choices_started_during_resolution() {
        let state = crate::host::commands::tests::state();
        let request = begin_connection(&state);
        let token = crate::host::commands::layout_io::SessionToken::new(&state);
        assert!(!token.is_current(&state));
        assert!(connect_resolved(&state, "invalid.example", 9000, request, |_| None).is_err());
        assert!(state.read().pending_connection_request.is_none());
        assert!(
            !token.is_current(&state),
            "a choice born during transition stays invalid"
        );
        assert!(crate::host::commands::layout_io::SessionToken::new(&state).is_current(&state));
    }

    #[test]
    fn failed_dns_preserves_newer_intent_and_older_queued_reconnect() {
        let state = crate::host::commands::tests::state();
        connect_to(&state, "127.0.0.1", 9000).unwrap();
        let queued = state.read().queued_connection_request.unwrap();
        let old = begin_connection(&state);
        let newest = begin_connection(&state);
        assert!(connect_resolved(&state, "invalid.example", 9000, old, |_| None).is_err());
        assert_eq!(state.read().pending_connection_request, Some(newest));
        assert!(connect_resolved(&state, "invalid.example", 9000, newest, |_| None).is_err());
        assert_eq!(state.read().pending_connection_request, None);
        assert_eq!(state.read().queued_connection_request, Some(queued));
        assert!(!crate::host::commands::layout_io::SessionToken::new(&state).is_current(&state));
    }

    #[test]
    fn slow_initial_resolution_cannot_replace_a_newer_manual_target() {
        let mut state = crate::host::commands::tests::state();
        let (tx, commands) = crate::osc::control_channel(state.stats.issue.clone());
        state.osc_tx = tx;
        let state = std::sync::Arc::new(state);
        let request = begin_connection(&state);
        let (release, blocked) = std::sync::mpsc::channel();
        let initial = state.clone();
        let worker = std::thread::spawn(move || {
            connect_resolved(&initial, "slow.example", 9000, request, |_| {
                blocked.recv().unwrap();
                Some("127.0.0.1:9000".parse().unwrap())
            })
        });
        connect_to(&state, "127.0.0.2", 9010).unwrap();
        release.send(()).unwrap();
        assert!(worker.join().unwrap().is_err());
        let queued: Vec<_> = commands.try_iter().collect();
        assert_eq!(queued.len(), 1);
        assert!(
            matches!(&queued[0], crate::osc::Control::Reconnect { target, .. } if *target == "127.0.0.2:9010".parse().unwrap())
        );
    }

    #[test]
    fn reconnect_stops_an_active_burst_before_switching_even_to_same_target() {
        for destination in ["127.0.0.1", "127.0.0.2"] {
            let mut state = crate::host::commands::tests::state();
            let (tx, rx) = crate::osc::control_channel(state.stats.issue.clone());
            state.osc_tx = tx;
            *state.stats.target.lock().unwrap() = Some("127.0.0.1:9000".parse().unwrap());
            crate::host::services::speaker_test::start(
                &state,
                2,
                -10.0,
                "test_only".into(),
                "burst",
            );
            rx.try_iter().for_each(drop);
            connect_to(&state, destination, 9000).unwrap();
            let commands: Vec<_> = rx.try_iter().collect();
            assert!(
                matches!(&commands[0], crate::osc::Control::Send { args, .. } if matches!(args.first(), Some(rosc::OscType::Int(-1))))
            );
            assert!(matches!(
                &commands[1],
                crate::osc::Control::Reconnect { .. }
            ));
            assert!(state.read().speaker_test.running.is_none());
        }
    }
    /// An object test playing is ended on the renderer it plays on before
    /// another one is connected to (also the same address again), with
    /// what it was last told and `off`; the view is told, and nothing is
    /// sent for a test that is not playing.
    #[test]
    fn reconnect_ends_the_object_test_on_the_renderer_it_plays_on() {
        use crate::host::commands::gain::{control_object_test, object_test_ended};
        for destination in ["127.0.0.1", "127.0.0.2"] {
            let (state, rx) =
                crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
            *state.stats.target.lock().unwrap() = Some("127.0.0.1:9000".parse().unwrap());
            control_object_test(
                &state,
                0,
                true,
                0.5,
                0.25,
                -0.5,
                0.1,
                0.0,
                "solo".into(),
                "pink".into(),
            );
            state.inner.lock().unwrap().object_test_marker.playing = true;
            let on: Vec<_> = rx.try_iter().collect();
            let crate::osc::Control::Send { args: told, .. } = &on[0] else {
                panic!("the test is started");
            };
            connect_to(&state, destination, 9000).unwrap();
            let commands: Vec<_> = rx.try_iter().collect();
            let crate::osc::Control::Send { address, args } = &commands[0] else {
                panic!("the test is ended first");
            };
            assert_eq!(address, crate::osc_contract::CONTROL_OBJECT_TEST);
            assert_eq!(args[0], rosc::OscType::Int(0));
            assert_eq!(args[1..], told[1..]);
            assert!(matches!(
                &commands[1],
                crate::osc::Control::Reconnect { .. }
            ));
            assert_eq!(commands.len(), 2);
            assert_eq!(object_test_ended(&state), 1);
            assert!(!state.read().object_test_marker.playing);
            // The reconnection not applied yet, then applied: a view that
            // still showed it playing (a frame drawn before it saw the end)
            // does not start it again, on either renderer.
            let again = |seen| {
                control_object_test(
                    &state,
                    seen,
                    true,
                    0.5,
                    0.25,
                    -0.5,
                    0.1,
                    0.0,
                    "solo".into(),
                    "pink".into(),
                )
            };
            assert!(!again(0));
            assert!(!again(1), "a connection is being made");
            state.inner.lock().unwrap().queued_connection_request = None;
            assert!(!again(0));
            assert_eq!(rx.try_iter().count(), 0);
            assert!(again(1));
            assert_eq!(rx.try_iter().count(), 1);
            // A connection only attempted (a name being resolved, which
            // then fails): the test playing is still moved, on the
            // renderer connected to, and is still there to stop.
            let request = begin_connection(&state);
            assert!(again(1));
            assert_eq!(rx.try_iter().count(), 1);
            assert!(connect_resolved(&state, "nowhere.example", 9000, request, |_| None).is_err());
            assert_eq!(rx.try_iter().count(), 0);
            assert_eq!(object_test_ended(&state), 1);
            assert!(state.read().object_test_on.is_some());
            // One attempted and then made ends it with what it was last
            // told, moved meanwhile or not.
            let request = begin_connection(&state);
            assert!(again(1));
            rx.try_iter().for_each(drop);
            connect_requested(&state, destination, 9000, request).unwrap();
            let commands: Vec<_> = rx.try_iter().collect();
            assert!(matches!(
                &commands[..],
                [
                    crate::osc::Control::Send { args, .. },
                    crate::osc::Control::Reconnect { .. }
                ] if args[0] == rosc::OscType::Int(0)
            ));
            assert_eq!(object_test_ended(&state), 2);
            state.inner.lock().unwrap().queued_connection_request = None;
            assert!(again(2));
            rx.try_iter().for_each(drop);
            // Ended whatever the view shows (it is going away).
            crate::host::commands::gain::end_object_test(&state);
            assert_eq!(rx.try_iter().count(), 1);
            assert_eq!(object_test_ended(&state), 3);
            // Not playing any more: the next connection ends nothing.
            connect_to(&state, destination, 9000).unwrap();
            let commands: Vec<_> = rx.try_iter().collect();
            assert_eq!(commands.len(), 1);
            assert_eq!(object_test_ended(&state), 3);
        }
    }

    /// A muted object test plays nothing, so nothing is sent for it, but
    /// its transport is told it ended all the same.
    #[test]
    fn reconnect_ends_a_muted_object_test_for_the_view_only() {
        use crate::host::commands::gain::{control_object_test, object_test_ended};
        let (state, rx) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        control_object_test(
            &state,
            0,
            true,
            0.0,
            0.0,
            0.0,
            0.1,
            0.0,
            "solo".into(),
            "pink".into(),
        );
        control_object_test(
            &state,
            0,
            false,
            0.0,
            0.0,
            0.0,
            0.1,
            0.0,
            "solo".into(),
            "pink".into(),
        );
        state.inner.lock().unwrap().object_test_marker.playing = true;
        rx.try_iter().for_each(drop);
        connect_to(&state, "127.0.0.2", 9000).unwrap();
        let commands: Vec<_> = rx.try_iter().collect();
        assert_eq!(commands.len(), 1);
        assert!(matches!(
            &commands[0],
            crate::osc::Control::Reconnect { .. }
        ));
        assert_eq!(object_test_ended(&state), 1);
    }

    /// An HRTF upload begun is given up on the renderer it was begun on
    /// before another one is connected to.
    #[test]
    fn reconnect_gives_up_an_upload_begun_on_the_renderer_left() {
        let (state, rx) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        state.inner.lock().unwrap().hrtf_upload = Some(3);
        connect_to(&state, "127.0.0.1", 9000).unwrap();
        let commands: Vec<_> = rx.try_iter().collect();
        assert!(matches!(
            &commands[0],
            crate::osc::Control::Send { address, args }
                if address == crate::osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_END
                    && args == &[rosc::OscType::Int(-1)]
        ));
        assert!(matches!(
            &commands[1],
            crate::osc::Control::Reconnect { .. }
        ));
        assert_eq!(commands.len(), 2);
        assert!(state.read().hrtf_upload.is_none());
    }

    /// What ends the operations on the renderer being left is queued ahead
    /// of the reconnection as parting commands, one each, whatever was
    /// shown: no stamp holds them back or guards them (`Issued::Parting`).
    #[test]
    fn what_ends_the_operations_on_the_renderer_left_is_parting() {
        use crate::host::commands::gain::control_object_test;
        use crate::osc::{Control, Issued, Owner};
        let shown = [
            Issued::Unknown { session: 0 },
            Issued::Plain { session: 0 },
            Issued::Guarded(Owner {
                instance_epoch: 7,
                profile_generation: 3,
            }),
        ];
        for shown in shown {
            let (state, rx) =
                crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
            state.stats.issue.set(shown, 0);
            *state.stats.target.lock().unwrap() = Some("127.0.0.1:9000".parse().unwrap());
            crate::host::services::speaker_test::start(
                &state,
                2,
                -10.0,
                "test_only".into(),
                "burst",
            );
            assert!(control_object_test(
                &state,
                0,
                true,
                0.5,
                0.25,
                -0.5,
                0.1,
                0.0,
                "solo".into(),
                "pink".into(),
            ));
            state.inner.lock().unwrap().hrtf_upload = Some(3);
            while rx.try_recv_queued().is_ok() {}
            connect_to(&state, "127.0.0.2", 9000).unwrap();
            let queued: Vec<_> = std::iter::from_fn(|| rx.try_recv_queued().ok()).collect();
            let sent: Vec<_> = queued
                .iter()
                .map(|queued| match &queued.control {
                    Control::Send { address, .. } => (queued.issued, address.as_str()),
                    Control::Reconnect { .. } => (queued.issued, "reconnect"),
                    other => panic!("one message each: {other:?}"),
                })
                .collect();
            assert_eq!(
                sent,
                [
                    (Issued::Parting, crate::osc_contract::CONTROL_SPEAKER_TEST),
                    (Issued::Parting, crate::osc_contract::CONTROL_OBJECT_TEST),
                    (
                        Issued::Parting,
                        crate::osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_END
                    ),
                    (shown, "reconnect"),
                ],
                "shown: {shown:?}"
            );
            // What is issued afterwards is stamped as ever.
            assert_eq!(state.osc_tx.issued(), shown);
        }
    }

    /// What ends the tests because the application is going away is
    /// parting, whatever is shown, and nothing else is queued.
    #[test]
    fn what_ends_the_tests_at_exit_is_parting() {
        use crate::host::commands::gain::control_object_test;
        use crate::osc::{Control, Issued, Owner};
        let shown = [
            Issued::Unknown { session: 0 },
            Issued::Guarded(Owner {
                instance_epoch: 7,
                profile_generation: 3,
            }),
        ];
        for by_services in [false, true] {
            for shown in shown {
                let (state, rx) =
                    crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
                state.stats.issue.set(shown, 0);
                *state.stats.target.lock().unwrap() = Some("127.0.0.1:9000".parse().unwrap());
                crate::host::services::speaker_test::start(
                    &state,
                    2,
                    -10.0,
                    "test_only".into(),
                    "burst",
                );
                assert!(control_object_test(
                    &state,
                    0,
                    true,
                    0.5,
                    0.25,
                    -0.5,
                    0.1,
                    0.0,
                    "solo".into(),
                    "pink".into(),
                ));
                while rx.try_recv_queued().is_ok() {}
                if by_services {
                    // As `on_exit` does first: the services' own stop.
                    crate::host::services::stop_speaker_test_on_exit(&state);
                }
                end_operations_on_exit(&state);
                let sent: Vec<_> = std::iter::from_fn(|| rx.try_recv_queued().ok())
                    .map(|queued| match queued.control {
                        Control::Send { address, args } => {
                            (queued.issued, address, args[0].clone())
                        }
                        other => panic!("one message each: {other:?}"),
                    })
                    .collect();
                assert_eq!(
                    sent,
                    [
                        (
                            Issued::Parting,
                            crate::osc_contract::CONTROL_SPEAKER_TEST.to_owned(),
                            rosc::OscType::Int(-1)
                        ),
                        (
                            Issued::Parting,
                            crate::osc_contract::CONTROL_OBJECT_TEST.to_owned(),
                            rosc::OscType::Int(0)
                        ),
                    ],
                    "shown: {shown:?}"
                );
                assert_eq!(state.osc_tx.issued(), shown);
                // Nothing is left to end.
                end_operations_on_exit(&state);
                assert!(rx.try_recv_queued().is_err());
            }
        }
    }
}
