//! Guarded bundles (`osc_contract::CONTROL_GUARD`, contract revision 12).
//!
//! A client validates an edit against what it was shown: an engine instance
//! and a profile. Between that and the engine applying the edit, another
//! client can switch profile, or another instance can take the port. Only
//! the receiver knows what is current when a control is applied, so the
//! client says what it validated for, and the engine checks it here, in the
//! dispatch thread that also carries out profile operations: no other
//! client's profile operation, reload or standby resume lands between the
//! check and the bundle's last control. The bundle's own controls are
//! applied in order after one check: a profile switch inside the bundle
//! replaces the live state, so edits meant for the new profile follow it.
//! The guard decides whether the bundle is applied at all; a control in it
//! that is refused on its own (`invalid_arguments`, `not_allowed`) is
//! reported as usual and does not undo the ones before it.
//!
//! The check runs on the control path, never on the audio thread: it reads
//! one counter under the profiles' lock and allocates nothing until the
//! refusal's message.

use rosc::{OscBundle, OscMessage, OscPacket, OscType};
use runtime_control::osc_contract;

/// Whether `bundle` is a guarded one: its first element is the guard.
pub(crate) fn opens(bundle: &OscBundle) -> bool {
    matches!(bundle.content.first(), Some(OscPacket::Message(m)) if m.addr == osc_contract::CONTROL_GUARD)
}

/// Why a guarded bundle is refused, whole.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    /// A `CONTROL_ERROR_*` code.
    pub code: &'static str,
    pub message: String,
}

/// Check a guarded bundle against the current engine instance and profile
/// generation. `Ok` gives the controls to apply, in order; every one of them
/// is a plain `/omniphony/control/…` message. A bundle that is not well
/// formed is refused as invalid before its guard is compared, so that a
/// stale one and a malformed one are told apart.
pub(crate) fn check(
    bundle: &OscBundle,
    instance_epoch: i32,
    profile_generation: u32,
) -> Result<impl Iterator<Item = &OscMessage>, Refusal> {
    let invalid = |message: String| Refusal {
        code: osc_contract::CONTROL_ERROR_INVALID_ARGUMENTS,
        message,
    };
    let Some(OscPacket::Message(guard)) = bundle.content.first() else {
        return Err(invalid("a guarded bundle starts with its guard".into()));
    };
    let [OscType::Int(epoch), OscType::Int(generation)] = guard.args[..] else {
        return Err(invalid(
            "the guard takes [instance_epoch (int), profile_generation (int)]".into(),
        ));
    };
    for packet in &bundle.content[1..] {
        match packet {
            OscPacket::Message(msg) if guardable(&msg.addr) => {}
            OscPacket::Message(msg) => {
                return Err(invalid(format!(
                    "{} cannot be guarded: a guarded bundle holds controls only",
                    msg.addr
                )));
            }
            OscPacket::Bundle(_) => {
                return Err(invalid("a guarded bundle does not nest bundles".into()));
            }
        }
    }
    // The generation is a u32 count carried in an OSC int: compared as the
    // same 32 bits.
    if epoch != instance_epoch || generation != profile_generation as i32 {
        return Err(Refusal {
            code: osc_contract::CONTROL_ERROR_STALE_DESTINATION,
            message: format!(
                "not applied: validated for engine {epoch} and profile generation \
                 {generation}, the current ones are {instance_epoch} and {}",
                profile_generation as i32
            ),
        });
    }
    Ok(bundle.content[1..]
        .iter()
        .filter_map(|packet| match packet {
            OscPacket::Message(msg) => Some(msg),
            OscPacket::Bundle(_) => None,
        }))
}

