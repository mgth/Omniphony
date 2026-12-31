//! The Tauri host's command handlers (`src-tauri/src/commands/*.rs`), ported
//! mechanically: `#[tauri::command]` gone, `State<SharedState>` became
//! `&SharedState`, the `AppHandle` path lookups became [`HostPaths`]. The
//! bodies were otherwise the host's, so both hosts sent the same OSC. (The
//! Tauri host was removed in 0.7.0, #677.)
#![allow(dead_code)]

pub mod app;
pub mod audio;
pub mod binaural;
pub mod bridges;
pub mod diag;
pub mod engine;
pub mod engine_files;
pub mod gain;
pub mod input;
pub mod layout_io;
pub mod mpv_config;
pub mod mpv_overlay;
pub mod orender;
pub mod pairing_desk;
pub mod profiles;
pub mod remote;
pub mod render;
pub mod resampling;
pub mod sofa;
pub mod speakers;

use std::path::PathBuf;
use std::sync::atomic::AtomicI32;
use std::sync::{Arc, Mutex};

use rosc::OscType;

use crate::osc::{Control, ControlTx, SharedLive};

/// The host's `OscControlMsg`, kept so the command bodies read unchanged.
pub enum OscControlMsg {
    SendFloat {
        address: String,
        value: f32,
    },
    SendInt {
        address: String,
        value: i32,
    },
    SendNoArgs {
        address: String,
    },
    SendString {
        address: String,
        value: String,
    },
    SendFloats3 {
        address: String,
        a: f32,
        b: f32,
        c: f32,
    },
    SendArgs {
        address: String,
        args: Vec<OscType>,
    },
    /// One message of the chunked upload `transfer`, its `begin` the `first`
    /// (see `crate::osc::Control::SendUpload`); `bytes` of it reserved in
    /// the listener's send window (see `crate::osc::SendWindow`).
    SendUpload {
        transfer: u64,
        first: bool,
        address: String,
        args: Vec<OscType>,
        bytes: usize,
    },
    Reconnect {
        request: u64,
        host: String,
        rx_port: u16,
        listen_port: u16,
    },
    SetMeteringEnabled {
        enabled: bool,
    },
    SetPlayoutSync {
        enabled: bool,
    },
}

/// Paths the Tauri host resolved through `AppHandle::path()`.
#[derive(Clone, Debug, Default)]
pub struct HostPaths {
    /// Bundled resources (layouts, orender binary, engine library).
    pub resource_dir: Option<PathBuf>,
    /// Where this run read its preset layouts from: the shipped `layouts/`,
    /// or the checkout's for a build run from its source tree. The Presets
    /// picker opens there. The shipped copy alone would leave a checkout
    /// build, which has no resource directory, with no directory at all.
    pub layouts_dir: Option<PathBuf>,
    /// Where log dumps go.
    pub log_dir: Option<PathBuf>,
    /// The user's downloads directory (memory CSV dumps).
    pub download_dir: Option<PathBuf>,
}

impl HostPaths {
    /// The paths of a shipped Studio: the resources found next to the
    /// executable (see [`crate::host::bundle`]), nothing else resolved. A
    /// checkout build gets no resource directory and finds its renderer
    /// through the checkout instead.
    pub fn bundled() -> Self {
        Self {
            resource_dir: crate::host::bundle::resource_dir(),
            ..Self::default()
        }
    }

    /// The same paths, recording where the preset layouts were read from.
    pub fn with_layouts_dir(mut self, dir: PathBuf) -> Self {
        self.layouts_dir = Some(dir);
        self
    }

    pub fn resource_dir(&self) -> Result<PathBuf, String> {
        self.resource_dir
            .clone()
            .ok_or_else(|| "no resource directory".to_owned())
    }
}

