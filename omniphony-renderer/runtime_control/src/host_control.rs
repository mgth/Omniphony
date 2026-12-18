//! Extension point for host-owned control domains (audio output/input).
//!
//! The audio-free core (this crate, inside `liborender`) handles the
//! renderer/layout/speakers/loudness/DRC OSC domains. A host that owns audio
//! (the `orender` CLI) implements [`HostControlHandler`] in the separate
//! `host_audio` crate and registers it with the engine's OSC server, which
//! delegates unrecognised control messages to it and folds its state into the
//! live-state snapshot and the saved config. Hosts without audio (mpv via
//! `liborender`) register nothing, so the core never references the audio crates.

use rosc::{OscMessage, OscPacket};

use crate::osc::ControlEffects;

/// What of a host the capabilities handshake advertises, beside its audio
/// output (every host that registers a handler has one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostCapabilities {
    /// The input source can be chosen and configured over OSC.
    pub input: bool,
}

impl Default for HostCapabilities {
    /// The standalone renderer's host: everything.
    fn default() -> Self {
        Self { input: true }
    }
}

/// Control-thread state relevant to a measurement. Normal stream startup,
/// device enumeration and status telemetry must not invalidate its configuration.
#[derive(Debug, Default, PartialEq)]
pub struct MeasurementHostState {
    pub configuration: serde_json::Value,
    pub unavailable_reason: Option<String>,
}

pub trait HostControlHandler: Send + Sync {
    /// What the capabilities handshake says of this host
    /// (`/omniphony/state/capabilities`): clients show the controls that
    /// apply and hide the others.
    fn capabilities(&self) -> HostCapabilities {
        HostCapabilities::default()
    }

    /// Handle a control message the core did not recognise (e.g.
    /// `/omniphony/control/audio/*`, `/omniphony/control/input/*`). Returns the
    /// resulting effects, or `None` if this handler does not own `addr`.
    fn handle(&self, addr: &str, msg: &OscMessage) -> Option<ControlEffects>;

    /// Extra state messages appended to the live-state snapshot bundle, e.g.
    /// `/omniphony/state/audio` and the live-input portion of
    /// `/omniphony/state/input`.
    fn extend_snapshot(&self) -> Vec<OscPacket>;

    /// Amend the config being saved with host-owned fields (output device,
    /// live input, latency target and its loop) before it is written.
    fn amend_saved_config(&self, render: &mut renderer::config::RenderConfig);

    /// Monotonic generation counter the engine's OSC listener polls to decide
    /// when to re-broadcast the live-state bundle. Bumps when host-owned state
    /// changed asynchronously (e.g. PipeWire device enumeration). Default `0`
    /// disables polling for hosts that don't need it (embedded).
    fn state_generation(&self) -> u64 {
        0
    }

    /// Settings and faults that can invalidate a measurement. Hosts that
    /// distinguish settings from telemetry override this; the default retains
    /// conservative invalidation on any host state change.
    fn measurement_state(&self) -> MeasurementHostState {
        MeasurementHostState {
            configuration: self.state_generation().into(),
            unavailable_reason: None,
        }
    }

    // ── Host-declared options (`renderer::options::HostOptionSpec` rows) ──
    //
    // Each a one-line call to the `renderer::options::host_*` helpers over
    // the host's static rows. The defaults declare none, so a host that owns
    // no settings (or the embedded engine, which registers no host) needs
    // nothing here.

    /// Why a client on another machine may not send `msg` to this host, if it
    /// may not: one of this host's own addresses (a JSON patch, an option's
    /// dedicated address) writing an option [`crate::remote_policy`] keeps
    /// local. The generic setters are checked by the policy itself.
    fn remote_refusal(&self, _addr: &str, _msg: &OscMessage) -> Option<String> {
        None
    }

    /// The kind of this host's option `key` — how `/control/options` knows
    /// how many arguments its value takes. `None`: not one of this host's.
    fn option_kind(&self, _key: &str) -> Option<renderer::options::OptionKind> {
        None
    }

    /// Apply a batch of this host's options (keys it declares).
    fn apply_options(
        &self,
        items: &[(&str, renderer::options::RawOptionValue)],
    ) -> renderer::options::HostBatchApplied {
        renderer::options::HostBatchApplied {
            results: vec![None; items.len()],
            changed: false,
        }
    }

    /// Apply one of this host's groups on command
    /// (`/control/options/apply`). `None`: not one of this host's groups.
    fn apply_option_group(&self, _group: &str) -> Option<ControlEffects> {
        None
    }

    /// The schema entries of this host's options, published after the core's.
    fn options_schema(&self) -> Vec<serde_json::Value> {
        Vec::new()
    }

    /// The (requested) value of each of this host's options.
    fn options_json(&self) -> serde_json::Map<String, serde_json::Value> {
        serde_json::Map::new()
    }

    /// The value in force of each of this host's `Staged` options that
    /// reports one.
    fn options_applied_json(&self) -> serde_json::Map<String, serde_json::Value> {
        serde_json::Map::new()
    }

    /// This host's `Staged` groups, each with whether it holds requested
    /// values not applied yet.
    fn option_groups_pending(&self) -> Vec<(&'static str, bool)> {
        Vec::new()
    }
}
