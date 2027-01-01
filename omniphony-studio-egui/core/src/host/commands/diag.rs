//! Diagnostics & metering controls: publication rates, the diag publication
//! toggle, and the speaker gain-table subscription handshake.
//!
//! Each command forwards a value to the renderer over OSC.

use rosc::OscType;

use super::{SharedState, send};
use crate::osc_contract;

pub fn control_metering_rate_hz(state: &SharedState, value: f32) {
    let clamped = value.max(1.0).min(1000.0);
    send(
        state,
        osc_contract::CONTROL_METERING_RATE_HZ,
        [OscType::Float(clamped)],
    );
}

pub fn control_diag_rate_hz(state: &SharedState, value: f32) {
    let clamped = value.max(1.0).min(1000.0);
    send(
        state,
        osc_contract::CONTROL_DIAG_RATE_HZ,
        [OscType::Float(clamped)],
    );
}

pub fn control_diag_publication_enabled(state: &SharedState, enable: i32) {
    send(
        state,
        osc_contract::CONTROL_DIAG_ENABLED,
        [OscType::Int(if enable != 0 { 1 } else { 0 })],
    );
}

/// Subscribe to one speaker's per-band gain field. `have_version` is the version
/// already cached on this client (0 if none); `speaker_index` is the speaker to
/// display. The renderer pushes that speaker's field only if the version differs,
/// then on every topology rebuild while subscribed. Sent on first consumer, on
/// speaker change, and as a 5 s heartbeat (idempotent, self-healing).
pub fn subscribe_speaker_gaintable(state: &SharedState, have_version: i32, speaker_index: i32) {
    send(
        state,
        osc_contract::CONTROL_DEBUG_SPEAKER_GAINTABLE_SUBSCRIBE,
        [
            OscType::Int(have_version.max(0)),
            // Not clamped: -1 (GLOBAL_ENERGY_INDEX) selects the
            // all-speaker energy field instead of one speaker's slice.
            OscType::Int(speaker_index),
        ],
    );
}

/// Unsubscribe from the gain-table push stream (last consumer released). The
/// client keeps its cached table; a later re-subscribe negotiates by version.
pub fn unsubscribe_speaker_gaintable(state: &SharedState) {
    send(
        state,
        osc_contract::CONTROL_DEBUG_SPEAKER_GAINTABLE_UNSUBSCRIBE,
        [],
    );
}