/// Everything the host owns: the model, the way out to the renderer, and the
/// handful of things that outlive a single call.
///
/// Every field is `pub(crate)`. The UI holds one of these and calls functions
/// on it; what it must not have is the ability to write the model behind the
/// commands' back, or to send whatever it likes down `osc_tx`. That used to be
/// a rule in `tests/architecture.rs`; making the fields unreachable is the
/// compiler saying the same thing.
pub struct SharedState {
    pub(crate) jobs: crate::host::services::jobs::Jobs,
    pub(crate) config: crate::host::config::RuntimeConfig,
    pub(crate) inner: SharedLive,
    pub(crate) osc_tx: ControlTx,
    /// Where this host keeps its configuration. A path, so reading it is
    /// harmless; the UI names it when asking the core to load a file.
    pub config_dir: PathBuf,
    pub(crate) listen_port: Arc<Mutex<u16>>,
    pub(crate) realtime_seq: AtomicI32,
    pub(crate) connection_request: Mutex<u64>,
    pub(crate) renderer_child: Arc<Mutex<Option<std::process::Child>>>,
    pub(crate) watchdog: Arc<Mutex<WatchdogControl>>,
    pub(crate) paths: HostPaths,
    /// What the listener has seen, for the services that judge the link.
    pub(crate) stats: Arc<crate::osc::OscStats>,
    /// How core work says it has something to show.
    pub(crate) waker: crate::osc::Waker,
    /// Pairing another machine with the engine on this one: what the engine
    /// last answered, and the code it gave while it lasts (never saved).
    pub(crate) pairing_desk: pairing_desk::SharedDesk,
}

/// The model, readable and nothing more.
///
/// A `MutexGuard<Live>` derefs mutably, so whoever holds one can write the
/// model — which is the whole of what the old `model-write` rule watched for.
/// This hands out the same lock without that half, and there is no way from
/// here to the other one.
pub struct ModelRead<'a>(std::sync::MutexGuard<'a, crate::osc::dispatch::Live>);

impl std::ops::Deref for ModelRead<'_> {
    type Target = crate::osc::dispatch::Live;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl SharedState {
    /// Build the host's state. The composition root calls this with the
    /// paths it resolved; the mutable odds and ends start empty.
    pub fn new(
        inner: SharedLive,
        osc_tx: ControlTx,
        config_dir: PathBuf,
        listen_port: u16,
        paths: HostPaths,
        stats: Arc<crate::osc::OscStats>,
        waker: crate::osc::Waker,
    ) -> Self {
        remote::restore(&config_dir, &stats.remote);
        let state = Self {
            jobs: Default::default(),
            config: crate::host::config::RuntimeConfig::new(&config_dir, waker.clone()),
            inner,
            osc_tx,
            config_dir,
            listen_port: Arc::new(Mutex::new(listen_port)),
            realtime_seq: AtomicI32::new(0),
            connection_request: Mutex::new(0),
            renderer_child: Default::default(),
            watchdog: Default::default(),
            paths,
            stats,
            waker,
            pairing_desk: Default::default(),
        };
        // Before the listener sends anything: an engine that was paired is
        // never reached in the clear, whatever the registry held.
        remote::hold_paired(&state);
        state
    }

    /// Refuse new jobs and finish every accepted operation before tearing down the host.
    pub fn shutdown_jobs(&self) {
        self.jobs.shutdown();
    }

    pub fn config_error(&self) -> Option<String> {
        self.config.error()
    }

    pub fn shutdown_config(&self) -> Result<(), String> {
        self.config.shutdown()
    }

    /// Run `work`, which reads the model and then gives commands: they are
    /// issued for the renderer and profile shown now, whatever is received
    /// meanwhile (see `osc::issued`). A frame is one such piece of work.
    pub fn pinned<R>(&self, work: impl FnOnce() -> R) -> R {
        self.osc_tx.pinned(work)
    }

    /// Whether the renderer has said what it is, so that a command given now
    /// can be sent. What Studio sends by itself waits until it has.
    pub fn renderer_known(&self) -> bool {
        self.osc_tx.renderer_known()
    }

    /// Read the model. Writing it is a command's job.
    pub fn read(&self) -> ModelRead<'_> {
        ModelRead(self.inner.lock().unwrap())
    }
}

