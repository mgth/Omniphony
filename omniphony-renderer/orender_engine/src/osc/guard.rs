//! Guarded bundles (`osc_contract::CONTROL_GUARD`).
//!
//! A client validates an edit against what it was shown: an engine instance
//! and a profile. Between that and the engine applying the edit, another
//! client can switch profile, or another instance can take the port. Only
//! the receiver knows what is current when a control is applied, so the
//! client says what it validated for, and the engine checks it here, in the
//! dispatch thread that also carries out the profile operations, the in-place
//! reload and the standby resume: none of them lands between the check and
//! the bundle's last control.
//!
//! The guard decides whether the bundle's controls are dispatched at all. It
//! adds no right and takes none away: each control then goes through the
//! dispatcher exactly as if it had come alone, its sender's credential and
//! role checked for each, and one refused there is reported as usual without
//! undoing the ones before it.
//!
//! What the dispatch thread applied is handed over when the listener gives
//! the port up (`LocalRelease`), so a bundle accepted just before a standby,
//! a quit or a track change is not lost with the instance. The exception is
//! a restart from the config, which discards the live state: while one is
//! pending no guard is current ([`Current::discarding`]).
//!
//! A bundle holds the dispatch thread until its last control, a listener
//! being stopped included: hence `osc_contract::GUARDED_CONTROLS_MAX`.
//!
//! Runs on the control path, never on the audio thread.

use renderer::live_params::RendererControl;
use rosc::{OscMessage, OscPacket, OscType};
use runtime_control::osc_contract;

use super::dispatch::ControlOutcome;

const BUNDLE_TAG: &[u8] = b"#bundle\0";

/// The OSC timetag that means "at once".
const IMMEDIATELY: &[u8] = &[0, 0, 0, 0, 0, 0, 0, 1];

/// How many characters of an offending address a refusal quotes: the refusal
/// must stay small enough to be sent whatever the request's size.
const QUOTED_ADDRESS_MAX: usize = 64;

/// What a guarded bundle is checked against, read by the dispatch thread
/// when the bundle arrives.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Current {
    pub instance_epoch: i32,
    pub profile_generation: u32,
    /// A restart that discards the live state is pending: what is applied
    /// from here on is lost with this instance.
    pub discarding: bool,
}

impl Current {
    pub(crate) fn of(control: &RendererControl, instance_epoch: i32) -> Self {
        use sys::ShutdownHandle as Pending;
        Self {
            instance_epoch,
            profile_generation: control.profile_generation(),
            discarding: Pending::is_restart_from_config_requested()
                && !Pending::is_restart_keeping_live(),
        }
    }
}

/// Whether `packet`, decoded from `datagram`, is the dispatcher's: a control,
/// or a bundle that names a guard anywhere, misplaced or not. Any other
/// bundle is left to head tracking, as an engine without guards leaves them
/// all. The bytes are searched rather than what decoded: `rosc` decodes a
/// broken bundle as the elements before the break, where a guard further on
/// would go unseen.
pub(crate) fn carries_controls(packet: &OscPacket, datagram: &[u8]) -> bool {
    match packet {
        OscPacket::Message(msg) => is_control(&msg.addr),
        OscPacket::Bundle(_) => {
            let guard = osc_contract::CONTROL_GUARD.as_bytes();
            datagram
                .windows(guard.len() + 1)
                .any(|at| at.ends_with(b"\0") && at.starts_with(guard))
        }
    }
}

/// The controls to dispatch, in order, for a packet that
/// [`carries_controls`]: a lone control itself, or a guarded bundle's, all of
/// them. `Err` refuses the packet whole, nothing in it applied, for the guard
/// to be answered with. A bundle that is not well formed is refused as such
/// before its guard is compared, so that a client can tell the two apart.
pub(crate) fn controls(
    packet: OscPacket,
    datagram: &[u8],
    current: Current,
) -> Result<Vec<OscMessage>, ControlOutcome> {
    match packet {
        OscPacket::Message(msg) if msg.addr == osc_contract::CONTROL_GUARD => Err(
            ControlOutcome::Invalid("a guard opens a bundle; sent alone it guards nothing".into()),
        ),
        OscPacket::Message(msg) => Ok(vec![msg]),
        OscPacket::Bundle(_) => {
            let (mut messages, (epoch, generation)) =
                guarded_messages(datagram).map_err(ControlOutcome::Invalid)?;
            still_current(epoch, generation, current).map_err(ControlOutcome::Stale)?;
            messages.remove(0);
            Ok(messages)
        }
    }
}

/// The messages of the guarded bundle in `datagram`, its guard first, with
/// that guard's epoch and generation; `Err` is why it is not well formed.
/// What the relay (`super::relay`) reads such a bundle with too, so that it
/// checks the very controls the engine it relays to would dispatch.
pub(crate) fn guarded_messages(datagram: &[u8]) -> Result<(Vec<OscMessage>, (i32, i32)), String> {
    let messages = messages(datagram)?;
    let guard = well_formed(&messages)?;
    Ok((messages, guard))
}

