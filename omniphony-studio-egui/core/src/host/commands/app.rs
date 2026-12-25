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
fn finish_session_operations(state: &SharedState) {
    crate::host::services::speaker_test::stop(state);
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
    // An engine that was paired stays held to its authenticated connection,
    // even when its pairing could not be restored; holding only ever
    // tightens, so it goes before anything can fail.
    super::remote::hold_if_paired(state, host, port, addr);
    if let Err(message) = super::remote::follow(state, host, port, addr) {
        state.inner.lock().unwrap().pending_connection_request = None;
        state
            .inner
            .lock()
            .unwrap()
            .push_log("error", "osc", &message);
        return Err(message);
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

/// Said in the log: a question that goes away by itself, or a yes that does
/// nothing, would look like a fault.
pub fn log_question_withdrawn(state: &SharedState) {
    push_log(
        state,
        "warn",
        "studio",
        "Question withdrawn: the renderer session or profile changed, or a connection is under way"
            .to_owned(),
    );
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

/// Whether the renderer shares this machine's file system, as every path
/// picker decides it ([`engine_files::engine_shares_files_now`]): its local
/// role, and its locality proof when it gives one. A loopback address alone
/// is not enough: through an SSH tunnel it is another machine. The native
/// Browse dialog returns a path in this machine's namespace, so the UI only
/// offers it for editable file params when this is true; editing a remote
/// renderer's files still works through the OSC content channel.
///
/// Never for a paired renderer: its authenticated link takes no path, even
/// through a tunnel to loopback.
///
/// [`engine_files::engine_shares_files_now`]: super::engine_files::engine_shares_files_now
pub fn renderer_is_local(state: &SharedState) -> bool {
    super::engine_files::engine_shares_files_now(state)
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
        // Only pairing and Forget change which engines were paired.
        config.paired_targets = persisted.paired_targets.clone();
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

    /// A paired renderer never takes a path from here, even on loopback
    /// (a tunnel), and even when its probe proves the files are shared: its
    /// authenticated link refuses paths, so files are uploaded.
    #[test]
    fn a_paired_renderer_is_never_handed_a_path() {
        let state = crate::host::commands::tests::state();
        let target: std::net::SocketAddr = "127.0.0.1:9000".parse().unwrap();
        *state.stats.target.lock().unwrap() = Some(target);
        state.inner.lock().unwrap().engine_shares_files = Some(true);
        assert!(renderer_is_local(&state));
        assert!(crate::host::commands::engine_files::engine_shares_files(
            &state
        ));
        state.stats.remote.insert(
            target,
            crate::osc::secure::Pairing {
                host: "127.0.0.1".into(),
                port: 9443,
                fingerprint: format!("sha384:{}", "0".repeat(96)),
                token: "t".into(),
                name: "studio".into(),
                role: "admin".into(),
            },
        );
        assert!(!renderer_is_local(&state));
        assert!(!crate::host::commands::engine_files::engine_shares_files(
            &state
        ));
    }

    /// Forget, then what the listener does with what it queued: until the
    /// listener gets there the forgotten engine is still held, so nothing
    /// queued before Forget reaches it in the clear.
    fn forget_settled(
        state: &SharedState,
        outbox: &std::sync::mpsc::Receiver<crate::osc::Control>,
    ) {
        let target = state.stats.target.lock().unwrap().expect("a target");
        // An upload chosen before Forget, its link down (no revocation to
        // hear): it may not begin after.
        let ticket = state.stats.upload_link.ticket(crate::osc::Setting::Hrir);
        super::super::remote::forget(state).unwrap();
        assert_eq!(state.stats.upload_link.begin_as(ticket), None);
        assert!(
            state.stats.remote.secure_only(target),
            "held until the listener has drained what came before Forget"
        );
        while let Ok(control) = outbox.try_recv() {
            if let crate::osc::Control::Forgotten { release } = control {
                crate::osc::forgotten(&state.stats, &release);
            }
        }
    }

    /// An engine that was paired stays held to authentication when its
    /// pairing is not in the registry (one Studio could not read): under
    /// its name, under the address it resolved to, after a visit to another
    /// engine and at the next start. Only Forget lifts it.
    #[test]
    fn a_paired_engine_whose_pairing_is_lost_is_held_offline() {
        use crate::host::config::PairedTarget;
        let remote = super::super::remote::hold_paired;
        let (state, outbox) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        state
            .config
            .update(|config| {
                config.host = "localhost".into();
                config.osc_rx_port = 9000;
                config.paired_targets = vec![PairedTarget {
                    host: "LOCALHOST".into(),
                    port: 9000,
                    addr: None,
                    previous: Vec::new(),
                }];
            })
            .unwrap();
        let addr = connect_to(&state, "localhost", 9000).unwrap();
        assert!(state.stats.remote.secure_only(addr));
        assert_eq!(state.config.snapshot().paired_targets[0].addr, Some(addr));
        // Set by the listener on its Reconnect; there is none here.
        *state.stats.target.lock().unwrap() = Some(addr);
        let status = super::super::remote::status(&state);
        assert!(status.held_offline, "{status:?}");
        assert!(!renderer_is_local(&state), "no path, no local file dialog");
        // Another engine is not held, and visiting it lifts nothing.
        let other = connect_to(&state, "127.0.0.1", 9001).unwrap();
        assert!(!state.stats.remote.secure_only(other), "another engine");
        assert!(state.stats.remote.secure_only(addr));
        // Under its address rather than its name: the same engine.
        assert_eq!(connect_to(&state, "127.0.0.1", 9000).unwrap(), addr);
        assert!(state.stats.remote.secure_only(addr));
        // The next start holds it before anything is sent.
        let restarted = crate::host::commands::tests::state();
        let saved = state.config.snapshot().paired_targets;
        restarted
            .config
            .update(|config| config.paired_targets = saved)
            .unwrap();
        remote(&restarted);
        assert!(restarted.stats.remote.secure_only(addr));
        // Forget: an ordinary engine again.
        *state.stats.target.lock().unwrap() = Some(addr);
        forget_settled(&state, &outbox);
        assert!(!state.stats.remote.secure_only(addr));
        assert!(state.config.snapshot().paired_targets.is_empty());
    }

    /// A pairing made before the record existed is recorded at startup;
    /// Forget on one engine leaves the other's record and hold alone.
    #[test]
    fn registry_pairings_are_recorded_and_forget_is_per_engine() {
        use crate::host::config::PairedTarget;
        let pairing = |host: &str| crate::osc::secure::Pairing {
            host: host.into(),
            port: 9443,
            fingerprint: format!("sha384:{}", "0".repeat(96)),
            token: "t".into(),
            name: "studio".into(),
            role: "admin".into(),
        };
        let (mut state, outbox) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        // Forget rewrites the registry.
        let dir = std::env::temp_dir().join(format!("forget-per-engine-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        state.config_dir = dir.clone();
        let nas: std::net::SocketAddr = "192.168.1.10:9443".parse().unwrap();
        let htpc: std::net::SocketAddr = "192.168.1.11:9443".parse().unwrap();
        state.stats.remote.insert(nas, pairing("nas"));
        state.stats.remote.insert(htpc, pairing("htpc"));
        // The saved host names neither: Forget must not go by it.
        state
            .config
            .update(|config| {
                config.host = "nas".into();
                config.osc_rx_port = 9443;
            })
            .unwrap();
        super::super::remote::hold_paired(&state);
        let recorded = state.config.snapshot().paired_targets;
        assert!(recorded.contains(&PairedTarget {
            host: "nas".into(),
            port: 9443,
            addr: Some(nas),
            previous: Vec::new(),
        }));
        assert_eq!(recorded.len(), 2, "{recorded:?}");
        assert!(state.stats.remote.secure_only(nas) && state.stats.remote.secure_only(htpc));
        *state.stats.target.lock().unwrap() = Some(htpc);
        forget_settled(&state, &outbox);
        assert!(!state.stats.remote.secure_only(htpc));
        assert!(
            state.stats.remote.secure_only(nas),
            "the other engine stays held"
        );
        let left = state.config.snapshot().paired_targets;
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].named("nas", 9443));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A paired name that now resolves to another paired engine's address
    /// is refused, and neither engine's record moves; a name that moved
    /// for good takes its record along and gives its old address back.
    #[test]
    fn a_paired_name_keeps_its_record_through_a_conflict_and_a_move() {
        use crate::host::config::PairedTarget;
        let pairing = |host: &str| crate::osc::secure::Pairing {
            host: host.into(),
            port: 9443,
            fingerprint: format!("sha384:{}", "0".repeat(96)),
            token: "t".into(),
            name: "studio".into(),
            role: "admin".into(),
        };
        let (mut state, outbox) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        let dir = std::env::temp_dir().join(format!("paired-move-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        state.config_dir = dir.clone();
        let x: std::net::SocketAddr = "192.168.1.10:9443".parse().unwrap();
        let y: std::net::SocketAddr = "192.168.1.11:9443".parse().unwrap();
        let z: std::net::SocketAddr = "192.168.1.12:9443".parse().unwrap();
        state.stats.remote.insert(x, pairing("nas"));
        state.stats.remote.insert(y, pairing("htpc"));
        super::super::remote::hold_paired(&state);
        let at = |addr: std::net::SocketAddr| move |_: &str| Some(addr);
        let records = |state: &SharedState| state.config.snapshot().paired_targets;
        // "nas" now leads to htpc's address: refused, both records kept.
        let refused = connect_resolved(&state, "nas", 9443, begin_connection(&state), at(y));
        assert!(refused.is_err());
        let kept = records(&state);
        assert!(kept.contains(&PairedTarget {
            host: "nas".into(),
            port: 9443,
            addr: Some(x),
            previous: Vec::new(),
        }));
        assert!(kept.contains(&PairedTarget {
            host: "htpc".into(),
            port: 9443,
            addr: Some(y),
            previous: Vec::new(),
        }));
        // Lost registry: the records alone still hold both addresses.
        let restarted = crate::host::commands::tests::state();
        restarted
            .config
            .update(|config| config.paired_targets = kept)
            .unwrap();
        super::super::remote::hold_paired(&restarted);
        assert!(restarted.stats.remote.secure_only(x) && restarted.stats.remote.secure_only(y));
        // Records only, no rekey to refuse it: "nas" now leads to htpc's
        // address. Its record does not move there, and x stays held.
        let _ = connect_resolved(&restarted, "nas", 9443, begin_connection(&restarted), at(y));
        assert!(restarted.stats.remote.secure_only(x));
        let nas = records(&restarted);
        let nas = nas.iter().find(|p| p.named("nas", 9443)).unwrap();
        assert_eq!(nas.addr, Some(x));
        // "htpc" moved to z: its record follows, and y stays held until
        // Forget (a name resolving elsewhere is no proof the engine left).
        connect_resolved(&state, "htpc", 9443, begin_connection(&state), at(z)).unwrap();
        assert!(state.stats.remote.secure_only(z) && state.stats.remote.secure_only(y));
        let htpc = records(&state);
        let htpc = htpc.iter().find(|p| p.named("htpc", 9443)).unwrap();
        assert_eq!((htpc.addr, htpc.previous.as_slice()), (Some(z), &[y][..]));
        // Forget htpc: every address it had is released, its record goes;
        // nas stays held.
        *state.stats.target.lock().unwrap() = Some(z);
        forget_settled(&state, &outbox);
        assert!(!state.stats.remote.secure_only(z));
        assert!(!state.stats.remote.secure_only(y));
        assert!(state.stats.remote.secure_only(x));
        assert_eq!(records(&state).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The saved target's name is recorded at another address, and the
    /// engine reached here is another's only record: Forget does not take
    /// it for the engine asked for, and the panel names it instead.
    #[test]
    fn forget_by_a_name_recorded_elsewhere_keeps_the_record_here() {
        use crate::host::config::PairedTarget;
        let (mut state, outbox) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        let dir = std::env::temp_dir().join(format!("forget-elsewhere-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        state.config_dir = dir.clone();
        let x: std::net::SocketAddr = "192.168.1.40:9443".parse().unwrap();
        let y: std::net::SocketAddr = "192.168.1.41:9443".parse().unwrap();
        let record = |host: &str, at| PairedTarget {
            host: host.into(),
            port: 9443,
            addr: Some(at),
            previous: Vec::new(),
        };
        // "nas" (the saved target) is recorded at .41, "htpc" at .40; "nas"
        // now resolves to .40, its credentials unreadable.
        state
            .config
            .update(|config| {
                config.paired_targets = vec![record("nas", y), record("htpc", x)];
                config.host = "nas".into();
                config.osc_rx_port = 9443;
            })
            .unwrap();
        super::super::remote::hold_paired(&state);
        *state.stats.target.lock().unwrap() = Some(x);
        // htpc is not taken for the engine asked for.
        assert!(super::super::remote::forget(&state).is_err());
        assert_eq!(state.config.snapshot().paired_targets.len(), 2);
        assert!(outbox.try_recv().is_err(), "no Forgotten queued");
        assert!(state.stats.remote.secure_only(x));
        // The panel names it, to be forgotten only if the user says so.
        let held = super::super::remote::status(&state).held_names;
        assert_eq!(held, vec![("htpc".to_string(), 9443)]);
        // Forgotten by its own button: htpc goes, but .40 is where Studio
        // reaches nas, still paired: it stays held.
        super::super::remote::forget_named(&state, "htpc", 9443).unwrap();
        while let Ok(control) = outbox.try_recv() {
            if let crate::osc::Control::Forgotten { release } = control {
                assert!(!release.contains(&x), "nas's active address released");
                crate::osc::forgotten(&state.stats, &release);
            }
        }
        let left = state.config.snapshot().paired_targets;
        assert_eq!(left.len(), 1);
        assert!(left[0].named("nas", 9443));
        assert!(state.stats.remote.secure_only(x));
        // nas, the saved target recorded elsewhere, is offered by name:
        // it goes only when the user picks it.
        assert_eq!(
            super::super::remote::status(&state).held_names,
            vec![("nas".to_string(), 9443)]
        );
        super::super::remote::forget_named(&state, "nas", 9443).unwrap();
        while let Ok(control) = outbox.try_recv() {
            if let crate::osc::Control::Forgotten { release } = control {
                crate::osc::forgotten(&state.stats, &release);
            }
        }
        assert!(state.config.snapshot().paired_targets.is_empty());
        assert!(!state.stats.remote.secure_only(x));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An address reassigned is the current one of two names: Forget there
    /// forgets the one Studio was told to connect by, and the address stays
    /// held for the other. With nothing to tell them apart, it forgets none.
    #[test]
    fn forget_at_a_shared_address_keeps_the_other_names_requirement() {
        use crate::host::config::PairedTarget;
        let pairing = |host: &str| crate::osc::secure::Pairing {
            host: host.into(),
            port: 9443,
            fingerprint: format!("sha384:{}", "0".repeat(96)),
            token: "t".into(),
            name: "studio".into(),
            role: "admin".into(),
        };
        let (mut state, outbox) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        let dir = std::env::temp_dir().join(format!("forget-shared-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        state.config_dir = dir.clone();
        let x: std::net::SocketAddr = "192.168.1.40:9443".parse().unwrap();
        let record = |host: &str| PairedTarget {
            host: host.into(),
            port: 9443,
            addr: Some(x),
            previous: Vec::new(),
        };
        state
            .config
            .update(|config| {
                config.paired_targets = vec![record("nas"), record("htpc")];
                config.host = "elsewhere".into();
                config.osc_rx_port = 9443;
            })
            .unwrap();
        super::super::remote::hold_paired(&state);
        *state.stats.target.lock().unwrap() = Some(x);
        // Neither is the saved target: nothing is forgotten, nothing queued,
        // and the panel offers each name on its own.
        assert!(super::super::remote::forget(&state).is_err());
        assert_eq!(state.config.snapshot().paired_targets.len(), 2);
        assert!(state.stats.remote.secure_only(x));
        assert!(outbox.try_recv().is_err(), "no Forgotten queued");
        let held = super::super::remote::status(&state).held_names;
        assert_eq!(held.len(), 2);
        assert!(super::super::remote::forget_named(&state, "other", 9443).is_err());
        // Paired again as "nas" meanwhile: "htpc" cannot drop nas's pairing.
        state.stats.remote.insert(x, pairing("nas"));
        assert!(super::super::remote::forget_named(&state, "htpc", 9443).is_err());
        assert!(state.stats.remote.pairing_for(x).is_some());
        state.stats.remote.remove(x);
        // Connected by "htpc": that one goes; x stays held for "nas".
        state
            .config
            .update(|config| config.host = "HTPC".into())
            .unwrap();
        super::super::remote::forget(&state).unwrap();
        while let Ok(control) = outbox.try_recv() {
            if let crate::osc::Control::Forgotten { release } = control {
                crate::osc::forgotten(&state.stats, &release);
            }
        }
        let left = state.config.snapshot().paired_targets;
        assert_eq!(left.len(), 1);
        assert!(left[0].named("nas", 9443));
        assert!(state.stats.remote.secure_only(x), "still nas's");
        // The way out when no name can be connected: forget it by name.
        super::super::remote::forget_named(&state, "NAS", 9443).unwrap();
        while let Ok(control) = outbox.try_recv() {
            if let crate::osc::Control::Forgotten { release } = control {
                crate::osc::forgotten(&state.stats, &release);
            }
        }
        assert!(state.config.snapshot().paired_targets.is_empty());
        assert!(!state.stats.remote.secure_only(x));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Forget lets go of every address an engine held, and nothing comes
    /// back: a pairing kept under its name at another address, an address
    /// it was forgotten at after it moved on, and one evicted from its
    /// bounded history.
    #[test]
    fn forget_leaves_no_address_of_the_engine_held() {
        let pairing = |host: &str| crate::osc::secure::Pairing {
            host: host.into(),
            port: 9443,
            fingerprint: format!("sha384:{}", "0".repeat(96)),
            token: "t".into(),
            name: "studio".into(),
            role: "admin".into(),
        };
        let addr =
            |n: u8| -> std::net::SocketAddr { format!("192.168.1.{n}:9443").parse().unwrap() };
        let at = |a: std::net::SocketAddr| move |_: &str| Some(a);
        let records = |state: &SharedState| state.config.snapshot().paired_targets;
        let (mut state, outbox) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        let dir = std::env::temp_dir().join(format!("forget-all-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        state.config_dir = dir.clone();

        // Paired again at its new address before the old entry was moved:
        // two pairings under one name. Forget at the new one drops both.
        state.stats.remote.insert(addr(10), pairing("nas"));
        super::super::remote::hold_paired(&state);
        state.stats.remote.insert(addr(11), pairing("nas"));
        connect_resolved(&state, "nas", 9443, begin_connection(&state), at(addr(11))).unwrap();
        *state.stats.target.lock().unwrap() = Some(addr(11));
        forget_settled(&state, &outbox);
        assert!(state.stats.remote.entries().is_empty());
        assert!(!state.stats.remote.secure_only(addr(10)));
        assert!(!state.stats.remote.secure_only(addr(11)));
        assert!(records(&state).is_empty());

        // Moved from .20 to .21; forgotten at .20: .20 leaves its history,
        // and is not held again at the next start. The engine at .21 stays.
        state.stats.remote.insert(addr(20), pairing("htpc"));
        super::super::remote::hold_paired(&state);
        connect_resolved(&state, "htpc", 9443, begin_connection(&state), at(addr(21))).unwrap();
        *state.stats.target.lock().unwrap() = Some(addr(20));
        forget_settled(&state, &outbox);
        assert!(!state.stats.remote.secure_only(addr(20)));
        assert!(state.stats.remote.secure_only(addr(21)));
        let restarted = crate::host::commands::tests::state();
        let kept = records(&state);
        restarted
            .config
            .update(|config| config.paired_targets = kept)
            .unwrap();
        super::super::remote::hold_paired(&restarted);
        assert!(!restarted.stats.remote.secure_only(addr(20)));
        assert!(restarted.stats.remote.secure_only(addr(21)));

        // More moves than the history keeps: what falls off is released.
        let max = crate::host::config::PairedTarget::PREVIOUS_MAX as u8;
        for n in 0..=max + 1 {
            connect_resolved(
                &state,
                "htpc",
                9443,
                begin_connection(&state),
                at(addr(30 + n)),
            )
            .unwrap();
        }
        assert!(!state.stats.remote.secure_only(addr(21)), "evicted");
        assert!(!state.stats.remote.secure_only(addr(30)), "evicted");
        assert!(
            state.stats.remote.secure_only(addr(31)),
            "still in its history"
        );
        *state.stats.target.lock().unwrap() = Some(addr(31 + max));
        forget_settled(&state, &outbox);
        for n in 21..=31 + max {
            assert!(!state.stats.remote.secure_only(addr(n)), ".{n}");
        }

        // The name in another case, and a pairing kept at another address
        // than the record's current one: Forget at the record's address
        // goes by the record's name, case aside, and drops it too.
        state.stats.remote.insert(addr(60), pairing("NAS"));
        super::super::remote::hold_paired(&state);
        connect_resolved(&state, "nas", 9443, begin_connection(&state), at(addr(61))).unwrap();
        // Its pairing unreadable at .61; one kept under "NAS" at .60.
        state.stats.remote.remove(addr(61));
        state.stats.remote.insert(addr(60), pairing("NAS"));
        *state.stats.target.lock().unwrap() = Some(addr(61));
        forget_settled(&state, &outbox);
        assert!(state.stats.remote.entries().is_empty());
        assert!(!state.stats.remote.secure_only(addr(60)));
        assert!(!state.stats.remote.secure_only(addr(61)));
        assert!(records(&state).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// No address yet (a paired engine's hostname whose lookup failed at
    /// start): the saved target decides, and a paired or unresolved name is
    /// not this machine, so no local process action is offered for it.
    #[test]
    fn an_unresolved_paired_name_gets_no_local_recovery_actions() {
        use crate::host::capabilities::ActionPolicy;
        use crate::host::config::PairedTarget;
        let state = crate::host::commands::tests::state();
        assert!(state.stats.target.lock().unwrap().is_none());
        let saved = |host: &str| {
            state
                .config
                .update(|config| {
                    config.host = host.into();
                    config.osc_rx_port = 9000;
                })
                .unwrap()
        };
        saved("127.0.0.1");
        assert!(
            ActionPolicy::of(&state).manage_process,
            "the default: this machine"
        );
        saved("localhost");
        assert!(ActionPolicy::of(&state).manage_process);
        saved("nas.lan");
        assert!(
            !ActionPolicy::of(&state).manage_process,
            "a name not resolved"
        );
        // A tunnel's loopback, paired under that name: not this machine.
        saved("127.0.0.1");
        state
            .config
            .update(|config| {
                config.paired_targets.push(PairedTarget {
                    host: "127.0.0.1".into(),
                    port: 9000,
                    addr: None,
                    previous: Vec::new(),
                })
            })
            .unwrap();
        assert!(!ActionPolicy::of(&state).manage_process);
    }

    /// An engine that was paired, reached on loopback (a tunnel to another
    /// machine), is not this machine's: no start, stop or service action is
    /// offered for it, as the watchdog starts nothing in its place.
    #[test]
    fn a_held_loopback_engine_gets_no_local_recovery_actions() {
        use crate::host::capabilities::ActionPolicy;
        let state = crate::host::commands::tests::state();
        let target: std::net::SocketAddr = "127.0.0.1:9000".parse().unwrap();
        *state.stats.target.lock().unwrap() = Some(target);
        assert!(ActionPolicy::of(&state).manage_process, "a local engine");
        state.stats.remote.hold(target);
        assert!(!ActionPolicy::of(&state).manage_process);
        assert!(!super::super::remote::target_on_this_machine(
            &state, target
        ));
    }

    /// A path goes only where the engine gives the local role: not to its
    /// LAN address, even with its proof read back here (raw datagrams from
    /// there are an operator's), nor over an authenticated stream still
    /// open after its pairing was forgotten.
    #[test]
    fn a_path_needs_the_engines_local_role() {
        use crate::host::commands::engine_files::engine_shares_files;
        let state = crate::host::commands::tests::state();
        state.inner.lock().unwrap().engine_shares_files = Some(true);
        *state.stats.target.lock().unwrap() = Some("192.168.1.20:9000".parse().unwrap());
        assert!(!engine_shares_files(&state), "LAN address");
        *state.stats.target.lock().unwrap() = Some("127.0.0.1:9000".parse().unwrap());
        assert!(engine_shares_files(&state));
        state.stats.remote.set_session(crate::osc::secure::Session {
            role: Some("admin".into()),
            error: None,
        });
        assert!(!engine_shares_files(&state), "an authenticated stream");
    }

    /// On loopback, an engine whose locality probe cannot be read back here
    /// (a tunnel to another machine) is not handed a path by any picker:
    /// the renderer panel's, the bridge picker's, the script editor's and
    /// their final check all decide as the media pickers do. Nothing is read
    /// on the asking thread; the answer comes from a worker.
    #[test]
    fn every_path_picker_follows_the_engines_locality_proof() {
        use crate::host::commands::engine_files::{engine_shares_files, engine_shares_files_now};
        let state = crate::host::commands::tests::state();
        *state.stats.target.lock().unwrap() = Some("127.0.0.1:9000".parse().unwrap());
        assert!(renderer_is_local(&state), "no probe: the address decides");
        state.inner.lock().unwrap().locality_probe = Some((
            std::env::temp_dir()
                .join("omniphony-no-such-probe")
                .to_string_lossy()
                .into_owned(),
            "token".into(),
        ));
        assert!(!renderer_is_local(&state), "not known yet: no picker");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while state.inner.lock().unwrap().engine_shares_files.is_none() {
            assert!(std::time::Instant::now() < deadline, "probe never read");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!engine_shares_files_now(&state));
        assert!(!engine_shares_files(&state));
        assert!(!renderer_is_local(&state));
        assert!(!crate::host::commands::bridges::Snapshot::read(&state).local);
        let token = super::super::layout_io::SessionToken::new(&state);
        assert_eq!(token.with_local_target(&state, || 1), None);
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
        let (tx, commands) = std::sync::mpsc::channel();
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
            let (tx, rx) = std::sync::mpsc::channel();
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
}