/// State of the local-renderer auto-start watchdog (host `main.rs`).
#[derive(Default)]
pub struct WatchdogControl {
    pub attempts: u8,
    pub cooldown_until: Option<std::time::Instant>,
    pub last_spawn_at: Option<std::time::Instant>,
    pub suppressed: bool,
    /// Why the last automatic start failed (spawn error or fast exit), for
    /// the "engine not running" banner. Cleared on re-arm and on a connection.
    pub last_failure: Option<String>,
    /// When the watchdog will start a renderer, if every rule lets it and
    /// only a wait is left: what the "Start the audio engine" button fills
    /// towards. Written by the watchdog's tick, read by
    /// [`EngineStartProgress`](crate::host::services::watchdog::EngineStartProgress).
    pub countdown: Option<crate::host::services::watchdog::Countdown>,
    /// A renderer was spawned and has not been seen connected since. Set at
    /// the spawn, cleared by the watchdog on a connection or when it reaps
    /// the child.
    pub awaiting_answer: bool,
}

impl WatchdogControl {
    pub fn rearm(&mut self) {
        self.attempts = 0;
        self.cooldown_until = None;
        self.suppressed = false;
        self.last_failure = None;
    }
}

pub fn send_control(tx: &ControlTx, msg: OscControlMsg) {
    let control = match msg {
        OscControlMsg::SendFloat { address, value } => Control::Send {
            address,
            args: vec![OscType::Float(value)],
        },
        OscControlMsg::SendInt { address, value } => Control::Send {
            address,
            args: vec![OscType::Int(value)],
        },
        OscControlMsg::SendNoArgs { address } => Control::Send {
            address,
            args: Vec::new(),
        },
        OscControlMsg::SendString { address, value } => Control::Send {
            address,
            args: vec![OscType::String(value)],
        },
        OscControlMsg::SendFloats3 { address, a, b, c } => Control::Send {
            address,
            args: vec![OscType::Float(a), OscType::Float(b), OscType::Float(c)],
        },
        OscControlMsg::SendArgs { address, args } => Control::Send { address, args },
        OscControlMsg::SendUpload {
            transfer,
            first,
            address,
            args,
            bytes,
        } => Control::SendUpload {
            transfer,
            first,
            address,
            args,
            bytes,
        },
        OscControlMsg::Reconnect {
            host,
            rx_port,
            request,
            ..
        } => {
            match host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .map(|ip| std::net::SocketAddr::new(ip, rx_port))
            {
                Ok(target) => Control::Reconnect { target, request },
                Err(e) => {
                    log::warn!("[control] reconnect target {host}:{rx_port}: {e}");
                    return;
                }
            }
        }
        OscControlMsg::SetMeteringEnabled { enabled } => Control::SetMetering { enabled },
        OscControlMsg::SetPlayoutSync { enabled } => Control::SetPlayoutSync { enabled },
    };
    let _ = tx.send(control);
}

pub fn send_json_control(tx: &ControlTx, address: &str, payload: serde_json::Value) {
    let Ok(value) = serde_json::to_string(&payload) else {
        return;
    };
    send_control(
        tx,
        OscControlMsg::SendString {
            address: address.to_string(),
            value,
        },
    );
}

/// Returns what went out, so the caller can show it: the two distance metrics
/// are the same grammar under two addresses.
pub fn send_distance_metric(state: &SharedState, address: &str, value: String) -> Option<String> {
    let normalized = value.trim().to_ascii_lowercase();
    if !matches!(normalized.as_str(), "spherical" | "chebyshev") {
        return None;
    }
    send_control(
        &state.osc_tx,
        OscControlMsg::SendString {
            address: address.to_string(),
            value: normalized.clone(),
        },
    );
    Some(normalized)
}