/// A control a guarded bundle may carry: one the dispatch thread applies as
/// a control (not the listener's own requests, which are answered apart).
fn guardable(address: &str) -> bool {
    address.starts_with("/omniphony/control/")
        && address != osc_contract::CONTROL_GUARD
        && address != osc_contract::CONTROL_STATE_REFRESH
        && address != osc_contract::CONTROL_MEASUREMENT
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(addr: &str, args: Vec<OscType>) -> OscPacket {
        OscPacket::Message(OscMessage {
            addr: addr.into(),
            args,
        })
    }

    fn bundle(content: Vec<OscPacket>) -> OscBundle {
        OscBundle {
            timetag: rosc::OscTime {
                seconds: 0,
                fractional: 1,
            },
            content,
        }
    }

    fn guard(epoch: i32, generation: i32) -> OscPacket {
        message(
            osc_contract::CONTROL_GUARD,
            vec![OscType::Int(epoch), OscType::Int(generation)],
        )
    }

    /// What becomes of `bundle` checked against `epoch` and `generation`.
    fn code(bundle: &OscBundle, epoch: i32, generation: u32) -> &'static str {
        match check(bundle, epoch, generation) {
            Ok(_) => "applied",
            Err(refusal) => refusal.code,
        }
    }

    /// Current guard: the controls after it, in order. A stale epoch or
    /// generation: none, as stale. Generations past `i32::MAX` compare as the
    /// int the client was sent.
    #[test]
    fn a_guard_lets_its_controls_through_only_while_current() {
        let controls = vec![
            guard(7, 3),
            message(
                osc_contract::CONTROL_PROFILE_SWITCH,
                vec![OscType::String("b".into())],
            ),
            message(
                osc_contract::CONTROL_PROFILE_DELETE,
                vec![OscType::String("a".into())],
            ),
        ];
        let current = bundle(controls.clone());
        let applied: Vec<&str> = check(&current, 7, 3)
            .unwrap()
            .map(|m| m.addr.as_str())
            .collect();
        assert_eq!(
            applied,
            [
                osc_contract::CONTROL_PROFILE_SWITCH,
                osc_contract::CONTROL_PROFILE_DELETE
            ]
        );
        let stale = bundle(controls);
        assert_eq!(
            code(&stale, 8, 3),
            osc_contract::CONTROL_ERROR_STALE_DESTINATION
        );
        assert_eq!(
            code(&stale, 7, 4),
            osc_contract::CONTROL_ERROR_STALE_DESTINATION
        );
        assert_eq!(code(&bundle(vec![guard(7, -1)]), 7, u32::MAX), "applied");
    }

    /// A bundle that is not a well-formed guarded one is refused whole, as
    /// invalid, before its guard is compared: arguments missing or of
    /// another type, a nested bundle, something that is not a control, or a
    /// request the listener answers apart.
    #[test]
    fn a_malformed_guarded_bundle_is_refused_whole() {
        let switch = || {
            message(
                osc_contract::CONTROL_PROFILE_SWITCH,
                vec![OscType::String("b".into())],
            )
        };
        let cases = [
            vec![message(osc_contract::CONTROL_GUARD, vec![OscType::Int(7)])],
            vec![message(
                osc_contract::CONTROL_GUARD,
                vec![OscType::Int(7), OscType::Float(3.0)],
            )],
            vec![
                message(
                    osc_contract::CONTROL_GUARD,
                    vec![OscType::Int(7), OscType::Int(3), OscType::Int(0)],
                ),
                switch(),
            ],
            vec![
                guard(7, 3),
                switch(),
                OscPacket::Bundle(bundle(vec![switch()])),
            ],
            vec![guard(7, 3), message(osc_contract::REGISTER, vec![])],
            vec![guard(7, 3), guard(7, 3)],
            vec![
                guard(7, 3),
                message(osc_contract::CONTROL_STATE_REFRESH, vec![]),
            ],
            vec![
                guard(7, 3),
                message(osc_contract::CONTROL_MEASUREMENT, vec![]),
            ],
        ];
        for content in cases {
            let malformed = bundle(content);
            // Stale as well: malformed is said first.
            assert_eq!(
                code(&malformed, 8, 4),
                osc_contract::CONTROL_ERROR_INVALID_ARGUMENTS,
                "{malformed:?}"
            );
        }
        assert!(opens(&bundle(vec![guard(7, 3)])));
        assert!(!opens(&bundle(vec![switch(), guard(7, 3)])));
        assert!(!opens(&bundle(vec![])));
    }
}