/// Every message of the guarded bundle in `datagram`, which must be framed
/// whole. `rosc` is lenient where a guard cannot be: it decodes a bundle cut
/// short as its first elements, ignores what an element leaves unread of its
/// own frame, and drops malformed type tags.
fn messages(datagram: &[u8]) -> Result<Vec<OscMessage>, String> {
    let (timetag, mut rest) = datagram
        .strip_prefix(BUNDLE_TAG)
        .and_then(|bundle| bundle.split_at_checked(IMMEDIATELY.len()))
        .ok_or("the guarded bundle is cut short")?;
    if timetag != IMMEDIATELY {
        return Err(
            "a guarded bundle is applied on receipt: its timetag must be the immediate one".into(),
        );
    }
    let mut messages = Vec::new();
    while !rest.is_empty() {
        let (size, after) = rest
            .split_first_chunk::<4>()
            .ok_or("the guarded bundle is cut short")?;
        let (element, after) = after
            .split_at_checked(u32::from_be_bytes(*size) as usize)
            .ok_or("the guarded bundle is cut short")?;
        if element.starts_with(BUNDLE_TAG) {
            return Err("a guarded bundle does not nest bundles".into());
        }
        match rosc::decoder::decode_udp(element) {
            Ok(([], OscPacket::Message(msg))) if type_tags_well_formed(element) => {
                messages.push(msg);
            }
            _ => return Err("a message of the guarded bundle does not decode whole".into()),
        }
        rest = after;
    }
    Ok(messages)
}

/// Whether a message's type tags open with `,` and close every array they
/// open. `rosc` skips the first tag whatever it is and hands an open array's
/// content up as top-level arguments, so `[ii` would pass for two integers.
/// Called on a message `rosc` decoded, so its strings are terminated.
fn type_tags_well_formed(message: &[u8]) -> bool {
    let string = |bytes: &[u8]| bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    // The address, its terminator and its padding to four bytes.
    let tags = message
        .get((string(message) + 4) & !3..)
        .unwrap_or_default();
    let tags = &tags[..string(tags)];
    let count = |tag: u8| tags.iter().filter(|&&t| t == tag).count();
    // A `]` with no `[` before it does not decode.
    tags.first() == Some(&b',') && count(b'[') == count(b']')
}

/// The guard's epoch and generation, if `messages` are a guard and controls
/// it can cover.
fn well_formed(messages: &[OscMessage]) -> Result<(i32, i32), String> {
    let guard = messages
        .first()
        .filter(|first| first.addr == osc_contract::CONTROL_GUARD)
        .ok_or("a guard opens its bundle; found elsewhere it guards nothing")?;
    let [OscType::Int(epoch), OscType::Int(generation)] = guard.args[..] else {
        return Err("the guard takes [instance_epoch (int), profile_generation (int)]".into());
    };
    let controls = &messages[1..];
    if controls.len() > osc_contract::GUARDED_CONTROLS_MAX {
        return Err(format!(
            "a guarded bundle holds at most {} controls, this one {}",
            osc_contract::GUARDED_CONTROLS_MAX,
            controls.len()
        ));
    }
    if let Some(msg) = controls.iter().find(|msg| !guardable(&msg.addr)) {
        return Err(format!(
            "{} cannot be guarded: a guarded bundle holds controls only",
            quoted(&msg.addr)
        ));
    }
    if let Some((_, before_last)) = controls.split_last()
        && let Some(msg) = before_last.iter().find(|msg| comes_last(&msg.addr))
    {
        return Err(format!(
            "{} may only be a guarded bundle's last control",
            quoted(&msg.addr)
        ));
    }
    Ok((epoch, generation))
}

fn still_current(epoch: i32, generation: i32, current: Current) -> Result<(), String> {
    if current.discarding {
        return Err("not applied: the engine is restarting from its config".into());
    }
    // A u32 count carried in an OSC int: compared as the same 32 bits.
    let generation_now = current.profile_generation as i32;
    if (epoch, generation) != (current.instance_epoch, generation_now) {
        return Err(format!(
            "not applied: validated for engine {epoch} and profile generation {generation}, \
             the current ones are {} and {generation_now}",
            current.instance_epoch
        ));
    }
    Ok(())
}

fn is_control(address: &str) -> bool {
    address.starts_with("/omniphony/control/")
}

/// A control a guarded bundle may carry: one the dispatcher applies, not the
/// listener's own requests, which are answered apart.
fn guardable(address: &str) -> bool {
    is_control(address)
        && ![
            osc_contract::CONTROL_GUARD,
            osc_contract::CONTROL_STATE_REFRESH,
            osc_contract::CONTROL_MEASUREMENT,
        ]
        .contains(&address)
}

/// A control after which what the guard validated may no longer hold: a
/// profile operation (it moves the generation, and a refused switch leaves
/// the old profile running), a reload, or the engine's own lifecycle. And a
/// save, which writes what the bundle has set so far: an edit after it would
/// stay unsaved while its client takes the bundle as saved. Edits placed
/// after one would land on whatever it left, so it may only be last.
fn comes_last(address: &str) -> bool {
    [
        osc_contract::CONTROL_PROFILE_SWITCH,
        osc_contract::CONTROL_PROFILE_CREATE,
        osc_contract::CONTROL_PROFILE_DELETE,
        osc_contract::CONTROL_PROFILE_RENAME,
        osc_contract::CONTROL_RELOAD_CONFIG,
        osc_contract::CONTROL_SAVE_CONFIG,
        osc_contract::CONTROL_RESTART,
        osc_contract::CONTROL_QUIT,
        osc_contract::CONTROL_YIELD_PORT,
        osc_contract::CONTROL_RESUME,
    ]
    .contains(&address)
}

fn quoted(address: &str) -> String {
    address.chars().take(QUOTED_ADDRESS_MAX).collect()
}

#[cfg(test)]
pub(super) mod tests;