#[cfg(test)]
mod sent_tests;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A host state a test can call commands on: the model is real, and what
    /// the commands send goes into a channel nothing reads.
    pub(crate) fn state() -> SharedState {
        state_with_waker(Arc::new(|| {}))
    }

    /// The same, with a waker a test can watch: what a command announces to the
    /// clock is part of its contract, since the clock is asleep otherwise.
    pub(crate) fn state_with_waker(waker: crate::osc::Waker) -> SharedState {
        let (state, rx) = state_with_outbox(waker);
        // Kept alive, so a send does not fail and change what is under test.
        std::mem::forget(rx);
        state
    }

    /// The same, keeping the other end of the control channel, for a test
    /// whose contract is what gets sent.
    pub(crate) fn state_with_outbox(waker: crate::osc::Waker) -> (SharedState, crate::osc::Outbox) {
        let mut live =
            crate::osc::dispatch::Live::new(crate::model::app_state::AppState::new(Vec::new()));
        // An older engine, unless the test says otherwise.
        live.said.capabilities(Some(0));
        let (tx, rx) = crate::osc::control_queue(&live);
        let state = SharedState {
            jobs: Default::default(),
            config: crate::host::config::RuntimeConfig::memory(),
            inner: Arc::new(Mutex::new(live)),
            osc_tx: tx,
            config_dir: std::path::PathBuf::from("/nonexistent"),
            listen_port: Arc::new(Mutex::new(0)),
            realtime_seq: AtomicI32::new(0),
            connection_request: Mutex::new(0),
            renderer_child: Default::default(),
            watchdog: Default::default(),
            paths: HostPaths::default(),
            stats: crate::osc::OscStats::new(),
            waker,
            pairing_desk: Default::default(),
        };
        (state, rx)
    }

    fn hear(state: &SharedState, event: crate::osc::parser::OscEvent) {
        let mut live = state.inner.lock().unwrap();
        crate::osc::dispatch::apply_event(&mut live, event);
    }

    /// The renderer has not said what it is.
    pub(crate) fn announce_nothing(state: &SharedState) {
        let mut live = state.inner.lock().unwrap();
        live.said = live.said.of_next_renderer();
    }

    /// The renderer has said what it is.
    pub(crate) fn announce(state: &SharedState) {
        state.inner.lock().unwrap().said.capabilities(Some(0));
    }

    /// The renderer checks guards, and is this instance at this profile
    /// generation.
    pub(crate) fn announce_guarding(state: &SharedState, epoch: i32, generation: u32) {
        use crate::osc::parser::OscEvent;
        let revision = crate::osc_contract::GUARD_SINCE_REVISION;
        let capabilities = serde_json::json!({ "contractRevision": revision });
        let profiles = serde_json::json!({
            "active": "A",
            "names": ["A"],
            "generation": generation,
            "instance_epoch": epoch,
        });
        hear(
            state,
            OscEvent::StateCapabilities {
                value: capabilities.to_string(),
            },
        );
        hear(
            state,
            OscEvent::StateProfiles {
                value: profiles.to_string(),
            },
        );
    }

    /// The renderer refused something as meant for another owner.
    pub(crate) fn refuse_as_stale(state: &SharedState) {
        use crate::osc_contract::{CONTROL_ERROR_STALE_DESTINATION, CONTROL_GUARD};
        hear(
            state,
            crate::osc::parser::OscEvent::StateControlError {
                address: CONTROL_GUARD.into(),
                code: CONTROL_ERROR_STALE_DESTINATION.into(),
                message: String::new(),
            },
        );
    }

    /// The addresses of every message sent so far, in order.
    pub(crate) fn sent_addresses(rx: &crate::osc::Outbox) -> Vec<String> {
        rx.try_iter()
            .filter_map(|control| match control {
                crate::osc::Control::Send { address, .. } => Some(address),
                _ => None,
            })
            .collect()
    }
}
